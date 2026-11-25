//! Preprocessing on the integrated GPU, for the plumbing *around* Cactus.
//!
//! The Cactus engine (libcactus 4.1.x) ships no GPU code at all on Linux: its
//! model math is CPU-only by upstream design, and nothing here changes that.
//! Tensors stay on the CPU. What this crate moves onto the Intel iGPU, through
//! wgpu and Vulkan, is the pixel and audio work that surrounds the model:
//!
//! * shrinking and tiling a screenshot before a CPU vision model sees it,
//! * resampling captured PCM to the 16 kHz mono buffer `cactus_transcribe` wants,
//! * lifting Mirage's `0..1000` boxes to pixels,
//! * and an identity pass that proves the iGPU actually executed something.
//!
//! That split is the point: upstream gives us no Linux GPU path for the model,
//! so the GPU goes where it can still do real work — around the model instead
//! of inside it.
//!
//! # Device lifetime
//!
//! wgpu is already in this workspace (`vendor/wavo` uses it, Vulkan by default),
//! so there is exactly one copy of it. Adapter discovery is expensive and a
//! process only needs one device: [`Gpu::open`] caches the first result for the
//! life of the process, and every later call hands out a handle to that same
//! device. If the first attempt fails, that failure is cached too.
//!
//! # Portability
//!
//! Colour buffers are treated as packed `u32` in the shaders (R low byte, then
//! G, B, A), which assumes a little-endian host — true for every target this
//! workspace builds for. Sample data is converted with explicit
//! `to_le_bytes`/`from_le_bytes`, so it does not depend on host layout.
//!
//! This crate contains no `unsafe` code: the crate manifest sets
//! `unsafe_code = "forbid"` and every GPU access goes through wgpu's safe API.

use std::sync::{Arc, OnceLock, mpsc};

mod shaders;

/// What can go wrong while talking to the GPU.
///
/// A plain enum with a hand-written `Display`/`Error` impl: the crate takes no
/// error-derive dependency.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GpuError {
    /// No adapter matched the requested backends (typical on a machine without
    /// a Vulkan driver, or inside a container without a render node).
    NoAdapter(String),
    /// An adapter was found but a device, shader, or pipeline could not be made.
    Device(String),
    /// The caller passed data that does not match the stated dimensions.
    InvalidArgument(String),
    /// The GPU produced a result but it could not be copied back to the CPU.
    Readback(String),
}

impl std::fmt::Display for GpuError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NoAdapter(reason) => write!(f, "no GPU adapter available: {reason}"),
            Self::Device(reason) => write!(f, "could not create a GPU device: {reason}"),
            Self::InvalidArgument(reason) => write!(f, "invalid GPU input: {reason}"),
            Self::Readback(reason) => write!(f, "GPU readback failed: {reason}"),
        }
    }
}

impl std::error::Error for GpuError {}

/// A tightly packed RGBA8 image and its dimensions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScaledImage {
    /// `width * height * 4` bytes, row-major, no padding.
    pub rgba: Vec<u8>,
    pub width: u32,
    pub height: u32,
}

/// A handle to the process-wide GPU device.
///
/// Cloning is not needed: [`Gpu::open`] returns another handle to the same
/// device, so callers can hold one wherever they need it.
pub struct Gpu {
    state: Arc<State>,
}

struct State {
    instance: wgpu::Instance,
    adapter: wgpu::Adapter,
    device: wgpu::Device,
    queue: wgpu::Queue,
    pipelines: Pipelines,
}

struct Pipelines {
    identity: wgpu::ComputePipeline,
    downscale: wgpu::ComputePipeline,
    tiles: wgpu::ComputePipeline,
    resample: wgpu::ComputePipeline,
    boxes: wgpu::ComputePipeline,
}

/// The one device this process ever creates. The first result — success or
/// failure — is kept, so a machine without a GPU never pays for a retry loop.
static SHARED: OnceLock<Result<Arc<State>, GpuError>> = OnceLock::new();

impl Gpu {
    /// Opens the iGPU, creating the device on first use.
    ///
    /// Asks for a high-performance adapter on Vulkan first (the render node on
    /// this machine, `/dev/dri/renderD128`) and falls back to every backend
    /// wgpu was built with if that fails. Callers that have no GPU should treat
    /// [`GpuError::NoAdapter`] as "run this on the CPU instead", not as a bug.
    pub fn open() -> Result<Self, GpuError> {
        match SHARED.get_or_init(|| State::create().map(Arc::new)) {
            Ok(state) => Ok(Self {
                state: Arc::clone(state),
            }),
            Err(error) => Err(error.clone()),
        }
    }

    /// The adapter actually in use, so a caller can prove the iGPU is the one
    /// running the passes, e.g. `Intel(R) Graphics (RPL-P) (backend: Vulkan, ...)`.
    pub fn adapter_info(&self) -> String {
        let info = self.adapter().get_info();
        format!(
            "{} (backend: {:?}, device: {:?})",
            info.name, info.backend, info.device_type
        )
    }

    /// The instance the device came from.
    pub fn instance(&self) -> &wgpu::Instance {
        &self.state.instance
    }

    /// The adapter the device came from.
    pub fn adapter(&self) -> &wgpu::Adapter {
        &self.state.adapter
    }

    /// Identity round trip through a texture and a compute pass.
    ///
    /// The bytes go up into an `rgba8unorm` texture, a compute shader samples it
    /// and writes packed pixels into a storage buffer, and the buffer comes back.
    /// A result equal to the input therefore proves the iGPU executed the pass:
    /// no GPU means no bytes.
    pub fn to_rgba(&mut self, rgba: &[u8], width: u32, height: u32) -> Result<Vec<u8>, GpuError> {
        let expected = pixel_bytes(width, height)?;
        expect_len("to_rgba", rgba.len(), expected)?;
        let max_dimension = self.device().limits().max_texture_dimension_2d;
        if width > max_dimension || height > max_dimension {
            return Err(GpuError::InvalidArgument(format!(
                "to_rgba: {width}x{height} exceeds the device texture limit of {max_dimension}"
            )));
        }

        let device = self.device();
        let texture = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("vikram-gpu/to_rgba/texture"),
            size: extent(width, height),
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8Unorm,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        });
        self.queue().write_texture(
            wgpu::TexelCopyTextureInfo {
                texture: &texture,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            rgba,
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(width * 4),
                rows_per_image: Some(height),
            },
            extent(width, height),
        );

        let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
        let output = self.storage_output("vikram-gpu/to_rgba/out", expected)?;
        let layout = self.state.pipelines.identity.get_bind_group_layout(0);
        let bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("vikram-gpu/to_rgba"),
            layout: &layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(&view),
                },
                buffer_entry(1, &output),
            ],
        });

        let pipeline = &self.state.pipelines.identity;
        let workgroups = (div_ceil(width, 8), div_ceil(height, 8));
        self.run(pipeline, &bind_group, workgroups, &output, expected)
    }

    /// Box-filter downscale by an integer factor.
    ///
    /// This is what shrinks a 1920×1080 screenshot before the CPU vision model
    /// reads it: the model only needs the shape of the screen, not every pixel.
    /// `width` and `height` must divide evenly by `scale`.
    pub fn downscale(
        &mut self,
        rgba: &[u8],
        width: u32,
        height: u32,
        scale: u32,
    ) -> Result<ScaledImage, GpuError> {
        let expected = pixel_bytes(width, height)?;
        expect_len("downscale", rgba.len(), expected)?;
        if scale == 0 {
            return Err(GpuError::InvalidArgument(
                "downscale: scale must be at least 1".to_owned(),
            ));
        }
        if !width.is_multiple_of(scale) || !height.is_multiple_of(scale) {
            return Err(GpuError::InvalidArgument(format!(
                "downscale: {width}x{height} does not divide by {scale}"
            )));
        }

        let out_width = width / scale;
        let out_height = height / scale;
        let out_len = pixel_bytes(out_width, out_height)?;

        let input = self.storage_input("vikram-gpu/downscale/in", rgba)?;
        let output = self.storage_output("vikram-gpu/downscale/out", out_len)?;
        let params = self.uniform("vikram-gpu/downscale/params", &[width, height, scale, 0]);
        let layout = self.state.pipelines.downscale.get_bind_group_layout(0);
        let bind_group = self.device().create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("vikram-gpu/downscale"),
            layout: &layout,
            entries: &[
                buffer_entry(0, &input),
                buffer_entry(1, &output),
                buffer_entry(2, &params),
            ],
        });

        let pipeline = &self.state.pipelines.downscale;
        let workgroups = (div_ceil(out_width, 8), div_ceil(out_height, 8));
        let bytes = self.run(pipeline, &bind_group, workgroups, &output, out_len)?;
        Ok(ScaledImage {
            rgba: bytes,
            width: out_width,
            height: out_height,
        })
    }

    /// Splits an image into `cols * rows` equal tiles, row-major from the top left.
    ///
    /// Mirage's encoder is too coarse at full-screen scale, so the caller hands
    /// each tile to it instead of the whole frame.
    pub fn tiles(
        &mut self,
        rgba: &[u8],
        width: u32,
        height: u32,
        cols: u32,
        rows: u32,
    ) -> Result<Vec<ScaledImage>, GpuError> {
        let expected = pixel_bytes(width, height)?;
        expect_len("tiles", rgba.len(), expected)?;
        if cols == 0 || rows == 0 {
            return Err(GpuError::InvalidArgument(
                "tiles: cols and rows must be at least 1".to_owned(),
            ));
        }
        if !width.is_multiple_of(cols) || !height.is_multiple_of(rows) {
            return Err(GpuError::InvalidArgument(format!(
                "tiles: {width}x{height} does not split into {cols}x{rows} equal tiles"
            )));
        }

        let tile_width = width / cols;
        let tile_height = height / rows;
        let tile_len = pixel_bytes(tile_width, tile_height)?;
        let count = usize::try_from(cols)
            .ok()
            .and_then(|c| usize::try_from(rows).ok().and_then(|r| c.checked_mul(r)))
            .ok_or_else(|| GpuError::InvalidArgument("tiles: tile count overflows".to_owned()))?;
        let out_len = tile_len
            .checked_mul(count)
            .ok_or_else(|| GpuError::InvalidArgument("tiles: output is too large".to_owned()))?;

        let input = self.storage_input("vikram-gpu/tiles/in", rgba)?;
        let output = self.storage_output("vikram-gpu/tiles/out", out_len)?;
        let params = self.uniform(
            "vikram-gpu/tiles/params",
            &[width, height, cols, rows, tile_width, tile_height, 0, 0],
        );
        let layout = self.state.pipelines.tiles.get_bind_group_layout(0);
        let bind_group = self.device().create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("vikram-gpu/tiles"),
            layout: &layout,
            entries: &[
                buffer_entry(0, &input),
                buffer_entry(1, &output),
                buffer_entry(2, &params),
            ],
        });

        let pipeline = &self.state.pipelines.tiles;
        let bytes = self.run(
            pipeline,
            &bind_group,
            linear_dispatch(out_len),
            &output,
            out_len,
        )?;
        Ok(bytes
            .chunks_exact(tile_len)
            .map(|tile| ScaledImage {
                rgba: tile.to_vec(),
                width: tile_width,
                height: tile_height,
            })
            .collect())
    }

    /// Linear-interpolation resample of mono `f32` PCM.
    ///
    /// Downsampling 22.05 kHz capture to 16 kHz is the shape
    /// `cactus_transcribe` wants. The output length is the input length scaled
    /// by `to_hz / from_hz` and rounded, so the duration is preserved.
    pub fn resample_pcm(
        &mut self,
        pcm: &[f32],
        from_hz: u32,
        to_hz: u32,
    ) -> Result<Vec<f32>, GpuError> {
        if pcm.is_empty() {
            return Err(GpuError::InvalidArgument(
                "resample_pcm: input is empty".to_owned(),
            ));
        }
        if from_hz == 0 || to_hz == 0 {
            return Err(GpuError::InvalidArgument(
                "resample_pcm: sample rates must be non-zero".to_owned(),
            ));
        }
        let src_len = u32::try_from(pcm.len())
            .map_err(|_| GpuError::InvalidArgument("resample_pcm: input is too long".to_owned()))?;

        let scaled = (pcm.len() as u64)
            .checked_mul(u64::from(to_hz))
            .ok_or_else(|| {
                GpuError::InvalidArgument("resample_pcm: length overflows".to_owned())
            })?;
        let rounded = (scaled + u64::from(from_hz) / 2) / u64::from(from_hz);
        if rounded == 0 {
            return Err(GpuError::InvalidArgument(
                "resample_pcm: output would be empty".to_owned(),
            ));
        }
        let out_len = u32::try_from(rounded).map_err(|_| {
            GpuError::InvalidArgument("resample_pcm: output is too long".to_owned())
        })?;

        let mut bytes = Vec::with_capacity(pcm.len() * 4);
        for sample in pcm {
            bytes.extend_from_slice(&sample.to_le_bytes());
        }

        let input = self.storage_input("vikram-gpu/resample/in", &bytes)?;
        let output = self.storage_output("vikram-gpu/resample/out", out_len as usize * 4)?;
        let params = self.uniform(
            "vikram-gpu/resample/params",
            &[src_len, out_len, from_hz, to_hz],
        );
        let layout = self.state.pipelines.resample.get_bind_group_layout(0);
        let bind_group = self.device().create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("vikram-gpu/resample"),
            layout: &layout,
            entries: &[
                buffer_entry(0, &input),
                buffer_entry(1, &output),
                buffer_entry(2, &params),
            ],
        });

        let pipeline = &self.state.pipelines.resample;
        let bytes = self.run(
            pipeline,
            &bind_group,
            linear_dispatch(out_len as usize),
            &output,
            out_len as usize * 4,
        )?;
        Ok(bytes
            .as_chunks::<4>()
            .0
            .iter()
            .map(|chunk| f32::from_le_bytes(*chunk))
            .collect())
    }

    /// Converts Mirage's `0..1000` boxes to pixels for a `width`×`height` frame.
    ///
    /// Each box is `[x1, y1, x2, y2]`; the output keeps the same order.
    pub fn scale_boxes(
        &mut self,
        boxes: &[[f32; 4]],
        width: u32,
        height: u32,
    ) -> Result<Vec<[f32; 4]>, GpuError> {
        if width == 0 || height == 0 {
            return Err(GpuError::InvalidArgument(format!(
                "scale_boxes: frame must be non-empty, got {width}x{height}"
            )));
        }
        if boxes.is_empty() {
            return Ok(Vec::new());
        }
        if u32::try_from(boxes.len()).is_err() {
            return Err(GpuError::InvalidArgument(
                "scale_boxes: too many boxes".to_owned(),
            ));
        }

        let mut bytes = Vec::with_capacity(boxes.len() * 16);
        for rect in boxes {
            for value in rect {
                bytes.extend_from_slice(&value.to_le_bytes());
            }
        }

        let input = self.storage_input("vikram-gpu/boxes/in", &bytes)?;
        let output = self.storage_output("vikram-gpu/boxes/out", bytes.len())?;
        let params = self.uniform("vikram-gpu/boxes/params", &[width, height, 0, 0]);
        let layout = self.state.pipelines.boxes.get_bind_group_layout(0);
        let bind_group = self.device().create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("vikram-gpu/boxes"),
            layout: &layout,
            entries: &[
                buffer_entry(0, &input),
                buffer_entry(1, &output),
                buffer_entry(2, &params),
            ],
        });

        let pipeline = &self.state.pipelines.boxes;
        let raw = self.run(
            pipeline,
            &bind_group,
            linear_dispatch(boxes.len()),
            &output,
            bytes.len(),
        )?;
        Ok(raw
            .as_chunks::<16>()
            .0
            .iter()
            .map(|chunk| {
                let mut rect = [0.0f32; 4];
                for (index, slot) in rect.iter_mut().enumerate() {
                    let at = index * 4;
                    *slot = f32::from_le_bytes([
                        chunk[at],
                        chunk[at + 1],
                        chunk[at + 2],
                        chunk[at + 3],
                    ]);
                }
                rect
            })
            .collect())
    }

    fn device(&self) -> &wgpu::Device {
        &self.state.device
    }

    fn queue(&self) -> &wgpu::Queue {
        &self.state.queue
    }

    /// Uploads bytes into a read-only storage buffer.
    fn storage_input(&self, label: &str, bytes: &[u8]) -> Result<wgpu::Buffer, GpuError> {
        if bytes.is_empty() {
            return Err(GpuError::InvalidArgument(format!("{label}: empty input")));
        }
        self.check_buffer_size(label, bytes.len())?;
        let buffer = self.device().create_buffer(&wgpu::BufferDescriptor {
            label: Some(label),
            size: bytes.len() as u64,
            usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        self.queue().write_buffer(&buffer, 0, bytes);
        Ok(buffer)
    }

    /// A storage buffer the compute pass writes into and we copy back from.
    fn storage_output(&self, label: &str, size: usize) -> Result<wgpu::Buffer, GpuError> {
        self.check_buffer_size(label, size)?;
        Ok(self.device().create_buffer(&wgpu::BufferDescriptor {
            label: Some(label),
            size: size as u64,
            usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_SRC,
            mapped_at_creation: false,
        }))
    }

    /// Rejects sizes wgpu would refuse anyway, as an error instead of a panic.
    fn check_buffer_size(&self, label: &str, size: usize) -> Result<(), GpuError> {
        let limit = self.device().limits().max_buffer_size;
        if size as u64 > limit {
            return Err(GpuError::InvalidArgument(format!(
                "{label}: {size} bytes exceeds the device buffer limit of {limit}"
            )));
        }
        Ok(())
    }

    /// Packs `u32` parameters into a uniform buffer, padded to 16 bytes.
    fn uniform(&self, label: &str, values: &[u32]) -> wgpu::Buffer {
        let mut bytes = Vec::with_capacity(values.len() * 4);
        for value in values {
            bytes.extend_from_slice(&value.to_le_bytes());
        }
        while !bytes.len().is_multiple_of(16) {
            bytes.push(0);
        }
        let buffer = self.device().create_buffer(&wgpu::BufferDescriptor {
            label: Some(label),
            size: bytes.len() as u64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        self.queue().write_buffer(&buffer, 0, &bytes);
        buffer
    }

    /// Records the pass, submits it, and copies `len` bytes back to the CPU.
    fn run(
        &self,
        pipeline: &wgpu::ComputePipeline,
        bind_group: &wgpu::BindGroup,
        workgroups: (u32, u32),
        output: &wgpu::Buffer,
        len: usize,
    ) -> Result<Vec<u8>, GpuError> {
        let device = self.device();
        let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("vikram-gpu"),
        });
        {
            let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
                label: Some("vikram-gpu"),
                ..Default::default()
            });
            pass.set_pipeline(pipeline);
            pass.set_bind_group(0, bind_group, &[]);
            pass.dispatch_workgroups(workgroups.0, workgroups.1, 1);
        }

        let staging = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("vikram-gpu/readback"),
            size: len as u64,
            usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        encoder.copy_buffer_to_buffer(output, 0, &staging, 0, len as u64);
        self.queue().submit(Some(encoder.finish()));

        let slice = staging.slice(..);
        let (sender, receiver) = mpsc::channel();
        slice.map_async(wgpu::MapMode::Read, move |result| {
            let _ = sender.send(result);
        });
        device
            .poll(wgpu::PollType::wait_indefinitely())
            .map_err(|error| GpuError::Readback(error.to_string()))?;
        receiver
            .recv()
            .map_err(|error| GpuError::Readback(error.to_string()))?
            .map_err(|error| GpuError::Readback(error.to_string()))?;

        let view = slice
            .get_mapped_range()
            .map_err(|error| GpuError::Readback(error.to_string()))?;
        let bytes = view.to_vec();
        drop(view);
        staging.unmap();
        Ok(bytes)
    }
}

impl State {
    fn create() -> Result<Self, GpuError> {
        let (instance, adapter) = request_adapter()?;

        let (device, queue) = pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
            label: Some("vikram-gpu"),
            required_features: wgpu::Features::empty(),
            required_limits: wgpu::Limits::default(),
            // An iGPU shares system memory, so prefer the smaller allocation strategy.
            memory_hints: wgpu::MemoryHints::MemoryUsage,
            ..Default::default()
        }))
        .map_err(|error| GpuError::Device(error.to_string()))?;

        // Capture shader and pipeline validation instead of panicking on a
        // driver that rejects one of the kernels.
        let scope = device.push_error_scope(wgpu::ErrorFilter::Validation);
        let pipelines = Pipelines {
            identity: compile(&device, "vikram-gpu/identity", shaders::IDENTITY),
            downscale: compile(&device, "vikram-gpu/downscale", shaders::DOWNSCALE),
            tiles: compile(&device, "vikram-gpu/tiles", shaders::TILES),
            resample: compile(&device, "vikram-gpu/resample", shaders::RESAMPLE),
            boxes: compile(&device, "vikram-gpu/boxes", shaders::BOXES),
        };
        if let Some(error) = pollster::block_on(scope.pop()) {
            return Err(GpuError::Device(format!(
                "shader or pipeline validation failed: {error}"
            )));
        }

        Ok(Self {
            instance,
            adapter,
            device,
            queue,
            pipelines,
        })
    }
}

/// Vulkan first, then everything wgpu was built with.
fn request_adapter() -> Result<(wgpu::Instance, wgpu::Adapter), GpuError> {
    fn attempt(backends: wgpu::Backends) -> Result<(wgpu::Instance, wgpu::Adapter), GpuError> {
        let mut descriptor = wgpu::InstanceDescriptor::new_without_display_handle().with_env();
        descriptor.backends &= backends;
        let instance = wgpu::Instance::new(descriptor);
        let options = wgpu::RequestAdapterOptions {
            power_preference: wgpu::PowerPreference::HighPerformance,
            ..Default::default()
        };
        let adapter = pollster::block_on(instance.request_adapter(&options))
            .map_err(|error| GpuError::NoAdapter(error.to_string()))?;
        Ok((instance, adapter))
    }

    attempt(wgpu::Backends::VULKAN)
        .or_else(|vulkan_error| attempt(wgpu::Backends::all()).map_err(|_| vulkan_error))
}

fn compile(device: &wgpu::Device, label: &str, source: &str) -> wgpu::ComputePipeline {
    let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: Some(label),
        source: wgpu::ShaderSource::Wgsl(source.into()),
    });
    device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
        label: Some(label),
        layout: None,
        module: &module,
        entry_point: Some("main"),
        compilation_options: wgpu::PipelineCompilationOptions::default(),
        cache: None,
    })
}

fn buffer_entry<'a>(binding: u32, buffer: &'a wgpu::Buffer) -> wgpu::BindGroupEntry<'a> {
    wgpu::BindGroupEntry {
        binding,
        resource: buffer.as_entire_binding(),
    }
}

fn extent(width: u32, height: u32) -> wgpu::Extent3d {
    wgpu::Extent3d {
        width,
        height,
        depth_or_array_layers: 1,
    }
}

fn div_ceil(value: u32, divisor: u32) -> u32 {
    value.div_ceil(divisor)
}

/// One workgroup covers 64 elements; the shaders fold `gid.y` back into a flat
/// index so a large image stays under the per-dimension workgroup limit.
fn linear_dispatch(len: usize) -> (u32, u32) {
    let groups = (len as u64).div_ceil(64);
    let x = u32::try_from(groups.min(65_535)).unwrap_or(65_535);
    let y = u32::try_from(groups.div_ceil(65_535)).unwrap_or(1);
    (x, y.max(1))
}

/// `width * height * 4`, rejecting zero-sized or overflowing images.
fn pixel_bytes(width: u32, height: u32) -> Result<usize, GpuError> {
    if width == 0 || height == 0 {
        return Err(GpuError::InvalidArgument(format!(
            "image must be non-empty, got {width}x{height}"
        )));
    }
    (width as usize)
        .checked_mul(height as usize)
        .and_then(|pixels| pixels.checked_mul(4))
        .ok_or_else(|| GpuError::InvalidArgument(format!("image {width}x{height} is too large")))
}

fn expect_len(operation: &str, got: usize, want: usize) -> Result<(), GpuError> {
    if got == want {
        Ok(())
    } else {
        Err(GpuError::InvalidArgument(format!(
            "{operation}: expected {want} bytes for the stated dimensions, got {got}"
        )))
    }
}

#[cfg(test)]
mod tests;
