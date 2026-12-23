//! Other processes, through `/proc`.

use std::io;
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::Command;
use std::time::{Duration, Instant};

/// The program a process runs, with its folder.
pub fn path(pid: u32) -> io::Result<PathBuf> {
    std::fs::read_link(format!("/proc/{pid}/exe"))
}

/// Its command line, the arguments separated by spaces.
pub fn command_line(pid: u32) -> Option<String> {
    let bytes = std::fs::read(format!("/proc/{pid}/cmdline")).ok()?;
    let line = bytes
        .split(|b| *b == 0)
        .filter(|a| !a.is_empty())
        .map(String::from_utf8_lossy)
        .collect::<Vec<_>>()
        .join(" ");
    (!line.is_empty()).then_some(line)
}

/// The fields of `/proc/<pid>/stat` after the name: the state first.
fn stat(pid: u32) -> Option<Vec<String>> {
    let text = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    // The name is between brackets and may hold spaces and brackets.
    let (_, rest) = text.rsplit_once(')')?;
    Some(rest.split_whitespace().map(str::to_string).collect())
}

/// The process that started process `pid`.
pub fn parent(pid: u32) -> Option<u32> {
    stat(pid)?.get(1)?.parse().ok()
}

/// One process, not mistaken for a later one with the same number.
#[derive(Debug, Clone)]
pub struct Handle {
    pid: u32,
    started: String,
}

impl Handle {
    pub fn open(pid: u32) -> io::Result<Self> {
        let started = stat(pid)
            .and_then(|s| s.get(19).cloned())
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no such process"))?;
        Ok(Self { pid, started })
    }

    /// Whether it has not ended (one not yet waited for by its parent has).
    pub fn running(&self) -> bool {
        stat(self.pid).is_some_and(|s| {
            s.get(19) == Some(&self.started) && !matches!(s[0].as_str(), "Z" | "X")
        })
    }

    pub fn ended_within(&self, limit: Duration) -> bool {
        let since = Instant::now();
        while self.running() {
            if since.elapsed() >= limit {
                return false;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        true
    }
}

/// The process listening on `port` for 127.0.0.1 (IPv4): `Some(0)` when something listens and
/// its process cannot be told (another user's).
pub fn listener(port: u16) -> Option<u32> {
    let table = std::fs::read_to_string("/proc/net/tcp").ok()?;
    let here = format!("{:08X}", u32::from_ne_bytes([127, 0, 0, 1]));
    let at = format!("{port:04X}");
    // A program on this address answers before one on all of them.
    let inode = table
        .lines()
        .skip(1)
        .filter_map(|line| {
            let fields: Vec<&str> = line.split_whitespace().collect();
            let (address, its_port) = fields.get(1)?.split_once(':')?;
            let listening = fields.get(3) == Some(&"0A");
            let reaches = address == here || address == "00000000";
            (listening && reaches && its_port == at)
                .then(|| Some((address == here, fields.get(9)?.to_string())))?
        })
        .max_by_key(|(exact, _)| *exact)?
        .1;
    Some(owner_of(&format!("socket:[{inode}]")).unwrap_or(0))
}

fn owner_of(socket: &str) -> Option<u32> {
    std::fs::read_dir("/proc")
        .ok()?
        .flatten()
        .find_map(|entry| {
            let pid: u32 = entry.file_name().to_str()?.parse().ok()?;
            std::fs::read_dir(entry.path().join("fd"))
                .ok()?
                .flatten()
                .any(|fd| std::fs::read_link(fd.path()).is_ok_and(|to| to.as_os_str() == socket))
                .then_some(pid)
        })
}

/// Has the kernel kill the child when Wayfinder ends, however it ends. The kernel counts the
/// thread that starts it: start it from one that lasts as long as the child should.
pub fn end_with_us(command: &mut Command) {
    let us = std::process::id();
    // SAFETY: only async-signal-safe calls between fork and exec.
    unsafe {
        command.pre_exec(move || {
            if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) != 0 {
                return Err(io::Error::last_os_error());
            }
            if libc::getppid() as u32 != us {
                return Err(io::Error::from_raw_os_error(libc::ESRCH));
            }
            Ok(())
        });
    }
}
