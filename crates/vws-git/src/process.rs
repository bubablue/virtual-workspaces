use std::io::{self, Read, Write};
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

#[derive(Debug, Clone)]
pub struct Captured {
    pub code: Option<i32>,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

impl Captured {
    pub fn success(&self) -> bool {
        self.code == Some(0)
    }

    pub fn stderr_tail(&self, limit: usize) -> String {
        let text = String::from_utf8_lossy(&self.stderr);
        let text = if text.trim().is_empty() { String::from_utf8_lossy(&self.stdout) } else { text };
        let trimmed = text.trim();
        let start = trimmed.len().saturating_sub(limit);
        let start = (start..trimmed.len()).find(|i| trimmed.is_char_boundary(*i)).unwrap_or(trimmed.len());
        trimmed[start..].to_string()
    }
}

pub fn run(mut command: Command, input: Option<&[u8]>, timeout: Duration) -> io::Result<Captured> {
    command.stdin(if input.is_some() { Stdio::piped() } else { Stdio::null() }).stdout(Stdio::piped()).stderr(Stdio::piped()).process_group(0);
    let mut child = command.spawn()?;
    let pid = child.id() as libc::pid_t;
    let writer = match (child.stdin.take(), input) {
        (Some(mut stdin), Some(input)) => {
            let input = input.to_vec();
            Some(thread::spawn(move || {
                let _ = stdin.write_all(&input);
            }))
        }
        _ => None,
    };
    let mut stdout = child.stdout.take().ok_or_else(|| io::Error::other("missing stdout pipe"))?;
    let mut stderr = child.stderr.take().ok_or_else(|| io::Error::other("missing stderr pipe"))?;
    let out = thread::spawn(move || {
        let mut buffer = Vec::new();
        let _ = stdout.read_to_end(&mut buffer);
        buffer
    });
    let err = thread::spawn(move || {
        let mut buffer = Vec::new();
        let _ = stderr.read_to_end(&mut buffer);
        buffer
    });
    let (sender, receiver) = mpsc::channel();
    let waiter = thread::spawn(move || {
        let _ = sender.send(child.wait());
    });
    let status = match receiver.recv_timeout(timeout) {
        Ok(status) => status?,
        Err(_) => {
            unsafe {
                libc::kill(-pid, libc::SIGKILL);
            }
            let _ = receiver.recv();
            let _ = waiter.join();
            return Err(io::Error::new(io::ErrorKind::TimedOut, "the command timed out"));
        }
    };
    let _ = waiter.join();
    if let Some(writer) = writer {
        let _ = writer.join();
    }
    let stdout = out.join().unwrap_or_default();
    let stderr = err.join().unwrap_or_default();
    Ok(Captured { code: status.code(), stdout, stderr })
}
