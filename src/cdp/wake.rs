use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

pub(crate) struct WakePipe {
    read_fd: OwnedFd,
    write_fd: OwnedFd,
}

impl WakePipe {
    pub(crate) fn new() -> io::Result<Self> {
        let mut fds = [-1 as libc::c_int; 2];
        #[cfg(target_os = "linux")]
        {
            // SAFETY: fds points to two writable c_int slots; pipe2 atomically sets O_CLOEXEC|O_NONBLOCK.
            if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC | libc::O_NONBLOCK) } != 0 {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: pipe2 succeeded and returned two newly allocated file descriptors.
            Ok(Self {
                read_fd: unsafe { OwnedFd::from_raw_fd(fds[0]) },
                write_fd: unsafe { OwnedFd::from_raw_fd(fds[1]) },
            })
        }
        #[cfg(not(target_os = "linux"))]
        {
            // SAFETY: fds points to two writable c_int slots.
            if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: pipe succeeded and returned two newly allocated file descriptors.
            let read_fd = unsafe { OwnedFd::from_raw_fd(fds[0]) };
            let write_fd = unsafe { OwnedFd::from_raw_fd(fds[1]) };
            for fd in [read_fd.as_raw_fd(), write_fd.as_raw_fd()] {
                set_nonblocking_cloexec(fd)?;
            }
            Ok(Self { read_fd, write_fd })
        }
    }

    pub(crate) fn read_fd(&self) -> RawFd {
        self.read_fd.as_raw_fd()
    }

    pub(crate) fn write_fd(&self) -> RawFd {
        self.write_fd.as_raw_fd()
    }

    pub(crate) fn wake(&self) {
        let byte = [1u8; 1];
        // SAFETY: write_fd is a valid nonblocking pipe descriptor.
        let _ = unsafe { libc::write(self.write_fd.as_raw_fd(), byte.as_ptr().cast(), 1) };
    }

    pub(crate) fn drain(&self) {
        let mut buf = [0u8; 64];
        loop {
            // SAFETY: read_fd is a valid nonblocking pipe descriptor.
            let n =
                unsafe { libc::read(self.read_fd.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) };
            if n <= 0 {
                break;
            }
        }
    }
}

#[cfg(not(target_os = "linux"))]
fn set_nonblocking_cloexec(fd: RawFd) -> io::Result<()> {
    // SAFETY: fd is a valid open descriptor owned by the caller.
    let fd_flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
    if fd_flags < 0 {
        return Err(io::Error::last_os_error());
    }
    if unsafe { libc::fcntl(fd, libc::F_SETFD, fd_flags | libc::FD_CLOEXEC) } < 0 {
        return Err(io::Error::last_os_error());
    }
    let fl_flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if fl_flags < 0 {
        return Err(io::Error::last_os_error());
    }
    if unsafe { libc::fcntl(fd, libc::F_SETFL, fl_flags | libc::O_NONBLOCK) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PollOutcome {
    Readable,
    Woken,
    Timeout,
}

pub(crate) fn poll_fd_or_wake(
    fd: RawFd,
    wake_rd: RawFd,
    timeout: Option<Duration>,
) -> io::Result<PollOutcome> {
    let deadline = timeout.map(|d| Instant::now() + d);
    loop {
        let timeout_ms: libc::c_int = match deadline {
            None => -1,
            Some(end) => {
                let rem = end.saturating_duration_since(Instant::now());
                if rem.is_zero() {
                    return Ok(PollOutcome::Timeout);
                }
                rem.as_millis().clamp(1, i32::MAX as u128) as libc::c_int
            }
        };
        let mut pfds = [
            libc::pollfd {
                fd,
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: wake_rd,
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        // SAFETY: pfds is a valid 2-element pollfd array.
        let rc = unsafe { libc::poll(pfds.as_mut_ptr(), 2, timeout_ms) };
        if rc < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err);
        }
        if rc == 0 {
            return Ok(PollOutcome::Timeout);
        }
        if (pfds[1].revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR)) != 0 {
            return Ok(PollOutcome::Woken);
        }
        if pfds[0].revents != 0 {
            return Ok(PollOutcome::Readable);
        }
    }
}

pub struct CancelSignal {
    cancelled: AtomicBool,
    wake: Option<WakePipe>,
}

impl CancelSignal {
    pub fn new() -> Self {
        Self {
            cancelled: AtomicBool::new(false),
            wake: WakePipe::new().ok(),
        }
    }

    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::SeqCst);
        if let Some(wake) = &self.wake {
            wake.wake();
        }
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::SeqCst)
    }

    pub(crate) fn wake_fd(&self) -> Option<RawFd> {
        self.wake.as_ref().map(WakePipe::read_fd)
    }
}

impl Default for CancelSignal {
    fn default() -> Self {
        Self::new()
    }
}
