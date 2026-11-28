//! Non-blocking, bounded output queue for the terminal.
//!
//! Data is queued as segments that each end on an escape-sequence boundary,
//! so on shutdown we can finish the segment that is partially written and
//! drop the rest without leaving the terminal inside an APC string.

use std::collections::VecDeque;
use std::io;
use std::os::fd::{AsRawFd, OwnedFd};

pub struct Writer {
    fd: OwnedFd,
    queue: VecDeque<Vec<u8>>,
    /// Bytes of the front segment already written.
    offset: usize,
    queued: usize,
    pub total_written: u64,
    /// write() calls and EAGAINs since `take_counters`.
    writes: u64,
    eagain: u64,
}

pub enum Flush {
    /// Everything was written.
    Done,
    /// The terminal is congested; wait for the fd to become writable.
    Blocked,
}

impl Writer {
    pub fn new(fd: OwnedFd) -> Self {
        Writer { fd, queue: VecDeque::new(), offset: 0, queued: 0, total_written: 0, writes: 0, eagain: 0 }
    }

    pub fn push(&mut self, seg: Vec<u8>) {
        if seg.is_empty() {
            return;
        }
        self.queued += seg.len();
        self.queue.push_back(seg);
    }

    pub fn extend(&mut self, segs: impl IntoIterator<Item = Vec<u8>>) {
        for s in segs {
            self.push(s);
        }
    }

    /// Bytes queued but not yet written.
    pub fn pending(&self) -> usize {
        self.queued - self.offset
    }

    /// (write calls, EAGAINs) since the last call.
    pub fn take_counters(&mut self) -> (u64, u64) {
        (std::mem::take(&mut self.writes), std::mem::take(&mut self.eagain))
    }

    /// Write as much as the terminal accepts without blocking.
    pub fn flush(&mut self) -> io::Result<Flush> {
        let r = self.flush_inner();
        crate::tty::note_output_state(self.offset > 0, None);
        r
    }

    fn flush_inner(&mut self) -> io::Result<Flush> {
        while let Some(front) = self.queue.front() {
            if self.offset == 0
                && let Some(open) = chunk_state(front) {
                    crate::tty::note_output_state(false, Some(open));
                }
            let buf = &front[self.offset..];
            let n = unsafe { libc::write(self.fd.as_raw_fd(), buf.as_ptr().cast(), buf.len()) };
            self.writes += 1;
            if n < 0 {
                let err = io::Error::last_os_error();
                match err.kind() {
                    io::ErrorKind::WouldBlock => {
                        self.eagain += 1;
                        return Ok(Flush::Blocked);
                    }
                    io::ErrorKind::Interrupted => continue,
                    _ => return Err(err),
                }
            }
            let n = n as usize;
            self.total_written += n as u64;
            self.offset += n;
            if self.offset == front.len() {
                self.queued -= front.len();
                self.offset = 0;
                self.queue.pop_front();
            }
        }
        Ok(Flush::Done)
    }

    /// For shutdown: finish the partially written segment (so the terminal is
    /// not left inside an escape sequence) and discard everything else.
    /// Returns whether whole segments were dropped.
    pub fn abandon_queue(&mut self) -> bool {
        let whole = self.queue.len() - usize::from(self.offset > 0);
        if self.offset > 0 {
            let front = self.queue.pop_front().unwrap();
            self.queue.clear();
            self.queued = front.len();
            self.queue.push_back(front);
        } else {
            self.queue.clear();
            self.queued = 0;
        }
        whole > 0
    }

    /// Blocking flush with a deadline, used during shutdown.
    pub fn flush_blocking(&mut self, timeout: std::time::Duration) {
        let deadline = std::time::Instant::now() + timeout;
        loop {
            match self.flush() {
                Ok(Flush::Done) | Err(_) => return,
                Ok(Flush::Blocked) => {
                    let left = deadline.saturating_duration_since(std::time::Instant::now());
                    if left.is_zero() {
                        return;
                    }
                    let mut pfd =
                        libc::pollfd { fd: self.fd.as_raw_fd(), events: libc::POLLOUT, revents: 0 };
                    unsafe { libc::poll(&mut pfd, 1, left.as_millis().min(1000) as i32) };
                }
            }
        }
    }
}

/// For a kitty graphics command, whether it leaves a chunked transmission
/// open (`m=1`) or closes it (`m=0`). `None` for anything else.
fn chunk_state(seg: &[u8]) -> Option<bool> {
    let rest = seg.strip_prefix(b"\x1b_G")?;
    let end = rest.iter().position(|&c| c == b';' || c == 0x1b).unwrap_or(rest.len());
    rest[..end].split(|&c| c == b',').find_map(|kv| match kv {
        b"m=1" => Some(true),
        b"m=0" => Some(false),
        _ => None,
    })
}

#[cfg(test)]
mod tests {
    use super::chunk_state;

    #[test]
    fn chunk_states() {
        assert_eq!(chunk_state(b"\x1b_Ga=T,i=1,m=1;AAAA\x1b\\"), Some(true));
        assert_eq!(chunk_state(b"\x1b_Gm=1;AAAA\x1b\\"), Some(true));
        assert_eq!(chunk_state(b"\x1b_Gm=0;AAAA\x1b\\"), Some(false));
        assert_eq!(chunk_state(b"\x1b_Ga=f,i=1;AAAA\x1b\\"), None);
        assert_eq!(chunk_state(b"\x1b[?2026h"), None);
    }
}
