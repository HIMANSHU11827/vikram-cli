//! Where the official Cactus artifacts live, and how a downloaded file is
//! checked before it is used.
//!
//! The native `cactus` binary published in `releases/4.1.4/linux-x86_64/` is
//! an inference runner, not a downloader: its `--help` lists no download
//! subcommand and `cactus download whistle` exits 1 with "no model loaded".
//! The `cactus download <platform>` command in the Cactus README is the
//! Python package's CLI (`pip install cactus-compute`), which Vikram does
//! not depend on. So Vikram downloads the publisher's own files directly
//! from Hugging Face (`Cactus-Compute`):
//!
//! - the engine archive `libcactus.a`, linked into the shared library the
//!   in-process bindings load, and
//! - one `.cact` weight file per [`ModelKind`], from that model's own
//!   repository.
//!
//! Every source is pinned by exact byte size and SHA-256 — the sizes and
//! digests the publisher lists in its `releases/4.1.4/manifest.json` and in
//! each model repo's file tree — so a truncated or substituted download
//! fails verification instead of being renamed into place. The order is
//! engine first, then weights: [`crate::resolve_engine_library`] must be
//! ready before any model download is attempted.

use std::io::Read;
use std::path::Path;

use crate::ModelKind;

/// One official artifact to download: its URL and the exact size and
/// SHA-256 of the published file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Source {
    pub url: &'static str,
    pub bytes: u64,
    pub sha256: &'static str,
}

/// The engine archive: `libcactus.a` for linux-x86_64 release 4.1.4, the
/// library Vikram links into `libcactus.so` (the `.a` is what the publisher
/// ships; there is no published shared object).
pub const ENGINE_SOURCE: Source = Source {
    url: "https://huggingface.co/Cactus-Compute/cactus/resolve/main/releases/4.1.4/linux-x86_64/libcactus.a",
    bytes: 2_938_218,
    sha256: "a977d506ed9545369628cfe9fbf87747d73ab766ac376d8c1c098146485327c4",
};

/// The official download source for one model's weights.
pub fn model_source(kind: ModelKind) -> Source {
    match kind {
        ModelKind::Whistle => Source {
            url: "https://huggingface.co/Cactus-Compute/whistle/resolve/main/whistle.cact",
            bytes: 16_919_407,
            sha256: "b6e02f048568ac5d01a2042556c658061e699acbc0aa2a1439f52f3d461dffeb",
        },
        ModelKind::Mirage => Source {
            url: "https://huggingface.co/Cactus-Compute/mirage/resolve/main/mirage.cact",
            bytes: 21_611_043,
            sha256: "4249a0f7515272ff76b9414bec17d7e7daf84b15b66c7fb4f17fce1e66f9f237",
        },
        ModelKind::Needle3 => Source {
            url: "https://huggingface.co/Cactus-Compute/needle3/resolve/main/needle3.cact",
            bytes: 35_335_380,
            sha256: "c9d915eca282ed42d1a09b143b592adb4cc6744ffe2d294adf5cfc5548170c38",
        },
    }
}

/// The platform error for a download on a platform with no published
/// linux-x86_64 artifact path. `None` on linux-x86_64, the one platform
/// this download supports today.
pub fn download_platform_error(os: &str, arch: &str) -> Option<String> {
    if os == "linux" && arch == "x86_64" {
        None
    } else {
        Some(format!(
            "cactus downloads are supported on linux-x86_64 only (this platform: {os}-{arch}); \
             install the Cactus engine for your platform and set CACTUS_LIB_PATH and \
             CACTUS_MODELS_DIR instead"
        ))
    }
}

/// Whether the first bytes are an ELF64 little-endian x86-64 header. The
/// cheap loadable probe for a freshly linked `libcactus.so`: it proves the
/// linker produced the right kind of object without loading the library
/// into this process.
pub fn is_x86_64_elf_header(bytes: &[u8]) -> bool {
    bytes.len() >= 20
        && bytes[..4] == [0x7f, b'E', b'L', b'F']
        && bytes[4] == 2
        && bytes[5] == 1
        && u16::from_le_bytes([bytes[18], bytes[19]]) == 62
}

/// The linker programs tried, in order, to wrap the engine archive into a
/// shared library.
pub const LINKER_PROGRAMS: [&str; 2] = ["cc", "gcc"];

/// The arguments that link `archive` into the shared library at `out`:
/// every object in the archive, whole-archive, so no symbol the engine
/// expects is dropped as unreferenced.
pub fn link_library_args(archive: &Path, out: &Path) -> Vec<String> {
    vec![
        "-shared".to_string(),
        "-Wl,--whole-archive".to_string(),
        archive.display().to_string(),
        "-Wl,--no-whole-archive".to_string(),
        "-lc++".to_string(),
        "-lc++abi".to_string(),
        "-lm".to_string(),
        "-lpthread".to_string(),
        "-o".to_string(),
        out.display().to_string(),
    ]
}

/// Verify a downloaded file against its pinned source: exact size first
/// (so a truncated download is named by its byte count), then the SHA-256
/// of the streamed contents. Reads the file; never loads it.
pub fn verify_downloaded_file(path: &Path, source: &Source) -> Result<(), String> {
    let meta = std::fs::metadata(path).map_err(|err| format!("{}: {err}", path.display()))?;
    if meta.len() != source.bytes {
        return Err(format!(
            "{}: {} bytes, expected exactly {}",
            path.display(),
            meta.len(),
            source.bytes
        ));
    }
    let mut file = std::fs::File::open(path).map_err(|err| format!("{}: {err}", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let read = file
            .read(&mut buf)
            .map_err(|err| format!("{}: {err}", path.display()))?;
        if read == 0 {
            break;
        }
        hasher.update(&buf[..read]);
    }
    let actual = hasher.finish_hex();
    if !actual.eq_ignore_ascii_case(source.sha256) {
        return Err(format!(
            "{}: sha256 {actual}, expected {}",
            path.display(),
            source.sha256
        ));
    }
    Ok(())
}

const SHA256_H: [u32; 8] = [
    0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19,
];

const SHA256_K: [u32; 64] = [
    0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
    0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
    0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
    0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
    0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
    0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
    0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
    0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
];

/// An incremental SHA-256. Self-contained in the same spirit as the
/// runtime's plugin integrity check: verifying a downloaded engine should
/// not force a hash crate into this crate's dependency graph, and the
/// algorithm is small enough to keep honest here.
#[derive(Debug, Clone)]
pub struct Sha256 {
    state: [u32; 8],
    block: [u8; 64],
    buffered: usize,
    total: u64,
}

impl Sha256 {
    pub fn new() -> Self {
        Self {
            state: SHA256_H,
            block: [0u8; 64],
            buffered: 0,
            total: 0,
        }
    }

    pub fn update(&mut self, mut data: &[u8]) {
        self.total = self.total.wrapping_add(data.len() as u64);
        if self.buffered > 0 {
            let take = (64 - self.buffered).min(data.len());
            self.block[self.buffered..self.buffered + take].copy_from_slice(&data[..take]);
            self.buffered += take;
            data = &data[take..];
            if self.buffered == 64 {
                let block = self.block;
                self.compress(&block);
                self.buffered = 0;
            }
        }
        while data.len() >= 64 {
            let mut block = [0u8; 64];
            block.copy_from_slice(&data[..64]);
            self.compress(&block);
            data = &data[64..];
        }
        if !data.is_empty() {
            self.block[..data.len()].copy_from_slice(data);
            self.buffered = data.len();
        }
    }

    pub fn finish_hex(mut self) -> String {
        let bit_length = self.total.wrapping_mul(8);
        // Padding works on the buffered tail only: append 0x80, then zeroes
        // until 56 bytes are buffered, then the bit length. `total` was
        // already counted in `update`, so pad without touching it.
        self.block[self.buffered] = 0x80;
        self.buffered += 1;
        if self.buffered > 56 {
            for byte in &mut self.block[self.buffered..] {
                *byte = 0;
            }
            let block = self.block;
            self.compress(&block);
            self.buffered = 0;
        }
        for byte in &mut self.block[self.buffered..56] {
            *byte = 0;
        }
        self.block[56..64].copy_from_slice(&bit_length.to_be_bytes());
        let block = self.block;
        self.compress(&block);
        let mut hex = String::with_capacity(64);
        for word in self.state {
            hex.push_str(&format!("{word:08x}"));
        }
        hex
    }

    fn compress(&mut self, block: &[u8; 64]) {
        let mut schedule = [0u32; 64];
        for (slot, word) in schedule[..16].iter_mut().zip(block.as_chunks::<4>().0) {
            *slot = u32::from_be_bytes(*word);
        }
        for i in 16..64 {
            let s0 = schedule[i - 15].rotate_right(7)
                ^ schedule[i - 15].rotate_right(18)
                ^ (schedule[i - 15] >> 3);
            let s1 = schedule[i - 2].rotate_right(17)
                ^ schedule[i - 2].rotate_right(19)
                ^ (schedule[i - 2] >> 10);
            schedule[i] = schedule[i - 16]
                .wrapping_add(s0)
                .wrapping_add(schedule[i - 7])
                .wrapping_add(s1);
        }

        let mut working = self.state;
        for (constant, word) in SHA256_K.iter().zip(schedule.iter()) {
            let s1 = working[4].rotate_right(6)
                ^ working[4].rotate_right(11)
                ^ working[4].rotate_right(25);
            let choose = (working[4] & working[5]) ^ (!working[4] & working[6]);
            let temp1 = working[7]
                .wrapping_add(s1)
                .wrapping_add(choose)
                .wrapping_add(*constant)
                .wrapping_add(*word);
            let s0 = working[0].rotate_right(2)
                ^ working[0].rotate_right(13)
                ^ working[0].rotate_right(22);
            let majority =
                (working[0] & working[1]) ^ (working[0] & working[2]) ^ (working[1] & working[2]);
            let temp2 = s0.wrapping_add(majority);

            working[7] = working[6];
            working[6] = working[5];
            working[5] = working[4];
            working[4] = working[3].wrapping_add(temp1);
            working[3] = working[2];
            working[2] = working[1];
            working[1] = working[0];
            working[0] = temp1.wrapping_add(temp2);
        }
        for (slot, word) in self.state.iter_mut().zip(working.iter()) {
            *slot = slot.wrapping_add(*word);
        }
    }
}

impl Default for Sha256 {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cactus::ENGINE_VERSION;

    fn digest(data: &[u8]) -> String {
        let mut hasher = Sha256::new();
        hasher.update(data);
        hasher.finish_hex()
    }

    #[test]
    fn sha256_matches_the_standard_vectors() {
        assert_eq!(
            digest(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            digest(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            digest(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"),
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
        );
        assert_eq!(
            digest(&vec![b'a'; 1_000_000]),
            "cdc76e5c9914fb9281a1c7e284d73e67f1809a48a497200e046d39ccc7112cd0"
        );
    }

    #[test]
    fn sha256_chunked_updates_match_one_shot() {
        let data: Vec<u8> = (0..10_000u32).map(|i| (i % 251) as u8).collect();
        let mut hasher = Sha256::new();
        // Odd chunk sizes straddle block boundaries every which way.
        for chunk in data.chunks(7) {
            hasher.update(chunk);
        }
        assert_eq!(hasher.finish_hex(), digest(&data));
    }

    #[test]
    fn every_model_source_is_pinned_bigger_than_its_plausibility_floor() {
        for kind in ModelKind::ALL {
            let source = model_source(kind);
            assert!(
                source.bytes >= kind.min_plausible_bytes(),
                "{} sources {} bytes, below its floor {}",
                kind.slug(),
                source.bytes,
                kind.min_plausible_bytes()
            );
            assert!(
                source.url.ends_with(kind.file_name()),
                "{}: {}",
                kind.slug(),
                source.url
            );
            assert_eq!(
                source.sha256.len(),
                64,
                "{}: {}",
                kind.slug(),
                source.sha256
            );
        }
    }

    #[test]
    fn the_engine_source_names_the_pinned_release() {
        assert!(
            ENGINE_SOURCE
                .url
                .contains(&format!("releases/{ENGINE_VERSION}/")),
            "{}",
            ENGINE_SOURCE.url
        );
        assert!(ENGINE_SOURCE.url.ends_with("/linux-x86_64/libcactus.a"));
        assert_eq!(ENGINE_SOURCE.sha256.len(), 64);
    }

    #[test]
    fn only_linux_x86_64_may_download() {
        assert_eq!(download_platform_error("linux", "x86_64"), None);
        for (os, arch) in [
            ("macos", "aarch64"),
            ("windows", "x86_64"),
            ("linux", "aarch64"),
        ] {
            let err = download_platform_error(os, arch).expect("refused");
            assert!(err.contains("linux-x86_64"), "{err}");
            assert!(err.contains(os), "{err}");
        }
    }

    #[test]
    fn an_x86_64_elf_header_is_recognised_and_lookalikes_are_not() {
        let mut header = [0u8; 20];
        header[..4].copy_from_slice(b"\x7fELF");
        header[4] = 2;
        header[5] = 1;
        header[18] = 62;
        assert!(is_x86_64_elf_header(&header));
        assert!(!is_x86_64_elf_header(&header[..19]));
        let mut arm = header;
        arm[18] = 183;
        assert!(!is_x86_64_elf_header(&arm));
        let mut text = header;
        text[1] = b'X';
        assert!(!is_x86_64_elf_header(&text));
    }

    #[test]
    fn the_link_arguments_wrap_the_whole_archive() {
        let args = link_library_args(Path::new("/x/libcactus.a"), Path::new("/x/libcactus.so"));
        assert_eq!(
            args,
            [
                "-shared",
                "-Wl,--whole-archive",
                "/x/libcactus.a",
                "-Wl,--no-whole-archive",
                "-lc++",
                "-lc++abi",
                "-lm",
                "-lpthread",
                "-o",
                "/x/libcactus.so"
            ]
        );
        assert_eq!(LINKER_PROGRAMS, ["cc", "gcc"]);
    }

    #[test]
    fn verification_rejects_a_truncated_file_by_its_size() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("whistle.cact");
        std::fs::write(&path, vec![0u8; 4096]).expect("write");
        let source = model_source(ModelKind::Whistle);

        let err = verify_downloaded_file(&path, &source).expect_err("4096 bytes is truncated");

        assert!(err.contains("4096"), "{err}");
        assert!(err.contains(&source.bytes.to_string()), "{err}");
    }

    #[test]
    fn verification_rejects_the_right_size_with_the_wrong_contents() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("tiny.bin");
        std::fs::write(&path, b"abc").expect("write");
        let source = Source {
            url: "https://example.test/tiny.bin",
            bytes: 3,
            sha256: "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad",
        };
        assert!(
            verify_downloaded_file(&path, &source).is_ok(),
            "the abc vector"
        );

        std::fs::write(&path, b"abd").expect("rewrite");
        let err = verify_downloaded_file(&path, &source).expect_err("abd is not abc");
        assert!(err.contains("sha256"), "{err}");
    }
}
