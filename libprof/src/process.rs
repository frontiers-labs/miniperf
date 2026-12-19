use std::cell::Cell;
use std::ffi::CString;
use std::path::{Path, PathBuf};
use std::time::Duration;

#[derive(Debug)]
/// A child process suspended before `execve` so counters can be attached.
pub struct Process {
    pid: i32,
    #[cfg(not(target_os = "macos"))]
    write_fd: Cell<Option<libc::c_int>>,
    #[cfg(not(target_os = "macos"))]
    err_read_fd: Cell<Option<libc::c_int>>,
    /// Set once the child has been observed to exit (via `wait`). Until the
    /// process is reaped it lingers as a zombie, which keeps its accounting
    /// (e.g. `proc_pid_rusage` cycles/instructions) queryable by a counting
    /// driver's `stop()` even though the child has already finished.
    exited: Cell<bool>,
    reaped: Cell<bool>,
    exit_code: Cell<Option<i32>>,
    cpu_times: Cell<Option<(Duration, Duration)>>,
}

/// Resolve a program name before spawning.
///
/// Bare names (containing no `/`) are searched along `PATH`, returning a clear
/// `NotFound` error before any perf counters are opened. Explicit paths are
/// checked for existence so missing binaries fail fast with a clean error.
fn resolve_executable(program: &str) -> Result<PathBuf, std::io::Error> {
    if program.is_empty() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "executable name is empty",
        ));
    }
    if program.contains('/') {
        let path = PathBuf::from(program);
        let meta = std::fs::metadata(&path).map_err(|err| {
            std::io::Error::new(err.kind(), format!("cannot execute '{program}': {err}"))
        })?;
        if meta.is_dir() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                format!("cannot execute '{program}': is a directory"),
            ));
        }
        return Ok(path);
    }

    let Some(path_env) = std::env::var_os("PATH") else {
        return Err(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            format!("command '{program}' not found (PATH is unset)"),
        ));
    };

    for dir in std::env::split_paths(&path_env) {
        let candidate = if dir.as_os_str().is_empty() {
            Path::new(".").join(program)
        } else {
            dir.join(program)
        };
        if !candidate.is_file() {
            continue;
        }
        if let Ok(c_path) = CString::new(candidate.as_os_str().as_encoded_bytes()) {
            if unsafe { libc::access(c_path.as_ptr(), libc::X_OK) } == 0 {
                return Ok(candidate);
            }
        }
    }

    Err(std::io::Error::new(
        std::io::ErrorKind::NotFound,
        format!("command '{program}' not found in PATH"),
    ))
}

#[cfg(not(target_os = "macos"))]
fn set_cloexec(fd: libc::c_int) -> Result<(), std::io::Error> {
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
    if flags == -1 {
        return Err(std::io::Error::last_os_error());
    }
    if unsafe { libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC) } == -1 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

impl Process {
    /// Creates a child process suspended until [`Process::cont`] is called.
    pub fn new(args: &[String], env: &[(String, String)]) -> Result<Self, std::io::Error> {
        #[cfg(target_os = "macos")]
        {
            Self::new_macos_suspended(args, env)
        }

        #[cfg(not(target_os = "macos"))]
        {
            Self::new_fork_gated(args, env)
        }
    }

    #[cfg(target_os = "macos")]
    fn new_macos_suspended(
        args: &[String],
        env: &[(String, String)],
    ) -> Result<Self, std::io::Error> {
        if args.is_empty() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "process command is empty",
            ));
        }

        let resolved = resolve_executable(&args[0])?;
        let prog = CString::new(resolved.as_os_str().as_encoded_bytes())
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e))?;
        let c_args: Vec<CString> = args
            .iter()
            .map(|arg| CString::new(arg.as_str()))
            .collect::<Result<_, _>>()?;
        let mut c_arg_ptrs: Vec<*mut libc::c_char> = c_args
            .iter()
            .map(|arg| arg.as_ptr() as *mut libc::c_char)
            .collect();
        c_arg_ptrs.push(std::ptr::null_mut());

        let c_env: Vec<CString> = std::env::vars()
            .filter(|(key, _)| !env.iter().any(|(override_key, _)| override_key == key))
            .chain(env.iter().cloned())
            .map(|(key, val)| CString::new(format!("{key}={val}")))
            .collect::<Result<_, _>>()?;
        let mut c_env_ptrs: Vec<*mut libc::c_char> = c_env
            .iter()
            .map(|entry| entry.as_ptr() as *mut libc::c_char)
            .collect();
        c_env_ptrs.push(std::ptr::null_mut());

        let mut attr: libc::posix_spawnattr_t = std::ptr::null_mut();
        let init_rc = unsafe { libc::posix_spawnattr_init(&mut attr) };
        if init_rc != 0 {
            return Err(std::io::Error::from_raw_os_error(init_rc));
        }

        let flags = libc::POSIX_SPAWN_START_SUSPENDED as libc::c_short;
        let flags_rc = unsafe { libc::posix_spawnattr_setflags(&mut attr, flags) };
        if flags_rc != 0 {
            unsafe { libc::posix_spawnattr_destroy(&mut attr) };
            return Err(std::io::Error::from_raw_os_error(flags_rc));
        }

        let mut pid = 0;
        let spawn_rc = unsafe {
            libc::posix_spawn(
                &mut pid,
                prog.as_ptr(),
                std::ptr::null(),
                &attr,
                c_arg_ptrs.as_ptr(),
                c_env_ptrs.as_ptr(),
            )
        };
        unsafe { libc::posix_spawnattr_destroy(&mut attr) };
        if spawn_rc != 0 {
            return Err(std::io::Error::from_raw_os_error(spawn_rc));
        }

        Ok(Process {
            pid,
            exited: Cell::new(false),
            reaped: Cell::new(false),
            exit_code: Cell::new(None),
            cpu_times: Cell::new(None),
        })
    }

    #[cfg(not(target_os = "macos"))]
    fn new_fork_gated(args: &[String], env: &[(String, String)]) -> Result<Self, std::io::Error> {
        if args.is_empty() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "process command is empty",
            ));
        }

        let resolved = resolve_executable(&args[0])?;

        // Prepare all CStrings and pointer arrays in the parent before fork() so
        // the child executes only async-signal-safe operations and never allocates,
        // panics, or returns Err into parent code.
        let prog = CString::new(resolved.as_os_str().as_encoded_bytes())
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e))?;
        let c_args: Vec<CString> = args
            .iter()
            .map(|arg| {
                CString::new(arg.as_str())
                    .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e))
            })
            .collect::<Result<Vec<_>, _>>()?;
        let mut c_arg_ptrs: Vec<*const libc::c_char> =
            c_args.iter().map(|arg| arg.as_ptr()).collect();
        c_arg_ptrs.push(std::ptr::null());

        let c_env: Vec<CString> = std::env::vars()
            .filter(|(key, _)| {
                key != "MPERF_PROFILE_ROOT_PID"
                    && !env.iter().any(|(override_key, _)| override_key == key)
            })
            .chain(env.iter().cloned())
            .map(|(key, val)| {
                CString::new(format!("{key}={val}"))
                    .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e))
            })
            .collect::<Result<Vec<_>, _>>()?;
        let mut c_env_ptrs: Vec<*const libc::c_char> = Vec::with_capacity(c_env.len() + 2);
        c_env_ptrs.extend(c_env.iter().map(|entry| entry.as_ptr()));
        // Reserve two trailing slots: MPERF_PROFILE_ROOT_PID=<child_pid> and NULL.
        let root_pid_slot = c_env_ptrs.len();
        c_env_ptrs.push(std::ptr::null());
        c_env_ptrs.push(std::ptr::null());

        let mut pipe_fds: [libc::c_int; 2] = [-1; 2];
        if unsafe { libc::pipe(pipe_fds.as_mut_ptr()) } == -1 {
            return Err(std::io::Error::last_os_error());
        }
        let mut err_fds: [libc::c_int; 2] = [-1; 2];
        if unsafe { libc::pipe(err_fds.as_mut_ptr()) } == -1 {
            let err = std::io::Error::last_os_error();
            unsafe {
                libc::close(pipe_fds[0]);
                libc::close(pipe_fds[1]);
            }
            return Err(err);
        }
        for fd in [pipe_fds[0], pipe_fds[1], err_fds[0], err_fds[1]] {
            if let Err(err) = set_cloexec(fd) {
                unsafe {
                    libc::close(pipe_fds[0]);
                    libc::close(pipe_fds[1]);
                    libc::close(err_fds[0]);
                    libc::close(err_fds[1]);
                }
                return Err(err);
            }
        }

        let child_pid = unsafe { libc::fork() };
        if child_pid == -1 {
            let err = std::io::Error::last_os_error();
            unsafe {
                libc::close(pipe_fds[0]);
                libc::close(pipe_fds[1]);
                libc::close(err_fds[0]);
                libc::close(err_fds[1]);
            }
            return Err(err);
        }

        if child_pid == 0 {
            unsafe {
                libc::close(pipe_fds[1]);
                libc::close(err_fds[0]);
            }

            // Format MPERF_PROFILE_ROOT_PID=<getpid()> into a fixed stack buffer
            // with zero heap allocation.
            let mut root_pid_buf = [0u8; 48];
            let prefix = b"MPERF_PROFILE_ROOT_PID=";
            root_pid_buf[..prefix.len()].copy_from_slice(prefix);
            let mut pos = prefix.len();
            let pid_val = unsafe { libc::getpid() };
            let mut digits = [0u8; 16];
            let mut dlen = 0usize;
            let mut n = u64::from(pid_val.max(0) as u32);
            if n == 0 {
                digits[0] = b'0';
                dlen = 1;
            } else {
                while n > 0 {
                    digits[dlen] = b'0' + (n % 10) as u8;
                    n /= 10;
                    dlen += 1;
                }
            }
            while dlen > 0 {
                dlen -= 1;
                root_pid_buf[pos] = digits[dlen];
                pos += 1;
            }
            root_pid_buf[pos] = 0;
            c_env_ptrs[root_pid_slot] = root_pid_buf.as_ptr().cast::<libc::c_char>();

            // Wait for parent signal; exit immediately if parent closes the pipe
            // without releasing us (e.g. setup failed or Process was dropped).
            let mut buf = [0u8; 1];
            loop {
                let n =
                    unsafe { libc::read(pipe_fds[0], buf.as_mut_ptr().cast::<libc::c_void>(), 1) };
                if n > 0 {
                    break;
                }
                if n == 0 {
                    unsafe {
                        libc::close(pipe_fds[0]);
                        libc::_exit(127);
                    }
                }
                let err = std::io::Error::last_os_error();
                if err.raw_os_error() != Some(libc::EINTR) {
                    unsafe {
                        libc::close(pipe_fds[0]);
                        libc::_exit(127);
                    }
                }
            }
            unsafe { libc::close(pipe_fds[0]) };

            unsafe {
                libc::execve(prog.as_ptr(), c_arg_ptrs.as_ptr(), c_env_ptrs.as_ptr());
                let errno = std::io::Error::last_os_error()
                    .raw_os_error()
                    .unwrap_or(libc::ENOENT);
                let bytes = errno.to_ne_bytes();
                let _ = libc::write(
                    err_fds[1],
                    bytes.as_ptr().cast::<libc::c_void>(),
                    bytes.len(),
                );
                libc::close(err_fds[1]);
                libc::_exit(127);
            }
        }

        unsafe {
            libc::close(pipe_fds[0]);
            libc::close(err_fds[1]);
        }
        Ok(Process {
            pid: child_pid,
            write_fd: Cell::new(Some(pipe_fds[1])),
            err_read_fd: Cell::new(Some(err_fds[0])),
            exited: Cell::new(false),
            reaped: Cell::new(false),
            exit_code: Cell::new(None),
            cpu_times: Cell::new(None),
        })
    }

    /// Returns the child process identifier.
    pub fn pid(&self) -> i32 {
        self.pid
    }

    /// Releases the child to execute its configured command and verifies that
    /// `execve` succeeded.
    pub fn cont(&self) -> Result<(), std::io::Error> {
        #[cfg(target_os = "macos")]
        {
            if unsafe { libc::kill(self.pid, libc::SIGCONT) } == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        }

        #[cfg(not(target_os = "macos"))]
        {
            if let Some(fd) = self.write_fd.take() {
                unsafe {
                    let _ = libc::write(fd, [1u8].as_ptr().cast::<libc::c_void>(), 1);
                    libc::close(fd);
                }
            }
            if let Some(err_fd) = self.err_read_fd.take() {
                let mut buf = [0u8; std::mem::size_of::<libc::c_int>()];
                let mut filled = 0usize;
                loop {
                    let n = unsafe {
                        libc::read(
                            err_fd,
                            buf[filled..].as_mut_ptr().cast::<libc::c_void>(),
                            buf.len() - filled,
                        )
                    };
                    if n > 0 {
                        filled += n as usize;
                        if filled == buf.len() {
                            break;
                        }
                    } else if n == 0 {
                        break;
                    } else {
                        let err = std::io::Error::last_os_error();
                        if err.raw_os_error() == Some(libc::EINTR) {
                            continue;
                        }
                        unsafe { libc::close(err_fd) };
                        return Err(err);
                    }
                }
                unsafe { libc::close(err_fd) };
                if filled == buf.len() {
                    let errno = libc::c_int::from_ne_bytes(buf);
                    let _ = self.wait();
                    self.reap();
                    return Err(std::io::Error::from_raw_os_error(errno));
                }
            }
            Ok(())
        }
    }

    /// Block until the child exits, but leave it unreaped (a zombie) so that its
    /// final resource accounting stays queryable. Reaping happens on drop.
    pub fn wait(&self) -> Result<(), std::io::Error> {
        if self.exited.get() {
            return Ok(());
        }
        unsafe {
            let mut info: libc::siginfo_t = std::mem::zeroed();
            loop {
                if libc::waitid(
                    libc::P_PID,
                    self.pid as libc::id_t,
                    &mut info,
                    libc::WEXITED | libc::WNOWAIT,
                ) == 0
                {
                    break;
                }
                let err = std::io::Error::last_os_error();
                if err.raw_os_error() != Some(libc::EINTR) {
                    return Err(err);
                }
            }
            let status = info.si_status();
            self.exit_code
                .set(Some(if info.si_code == libc::CLD_EXITED {
                    status
                } else {
                    128_i32.saturating_add(status)
                }));
        }
        self.exited.set(true);
        Ok(())
    }

    /// Whether the child has already exited, without blocking. Like
    /// [`Process::wait`], it leaves the zombie in place so the child's final
    /// resource accounting stays queryable.
    pub fn try_wait(&self) -> Result<bool, std::io::Error> {
        if self.exited.get() {
            return Ok(true);
        }
        unsafe {
            // waitid leaves the struct untouched when nothing has exited, so
            // a zeroed si_pid is what "still running" looks like.
            let mut info: libc::siginfo_t = std::mem::zeroed();
            if libc::waitid(
                libc::P_PID,
                self.pid as libc::id_t,
                &mut info,
                libc::WEXITED | libc::WNOWAIT | libc::WNOHANG,
            ) == -1
            {
                return Err(std::io::Error::last_os_error());
            }
            if info.si_pid() == 0 {
                return Ok(false);
            }
            let status = info.si_status();
            self.exit_code
                .set(Some(if info.si_code == libc::CLD_EXITED {
                    status
                } else {
                    128_i32.saturating_add(status)
                }));
        }
        self.exited.set(true);
        Ok(true)
    }

    /// Returns the conventional process exit code after [`Process::wait`].
    /// Signal termination is represented as `128 + signal`.
    pub fn exit_code(&self) -> Option<i32> {
        self.exit_code.get()
    }

    /// Reap an exited child and return its `(user_time, sys_time)` from `wait4`.
    /// Call only after drivers have stopped reading the child's accounting.
    pub fn finish_and_cpu_times(&self) -> Option<(Duration, Duration)> {
        if let Some(times) = self.cpu_times.get() {
            return Some(times);
        }
        if !self.exited.get() {
            return None;
        }
        self.reap();
        self.cpu_times.get()
    }

    /// Reap the child if it has exited, releasing the zombie. Idempotent.
    fn reap(&self) {
        #[cfg(not(target_os = "macos"))]
        {
            if let Some(fd) = self.write_fd.take() {
                unsafe {
                    libc::close(fd);
                }
            }
            if let Some(fd) = self.err_read_fd.take() {
                unsafe {
                    libc::close(fd);
                }
            }
        }
        if self.reaped.get() {
            return;
        }
        // Process owns the spawned child. If setup fails before `cont()` (for
        // example a denied kperf session), leaving a suspended/pre-exec child
        // behind is worse than terminating it during cleanup.
        if !self.exited.get() {
            unsafe {
                libc::kill(self.pid, libc::SIGKILL);
            }
        }
        let mut status: libc::c_int = 0;
        let mut rusage: libc::rusage = unsafe { std::mem::zeroed() };
        let rc = unsafe { libc::wait4(self.pid, &mut status, 0, &mut rusage) };
        if rc == self.pid {
            let utime = timeval_to_duration(rusage.ru_utime);
            let stime = timeval_to_duration(rusage.ru_stime);
            self.cpu_times.set(Some((utime, stime)));
            self.reaped.set(true);
        } else if rc == -1 {
            self.reaped.set(true);
        }
    }
}

fn timeval_to_duration(tv: libc::timeval) -> Duration {
    let secs = tv.tv_sec.max(0) as u64;
    let micros = tv.tv_usec.max(0) as u32;
    Duration::new(secs, micros.saturating_mul(1_000))
}

impl Drop for Process {
    fn drop(&mut self) {
        self.reap();
    }
}
