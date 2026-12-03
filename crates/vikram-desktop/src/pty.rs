//! One PTY child and the bytes it produces.

use std::io::{Read, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, TryRecvError, channel};
use std::sync::{Arc, Mutex};
use std::thread;

use portable_pty::{Child, CommandBuilder, MasterPty, PtySize, native_pty_system};

pub struct Pty {
    writer: Mutex<Box<dyn Write + Send>>,
    master: Mutex<Box<dyn MasterPty + Send>>,
    child: Mutex<Box<dyn Child + Send + Sync>>,
    output: Receiver<Vec<u8>>,
    alive: Arc<AtomicBool>,
}

impl Pty {
    pub fn spawn(command: CommandBuilder, columns: u16, lines: u16) -> Result<Self, String> {
        let pair = native_pty_system()
            .openpty(PtySize {
                rows: lines.max(1),
                cols: columns.max(1),
                pixel_width: 0,
                pixel_height: 0,
            })
            .map_err(|error| format!("cannot open a PTY: {error}"))?;
        let child = pair
            .slave
            .spawn_command(command)
            .map_err(|error| format!("cannot start the terminal process: {error}"))?;
        drop(pair.slave);

        let master = pair.master;
        let writer = master
            .take_writer()
            .map_err(|error| format!("cannot write to the PTY: {error}"))?;
        let mut reader = master
            .try_clone_reader()
            .map_err(|error| format!("cannot read from the PTY: {error}"))?;

        let (sender, output) = channel();
        let alive = Arc::new(AtomicBool::new(true));
        let reader_alive = alive.clone();
        thread::spawn(move || {
            let mut buffer = [0u8; 8192];
            loop {
                match reader.read(&mut buffer) {
                    Ok(0) => break,
                    Ok(read) => {
                        if sender.send(buffer[..read].to_vec()).is_err() {
                            break;
                        }
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(_) => break,
                }
            }
            reader_alive.store(false, Ordering::Relaxed);
        });

        Ok(Self {
            writer: Mutex::new(writer),
            master: Mutex::new(master),
            child: Mutex::new(child),
            output,
            alive,
        })
    }

    pub fn drain(&mut self) -> Vec<Vec<u8>> {
        let mut chunks = Vec::new();
        loop {
            match self.output.try_recv() {
                Ok(chunk) => chunks.push(chunk),
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => break,
            }
        }
        chunks
    }

    pub fn write(&self, bytes: &[u8]) -> Result<(), String> {
        let mut writer = self
            .writer
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        writer
            .write_all(bytes)
            .and_then(|()| writer.flush())
            .map_err(|error| format!("cannot write to the PTY: {error}"))
    }

    pub fn resize(&self, columns: u16, lines: u16) -> Result<(), String> {
        let master = self
            .master
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        master
            .resize(PtySize {
                rows: lines.max(1),
                cols: columns.max(1),
                pixel_width: 0,
                pixel_height: 0,
            })
            .map_err(|error| format!("cannot resize the PTY: {error}"))
    }

    pub fn alive(&self) -> bool {
        self.alive.load(Ordering::Relaxed)
    }

    pub fn kill(&self) {
        let mut child = self.child.lock().unwrap_or_else(|error| error.into_inner());
        let _ = child.kill();
    }
}

impl Drop for Pty {
    fn drop(&mut self) {
        self.kill();
    }
}
