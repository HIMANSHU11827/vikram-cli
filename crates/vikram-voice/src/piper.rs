//! Resident Piper TTS worker: keeps one `piper --json-input` child alive across utterances so
//! the ONNX voice model is loaded once per session instead of on every sentence or reply.

use crate::VoiceError;
use crate::cancel::CancelToken;
use crate::helpers::{Scratch, missing_tool_message};
use std::fs;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

const POLL: Duration = Duration::from_millis(20);
const DROP_GRACE: Duration = Duration::from_millis(50);
const STDERR_CAP: usize = 4 * 1024;

pub(crate) enum ResidentError {
    Cancelled,
    Timeout(u64),
    Died(String),
}

pub(crate) fn resident_args(
    voice: &Path,
    output_dir: &Path,
    length_scale: &str,
    volume: f32,
) -> Vec<String> {
    vec![
        "--model".to_owned(),
        voice.to_string_lossy().into_owned(),
        "--json-input".to_owned(),
        "--output_dir".to_owned(),
        output_dir.to_string_lossy().into_owned(),
        "--length_scale".to_owned(),
        length_scale.to_owned(),
        "--volume".to_owned(),
        format!("{:.2}", volume.clamp(0.0, 1.0)),
    ]
}

pub(crate) struct ResidentPiper {
    program: String,
    stdin: Option<ChildStdin>,
    stdout_rx: mpsc::Receiver<io::Result<String>>,
    stderr_tail: Arc<Mutex<String>>,
    // Declared before `scratch` so `Drop` reaps the child before the directory is removed.
    child: Child,
    scratch: Scratch,
    seq: u64,
}

impl ResidentPiper {
    pub(crate) fn spawn(
        program: &str,
        voice: &Path,
        length_scale: &str,
        volume: f32,
    ) -> Result<Self, VoiceError> {
        let scratch = Scratch::new()?;
        let args = resident_args(voice, scratch.path(), length_scale, volume);
        let mut child = Command::new(program)
            .args(&args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|err| {
                if err.kind() == io::ErrorKind::NotFound {
                    VoiceError::MissingHelper(missing_tool_message(program))
                } else {
                    VoiceError::Helper(format!("cannot run `{program}`: {err}"))
                }
            })?;

        let stdin = child.stdin.take();
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| VoiceError::Helper(format!("`{program}` has no stdout pipe")))?;
        let stderr = child.stderr.take();

        let (stdout_tx, stdout_rx) = mpsc::channel();
        std::thread::spawn(move || {
            let mut reader = BufReader::new(stdout);
            loop {
                let mut line = String::new();
                match reader.read_line(&mut line) {
                    Ok(0) => break,
                    Ok(_) => {
                        if stdout_tx.send(Ok(line)).is_err() {
                            break;
                        }
                    }
                    Err(err) => {
                        let _ = stdout_tx.send(Err(err));
                        break;
                    }
                }
            }
        });

        let stderr_tail = Arc::new(Mutex::new(String::new()));
        if let Some(mut stderr) = stderr {
            let tail = Arc::clone(&stderr_tail);
            std::thread::spawn(move || {
                let mut buf = [0u8; 1024];
                loop {
                    match stderr.read(&mut buf) {
                        Ok(0) | Err(_) => break,
                        Ok(read) => {
                            let chunk = String::from_utf8_lossy(&buf[..read]);
                            let mut guard = tail.lock().unwrap_or_else(|err| err.into_inner());
                            guard.push_str(&chunk);
                            if guard.len() > STDERR_CAP {
                                let mut cut = guard.len() - STDERR_CAP;
                                while cut < guard.len() && !guard.is_char_boundary(cut) {
                                    cut += 1;
                                }
                                guard.drain(..cut);
                            }
                        }
                    }
                }
            });
        }

        Ok(Self {
            program: program.to_owned(),
            stdin,
            stdout_rx,
            stderr_tail,
            child,
            scratch,
            seq: 0,
        })
    }

    pub(crate) fn synthesize(
        &mut self,
        text: &str,
        timeout_secs: u64,
        cancel: &CancelToken,
    ) -> std::result::Result<Vec<u8>, ResidentError> {
        self.synthesize_within(
            text,
            Duration::from_secs(timeout_secs),
            timeout_secs,
            cancel,
        )
    }

    fn synthesize_within(
        &mut self,
        text: &str,
        timeout: Duration,
        reported_timeout_secs: u64,
        cancel: &CancelToken,
    ) -> std::result::Result<Vec<u8>, ResidentError> {
        if cancel.is_cancelled() {
            return Err(ResidentError::Cancelled);
        }
        let output_path = self.scratch.path().join(format!("utt-{}.wav", self.seq));
        self.seq = self.seq.saturating_add(1);
        let payload = serde_json::json!({
            "text": text,
            "output_file": output_path.to_string_lossy(),
        });
        let Some(stdin) = self.stdin.as_mut() else {
            return Err(ResidentError::Died(self.diagnose("stdin closed")));
        };
        if let Err(err) = writeln!(stdin, "{payload}").and_then(|()| stdin.flush()) {
            return Err(ResidentError::Died(
                self.diagnose(&format!("write failed: {err}")),
            ));
        }

        let deadline = Instant::now() + timeout;
        let reported = loop {
            if cancel.is_cancelled() {
                return Err(ResidentError::Cancelled);
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(ResidentError::Timeout(reported_timeout_secs));
            }
            match self.stdout_rx.recv_timeout(POLL.min(remaining)) {
                Ok(Ok(line)) => {
                    let trimmed = line.trim();
                    if trimmed.is_empty() {
                        return Err(ResidentError::Died(self.diagnose("empty output line")));
                    }
                    break PathBuf::from(trimmed);
                }
                Ok(Err(err)) => {
                    return Err(ResidentError::Died(
                        self.diagnose(&format!("read failed: {err}")),
                    ));
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    return Err(ResidentError::Died(self.diagnose("exited unexpectedly")));
                }
            }
        };

        let actual = if output_path.is_file() {
            output_path.clone()
        } else if reported.is_file() {
            reported.clone()
        } else {
            return Err(ResidentError::Died(self.diagnose(&format!(
                "did not write output file {}",
                output_path.display()
            ))));
        };

        let bytes = fs::read(&actual)
            .map_err(|err| ResidentError::Died(self.diagnose(&format!("read speech: {err}"))))?;
        let _ = fs::remove_file(&actual);
        if reported != actual {
            let _ = fs::remove_file(&reported);
        }
        Ok(bytes)
    }

    fn diagnose(&mut self, fallback: &str) -> String {
        let status = self
            .child
            .try_wait()
            .ok()
            .flatten()
            .map(|s| format!("exited {s}"))
            .unwrap_or_else(|| fallback.to_owned());
        let tail = self
            .stderr_tail
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .trim()
            .to_owned();
        if tail.is_empty() {
            format!("`{}` {status}", self.program)
        } else {
            format!("`{}` {status}: {tail}", self.program)
        }
    }
}

impl Drop for ResidentPiper {
    fn drop(&mut self) {
        drop(self.stdin.take());
        let deadline = Instant::now() + DROP_GRACE;
        while Instant::now() < deadline {
            match self.child.try_wait() {
                Ok(Some(_)) | Err(_) => return,
                Ok(None) => std::thread::sleep(Duration::from_millis(5)),
            }
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    fn write_mock_script(dir: &Path, name: &str, body: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let path = dir.join(name);
        fs::write(&path, body).unwrap();
        let mut perms = fs::metadata(&path).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&path, perms).unwrap();
        path
    }

    #[test]
    fn resident_args_include_json_input_and_output_dir() {
        let args = resident_args(
            Path::new("/voices/en_GB-alan-low.onnx"),
            Path::new("/tmp/out"),
            "0.75",
            1.5,
        );
        assert_eq!(
            args,
            vec![
                "--model",
                "/voices/en_GB-alan-low.onnx",
                "--json-input",
                "--output_dir",
                "/tmp/out",
                "--length_scale",
                "0.75",
                "--volume",
                "1.00",
            ]
        );
    }

    #[cfg(unix)]
    #[test]
    fn resident_worker_reuses_one_process_across_utterances_and_cleans_up_on_drop() {
        let dir = Scratch::new().unwrap();
        let voice = dir.path().join("voice.onnx");
        fs::write(&voice, b"fake").unwrap();
        let pid_file = dir.path().join("alive.pid");
        let script = write_mock_script(
            dir.path(),
            "mock-piper.sh",
            &format!(
                "#!/bin/sh\necho $$ > \"{}\"\nwhile IFS= read -r line; do\n  out=$(printf '%s' \"$line\" | sed -n 's/.*\"output_file\":\"\\([^\"]*\\)\".*/\\1/p')\n  printf 'PID=%s:%s' \"$$\" \"$line\" > \"$out\"\n  printf '%s\\n' \"$out\"\ndone\n",
                pid_file.display()
            ),
        );

        let cancel = CancelToken::new();
        let pid_from_u1;
        {
            let mut worker =
                ResidentPiper::spawn(&script.to_string_lossy(), &voice, "1.00", 1.0).unwrap();
            let u1 = worker
                .synthesize("first utterance", 5, &cancel)
                .ok()
                .expect("first utterance succeeds");
            let u2 = worker
                .synthesize("second utterance", 5, &cancel)
                .ok()
                .expect("second utterance succeeds");
            let s1 = String::from_utf8(u1).unwrap();
            let s2 = String::from_utf8(u2).unwrap();
            pid_from_u1 = s1.split(':').next().unwrap().to_owned();
            let pid_from_u2 = s2.split(':').next().unwrap().to_owned();
            assert_eq!(
                pid_from_u1, pid_from_u2,
                "both utterances must run in the same resident process"
            );
            assert!(s1.contains("first utterance"));
            assert!(s2.contains("second utterance"));
            // Temp WAV files are removed immediately after reading.
            assert_eq!(fs::read_dir(worker.scratch.path()).unwrap().count(), 0);
        }

        // After drop, the resident child process must be gone (signal 0 fails).
        let pid: i32 = pid_from_u1.strip_prefix("PID=").unwrap().parse().unwrap();
        let alive = Command::new("kill")
            .args(["-0", &pid.to_string()])
            .status()
            .is_ok_and(|s| s.success());
        assert!(!alive, "resident piper process {pid} must exit on drop");
    }

    #[cfg(unix)]
    #[test]
    fn cancel_aborts_resident_synthesis_promptly() {
        let dir = Scratch::new().unwrap();
        let voice = dir.path().join("voice.onnx");
        fs::write(&voice, b"fake").unwrap();
        let script = write_mock_script(
            dir.path(),
            "slow-piper.sh",
            "#!/bin/sh\nIFS= read -r _line\nexec sleep 10\n",
        );

        let cancel = CancelToken::new();
        let trigger = cancel.clone();
        let stopper = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(80));
            trigger.cancel();
        });

        let mut worker =
            ResidentPiper::spawn(&script.to_string_lossy(), &voice, "1.00", 1.0).unwrap();
        let started = Instant::now();
        let result = worker.synthesize("hang", 10, &cancel);
        stopper.join().unwrap();
        assert!(matches!(result, Err(ResidentError::Cancelled)));
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "cancel must interrupt promptly"
        );
    }

    #[cfg(unix)]
    #[test]
    fn timeout_aborts_resident_synthesis_promptly() {
        let dir = Scratch::new().unwrap();
        let voice = dir.path().join("voice.onnx");
        fs::write(&voice, b"fake").unwrap();
        let script = write_mock_script(
            dir.path(),
            "hang-piper.sh",
            "#!/bin/sh\nIFS= read -r _line\nexec sleep 10\n",
        );

        let mut worker =
            ResidentPiper::spawn(&script.to_string_lossy(), &voice, "1.00", 1.0).unwrap();
        let started = Instant::now();
        let result =
            worker.synthesize_within("hang", Duration::from_millis(80), 60, &CancelToken::new());
        assert!(matches!(result, Err(ResidentError::Timeout(60))));
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "timeout must return promptly"
        );
    }

    #[cfg(unix)]
    #[test]
    fn died_worker_reports_stderr_detail_and_missing_binary_reports_missing_helper() {
        let dir = Scratch::new().unwrap();
        let voice = dir.path().join("voice.onnx");
        fs::write(&voice, b"fake").unwrap();

        let missing = ResidentPiper::spawn("piper-does-not-exist-test", &voice, "1.00", 1.0);
        assert!(matches!(missing, Err(VoiceError::MissingHelper(_))));

        let script = write_mock_script(
            dir.path(),
            "fail-piper.sh",
            "#!/bin/sh\necho 'model failed to load' >&2\nexit 3\n",
        );
        let mut worker =
            ResidentPiper::spawn(&script.to_string_lossy(), &voice, "1.00", 1.0).unwrap();
        let err = worker
            .synthesize("hello", 5, &CancelToken::new())
            .err()
            .expect("exiting helper must report Died");
        match err {
            ResidentError::Died(detail) => {
                assert!(detail.contains("model failed to load"), "{detail}");
            }
            other => panic!(
                "expected Died, got {}",
                match other {
                    ResidentError::Cancelled => "Cancelled",
                    ResidentError::Timeout(_) => "Timeout",
                    ResidentError::Died(_) => "Died",
                }
            ),
        }
    }

    #[cfg(unix)]
    #[test]
    fn resident_worker_reads_reported_path_when_helper_chooses_its_own_filename() {
        let dir = Scratch::new().unwrap();
        let voice = dir.path().join("voice.onnx");
        fs::write(&voice, b"fake").unwrap();
        let script = write_mock_script(
            dir.path(),
            "alt-path-piper.sh",
            "#!/bin/sh\noutdir=\"\"\nwhile [ $# -gt 0 ]; do\n  case \"$1\" in\n    --output_dir) outdir=\"$2\"; shift 2 ;;\n    *) shift ;;\n  esac\ndone\nwhile IFS= read -r _line; do\n  alt=\"$outdir/custom-name.wav\"\n  printf 'ALT-WAV' > \"$alt\"\n  printf '%s\\n' \"$alt\"\ndone\n",
        );

        let mut worker =
            ResidentPiper::spawn(&script.to_string_lossy(), &voice, "1.00", 1.0).unwrap();
        let bytes = worker
            .synthesize("hello", 5, &CancelToken::new())
            .ok()
            .expect("reported path fallback succeeds");
        assert_eq!(bytes, b"ALT-WAV");
        assert_eq!(fs::read_dir(worker.scratch.path()).unwrap().count(), 0);
    }
}
