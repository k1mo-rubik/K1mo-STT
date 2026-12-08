use super::Segment;
use crate::dependencies::python_executable;
use serde::Deserialize;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::windows::process::CommandExt;
use std::path::Path;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::AtomicBool;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

const RATE: usize = 16_000;
const MAX_CLIP: usize = RATE * 20;

// Even a long file with continuous speech stays within the encoder's practical
// bounds. Prefer the quietest 100 ms between seconds 15 and 20 for the cut.
fn clip_length(samples: &[f32]) -> usize {
    if samples.len() <= MAX_CLIP {
        return samples.len();
    }
    let start = 15 * RATE;
    let end = MAX_CLIP.min(samples.len() - RATE / 2);
    let window = RATE / 10;
    let quiet = samples[start..end]
        .chunks_exact(window)
        .enumerate()
        .map(|(i, s)| (i, s.iter().map(|x| x * x).sum::<f32>()))
        .min_by(|a, b| a.1.total_cmp(&b.1));
    quiet.map_or(end, |(i, _)| start + i * window + window / 2)
}

// Only these few bootstrap instructions appear on the Windows command line.
// Both UTF-8 sources arrive as exact byte counts before any audio frames.
const BOOTSTRAP: &str =
    "import sys;exec(compile(sys.stdin.buffer.read(int(sys.argv[1])), 'parakeet.py', 'exec'))";
const WORKER_SCRIPT: &[u8] = include_bytes!("parakeet.py");
const GPU_SCRIPT: &[u8] = include_bytes!("parakeet_gpu.py");
const PREFIX: &[u8] = b"\x1eK1MO-PARAKEET-1 ";
const MAX_REPLY: usize = 1024 * 1024;

fn encode_clip(clip: &[f32], short: bool) -> Vec<u8> {
    let mut frame = Vec::with_capacity(5 + 4 * clip.len());
    frame.push(if short { b'S' } else { b'N' });
    frame.extend_from_slice(&(clip.len() as u32).to_le_bytes());
    let peak = clip
        .iter()
        .filter(|v| v.is_finite())
        .fold(0.0_f32, |v, s| v.max(s.abs()));
    let gain = if (0.0001..0.1).contains(&peak) {
        (0.25 / peak).min(16.0)
    } else {
        1.0
    };
    for &sample in clip {
        let value = if sample.is_finite() {
            (sample * gain).clamp(-1.0, 1.0)
        } else {
            0.0
        };
        frame.extend_from_slice(&value.to_le_bytes());
    }
    frame
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Reply {
    Ready { ready: String },
    Clip { segments: Vec<(u64, u64, String)> },
    Error { error: String },
}

fn system_error(e: io::Error) -> String {
    format!("Ошибка рабочего процесса Parakeet: {e}")
}

fn read_reply(pipe: &mut impl BufRead) -> Result<Reply, String> {
    let mut line = Vec::new();
    loop {
        line.clear();
        let n = (&mut *pipe)
            .take(MAX_REPLY as u64 + 1)
            .read_until(b'\n', &mut line)
            .map_err(system_error)?;
        if n == 0 {
            return Err("Рабочий процесс Parakeet закрыл канал".into());
        }
        if n > MAX_REPLY {
            return Err("Превышен размер ответа Parakeet".into());
        }
        // Some native Windows libraries write directly to the original stdout.
        // Ignore their lines, including fragments preceding a protocol record.
        if let Some(offset) = line.windows(PREFIX.len()).position(|s| s == PREFIX) {
            return serde_json::from_slice(&line[offset + PREFIX.len()..])
                .map_err(|e| format!("Некорректный ответ Parakeet: {e}"));
        }
    }
}

fn write_requests(
    mut input: ChildStdin,
    gpu_source: &'static [u8],
    requests: Receiver<Vec<u8>>,
) -> Result<(), String> {
    input.write_all(WORKER_SCRIPT).map_err(system_error)?;
    input.write_all(gpu_source).map_err(system_error)?;
    for frame in requests {
        input.write_all(&frame).map_err(system_error)?;
    }
    Ok(())
}

fn read_diagnostic(mut pipe: impl Read, shared: &Mutex<Vec<u8>>) -> io::Result<()> {
    let mut buf = [0u8; 4096];
    loop {
        let n = pipe.read(&mut buf)?;
        if n == 0 {
            break;
        }
        let mut tail = shared.lock().unwrap_or_else(|e| e.into_inner());
        tail.extend_from_slice(&buf[..n]);
        let excess = tail.len().saturating_sub(4096);
        if excess > 0 {
            tail.drain(..excess);
        }
    }
    Ok(())
}

struct Process(Child);

impl Process {
    fn stop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        self.stop();
    }
}

pub(super) struct Worker {
    process: Process,
    requests: Sender<Vec<u8>>,
    replies: Receiver<Result<Reply, String>>,
    diagnostics: Arc<Mutex<Vec<u8>>>,
}

impl Worker {
    pub(super) fn start(
        model_dir: &Path,
        gpu: Option<u32>,
        cancel: Option<&AtomicBool>,
    ) -> Result<Self, String> {
        super::check_cancel(cancel)?;
        let python = python_executable()?.canonicalize().map_err(system_error)?;
        let gpu_source = if gpu.is_some() { GPU_SCRIPT } else { &[] };
        let device = gpu.map_or_else(|| "cpu".to_owned(), |id| id.to_string());
        let mut process = Process(
            Command::new(python)
                .args(["-B", "-X", "utf8", "-c", BOOTSTRAP])
                .arg(WORKER_SCRIPT.len().to_string())
                .arg(gpu_source.len().to_string())
                .arg(&device)
                .current_dir(model_dir)
                .creation_flags(0x0800_0000)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .map_err(system_error)?,
        );
        let stdin = process
            .0
            .stdin
            .take()
            .ok_or("Недоступен канал аудио Parakeet")?;
        let stdout = process
            .0
            .stdout
            .take()
            .ok_or("Недоступен канал текста Parakeet")?;
        let stderr = process
            .0
            .stderr
            .take()
            .ok_or("Недоступен канал диагностики Parakeet")?;
        let diagnostics = Arc::new(Mutex::new(Vec::with_capacity(8192)));
        let tail = Arc::clone(&diagnostics);
        thread::Builder::new()
            .name("parakeet-stderr".into())
            .spawn(move || {
                let _ = read_diagnostic(stderr, &tail);
            })
            .map_err(system_error)?;
        let (requests, jobs) = mpsc::channel();
        let (events, replies) = mpsc::sync_channel(2);
        let send_error = events.clone();
        thread::Builder::new()
            .name("parakeet-stdin".into())
            .spawn(move || {
                if let Err(error) = write_requests(stdin, gpu_source, jobs) {
                    let _ = send_error.send(Err(error));
                }
            })
            .map_err(system_error)?;
        // Drain stdout even while the child is reading the embedded modules or
        // blocked receiving PCM. Startup libraries can emit native diagnostics.
        thread::Builder::new()
            .name("parakeet-stdout".into())
            .spawn(move || {
                let mut pipe = BufReader::new(stdout);
                loop {
                    let reply = read_reply(&mut pipe);
                    let finished = reply.is_err();
                    if events.send(reply).is_err() || finished {
                        break;
                    }
                }
            })
            .map_err(system_error)?;
        let mut worker = Self {
            process,
            requests,
            replies,
            diagnostics,
        };
        match worker.wait_reply(cancel)? {
            Reply::Ready { ready } if ready == device => Ok(worker),
            _ => {
                Err(worker
                    .invalidate("Parakeet не подтвердил загрузку выбранного устройства".into()))
            }
        }
    }

    pub(super) fn is_alive(&mut self) -> bool {
        matches!(self.process.0.try_wait(), Ok(None))
    }

    fn invalidate(&mut self, mut message: String) -> String {
        self.process.stop();
        // A driver's helper process might still hold a duplicate stderr handle.
        // Use the tail already drained instead of waiting for every handle to close.
        let tail = self.diagnostics.lock().unwrap_or_else(|e| e.into_inner());
        let log = String::from_utf8_lossy(&tail);
        if !log.trim().is_empty() {
            message.push_str(". ");
            message.push_str(log.trim());
        }
        message
    }

    fn wait_reply(&mut self, cancel: Option<&AtomicBool>) -> Result<Reply, String> {
        loop {
            if let Err(error) = super::check_cancel(cancel) {
                self.process.stop();
                return Err(error);
            }
            match self.replies.recv_timeout(Duration::from_millis(60)) {
                Ok(Ok(Reply::Error { error })) | Ok(Err(error)) => {
                    return Err(self.invalidate(error));
                }
                Ok(Ok(reply)) => return Ok(reply),
                Err(RecvTimeoutError::Timeout) if self.is_alive() => continue,
                Err(_) => return Err(self.invalidate("Рабочий процесс Parakeet завершился".into())),
            }
        }
    }

    pub(super) fn recognize(
        &mut self,
        mut samples: &[f32],
        short: bool,
        cancel: Option<&AtomicBool>,
    ) -> Result<Vec<Segment>, String> {
        let mut segments = Vec::new();
        let mut offset = 0_u64;
        while !samples.is_empty() {
            super::check_cancel(cancel)?;
            let (clip, remaining) = samples.split_at(clip_length(samples));
            if self.requests.send(encode_clip(clip, short)).is_err() {
                return Err(self.invalidate("Связь с процессом Parakeet прервана".into()));
            }
            let Reply::Clip { segments: rows } = self.wait_reply(cancel)? else {
                return Err(self.invalidate("Неожиданный ответ процесса Parakeet".into()));
            };
            let duration_ms = clip.len() as u64 / 16;
            let base_ms = offset / 16;
            for (start_ms, end_ms, text) in rows {
                if start_ms > end_ms || end_ms > duration_ms {
                    return Err(
                        self.invalidate("Parakeet вернул некорректные временные метки".into())
                    );
                }
                if !text.trim().is_empty() {
                    segments.push(Segment {
                        start_ms: base_ms + start_ms,
                        end_ms: base_ms + end_ms,
                        text,
                    });
                }
            }
            offset += clip.len() as u64;
            samples = remaining;
        }
        super::check_cancel(cancel)?;
        Ok(segments)
    }
}
