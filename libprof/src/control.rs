//! External control channel (`--control fifo:<ctl>[,<ack>]`) for gating
//! counter collection and sampling around a workload region.
//!
//! Matches Linux `perf`'s FIFO control protocol: a controller writes newline-
//! or NUL-delimited commands (`enable`, `disable`, `stop`, `ping`) to `<ctl>`
//! and optionally reads `"ack\n"` responses from `<ack>`.

use std::io;
use std::path::PathBuf;
use std::time::Duration;

/// Parsed `--control` specification.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ControlSpec {
    /// Named pipe paths for incoming commands and optional acknowledgements.
    Fifo {
        /// Path to the control FIFO read by the profiler.
        ctl: PathBuf,
        /// Optional path to the acknowledgement FIFO written by the profiler.
        ack: Option<PathBuf>,
    },
}

impl ControlSpec {
    /// Parses a `--control` specification such as `fifo:/tmp/ctl` or
    /// `fifo:/tmp/ctl,/tmp/ack`.
    pub fn parse(spec: &str) -> Result<Self, String> {
        let Some(rest) = spec.strip_prefix("fifo:") else {
            return Err(format!(
                "unsupported --control spec '{spec}': expected 'fifo:<ctl>[,<ack>]'"
            ));
        };
        let (ctl, ack) = match rest.split_once(',') {
            Some((ctl, ack)) => {
                if ack.is_empty() {
                    return Err(format!(
                        "invalid --control spec '{spec}': ack FIFO path is empty"
                    ));
                }
                (ctl, Some(PathBuf::from(ack)))
            }
            None => (rest, None),
        };
        if ctl.is_empty() {
            return Err(format!(
                "invalid --control spec '{spec}': control FIFO path is empty"
            ));
        }
        Ok(Self::Fifo {
            ctl: PathBuf::from(ctl),
            ack,
        })
    }
}

/// Command received over a [`ControlChannel`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ControlCommand {
    /// Enable counter collection / sampling.
    Enable,
    /// Disable (pause) counter collection / sampling.
    Disable,
    /// Stop profiling cleanly.
    Stop,
    /// Health check: acknowledge without changing state.
    Ping,
    /// Unrecognized command string.
    Unknown(String),
}

impl ControlCommand {
    fn parse(raw: &str) -> Option<Self> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return None;
        }
        Some(match trimmed {
            "enable" => Self::Enable,
            "disable" => Self::Disable,
            "stop" => Self::Stop,
            "ping" | "evlist" => Self::Ping,
            other => Self::Unknown(other.to_owned()),
        })
    }
}

/// Live external control channel.
pub struct ControlChannel {
    #[cfg(unix)]
    ctl_fd: libc::c_int,
    #[cfg(unix)]
    ack_fd: Option<libc::c_int>,
    #[cfg(unix)]
    pending: Vec<u8>,
}

impl ControlChannel {
    /// Opens the configured control channel without blocking on peer open.
    pub fn open(spec: &ControlSpec) -> io::Result<Self> {
        #[cfg(unix)]
        {
            let ControlSpec::Fifo { ctl, ack } = spec;
            let ctl_fd = open_fifo_nonblock(ctl)?;
            let ack_fd = match ack {
                Some(path) => match open_fifo_nonblock(path) {
                    Ok(fd) => Some(fd),
                    Err(error) => {
                        unsafe { libc::close(ctl_fd) };
                        return Err(error);
                    }
                },
                None => None,
            };
            Ok(Self {
                ctl_fd,
                ack_fd,
                pending: Vec::new(),
            })
        }
        #[cfg(not(unix))]
        {
            let _ = spec;
            Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "--control fifo is only supported on Unix platforms",
            ))
        }
    }

    /// Waits up to `timeout` for the next complete command from the control FIFO.
    pub fn poll_command(&mut self, timeout: Duration) -> io::Result<Option<ControlCommand>> {
        #[cfg(unix)]
        {
            if let Some(cmd) = self.take_buffered_command() {
                return Ok(Some(cmd));
            }
            let timeout_ms = timeout.as_millis().min(i32::MAX as u128) as libc::c_int;
            let mut pfd = libc::pollfd {
                fd: self.ctl_fd,
                events: libc::POLLIN,
                revents: 0,
            };
            let ready = unsafe { libc::poll(&mut pfd, 1, timeout_ms) };
            if ready < 0 {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::Interrupted {
                    return Ok(None);
                }
                return Err(err);
            }
            if ready == 0 || (pfd.revents & libc::POLLIN) == 0 {
                return Ok(None);
            }
            let mut buf = [0_u8; 512];
            loop {
                let n = unsafe {
                    libc::read(
                        self.ctl_fd,
                        buf.as_mut_ptr().cast::<libc::c_void>(),
                        buf.len(),
                    )
                };
                if n > 0 {
                    self.pending.extend_from_slice(&buf[..n as usize]);
                } else if n == 0 {
                    break;
                } else {
                    let err = io::Error::last_os_error();
                    if err.kind() == io::ErrorKind::WouldBlock
                        || err.kind() == io::ErrorKind::Interrupted
                    {
                        break;
                    }
                    return Err(err);
                }
            }
            Ok(self.take_buffered_command())
        }
        #[cfg(not(unix))]
        {
            std::thread::sleep(timeout);
            Ok(None)
        }
    }

    /// Sends `"ack\n"` on the acknowledgement FIFO, when one was configured.
    pub fn ack(&mut self) -> io::Result<()> {
        #[cfg(unix)]
        {
            let Some(fd) = self.ack_fd else {
                return Ok(());
            };
            const ACK: &[u8] = b"ack\n";
            let mut written = 0;
            while written < ACK.len() {
                let n = unsafe {
                    libc::write(
                        fd,
                        ACK[written..].as_ptr().cast::<libc::c_void>(),
                        ACK.len() - written,
                    )
                };
                if n > 0 {
                    written += n as usize;
                } else {
                    let err = io::Error::last_os_error();
                    if err.kind() == io::ErrorKind::Interrupted {
                        continue;
                    }
                    return Err(err);
                }
            }
            Ok(())
        }
        #[cfg(not(unix))]
        {
            Ok(())
        }
    }

    #[cfg(unix)]
    fn take_buffered_command(&mut self) -> Option<ControlCommand> {
        loop {
            let delimiter = self
                .pending
                .iter()
                .position(|&byte| byte == b'\n' || byte == 0);
            let Some(pos) = delimiter else {
                // Accept a single unterminated known command if a peer wrote
                // without a trailing newline (e.g. `printf enable > ctl`).
                if !self.pending.is_empty() {
                    if let Ok(text) = std::str::from_utf8(&self.pending) {
                        let trimmed = text.trim();
                        if matches!(trimmed, "enable" | "disable" | "stop" | "ping" | "evlist") {
                            let cmd = ControlCommand::parse(trimmed);
                            self.pending.clear();
                            return cmd;
                        }
                    }
                }
                return None;
            };
            let line = self.pending.drain(..=pos).collect::<Vec<u8>>();
            let text = String::from_utf8_lossy(&line[..pos]);
            if let Some(cmd) = ControlCommand::parse(&text) {
                return Some(cmd);
            }
        }
    }
}

#[cfg(unix)]
impl Drop for ControlChannel {
    fn drop(&mut self) {
        unsafe {
            libc::close(self.ctl_fd);
            if let Some(fd) = self.ack_fd {
                libc::close(fd);
            }
        }
    }
}

/// Opens a FIFO with `O_RDWR | O_NONBLOCK | O_CLOEXEC`.
///
/// Using `O_RDWR` keeps both ends open inside the profiler so opening never
/// blocks waiting for a peer, external `echo enable > ctl` writers succeed
/// immediately without causing spurious EOF between commands, and `"ack\n"`
/// writes buffer cleanly even if the peer opens `<ack>` slightly after writing
/// to `<ctl>`.
#[cfg(unix)]
fn open_fifo_nonblock(path: &std::path::Path) -> io::Result<libc::c_int> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;

    let c_path = CString::new(path.as_os_str().as_bytes()).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("control FIFO path contains NUL byte: {}", path.display()),
        )
    })?;
    let fd = unsafe {
        libc::open(
            c_path.as_ptr(),
            libc::O_RDWR | libc::O_NONBLOCK | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return Err(io::Error::new(
            io::Error::last_os_error().kind(),
            format!(
                "failed to open control FIFO '{}': {}",
                path.display(),
                io::Error::last_os_error()
            ),
        ));
    }
    Ok(fd)
}
