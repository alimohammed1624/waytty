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
}

pub enum Flush {
    /// Everything was written.
    Done,
    /// The terminal is congested; wait for the fd to become writable.
    Blocked,
}

impl Writer {
    pub fn new(fd: OwnedFd) -> Self {
        Writer { fd, queue: VecDeque::new(), offset: 0, queued: 0, total_written: 0 }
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

    /// Write as much as the terminal accepts without blocking.
    pub fn flush(&mut self) -> io::Result<Flush> {
        while let Some(front) = self.queue.front() {
            let buf = &front[self.offset..];
            let n = unsafe { libc::write(self.fd.as_raw_fd(), buf.as_ptr().cast(), buf.len()) };
            if n < 0 {
                let err = io::Error::last_os_error();
                match err.kind() {
                    io::ErrorKind::WouldBlock => return Ok(Flush::Blocked),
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
    pub fn abandon_queue(&mut self) {
        if self.offset > 0 {
            let front = self.queue.pop_front().unwrap();
            self.queue.clear();
            self.queued = front.len();
            self.queue.push_back(front);
        } else {
            self.queue.clear();
            self.queued = 0;
        }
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
