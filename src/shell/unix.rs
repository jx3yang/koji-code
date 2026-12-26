use std::{
    io,
    os::unix::{fs::PermissionsExt, process::CommandExt},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
};

pub fn bash_path() -> Option<PathBuf> {
    let path = PathBuf::from("/bin/bash");
    let meta = path.metadata().ok()?;
    (meta.is_file() && meta.permissions().mode() & 0o111 != 0).then_some(path)
}
pub(super) fn configure(cmd: &mut Command, _: &Path, _: &Path, command: &str) -> io::Result<()> {
    cmd.stdin(Stdio::null()).arg(command);
    // SAFETY: setsid is async-signal-safe; do not allocate in the forked process.
    unsafe {
        cmd.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    Ok(())
}

pub(super) struct Group {
    reaped: bool,
}
impl Group {
    pub fn new() -> io::Result<Self> {
        Ok(Self { reaped: false })
    }
    pub fn release(&self, _: &mut Child) -> io::Result<()> {
        Ok(())
    }
    pub fn poll(&mut self, child: &mut Child) -> io::Result<Option<i64>> {
        use std::os::unix::process::ExitStatusExt;
        // On Linux keep the leader unreaped during cleanup. A try_wait followed
        // by killpg would risk targeting an unrelated, recycled process ID.
        #[cfg(target_os = "linux")]
        {
            // SAFETY: waitid writes a siginfo_t for this child. Pre-zero si_pid
            // for kernels that leave the buffer untouched when none is ready.
            unsafe {
                let mut info: libc::siginfo_t = std::mem::zeroed();
                if libc::waitid(
                    libc::P_PID,
                    child.id(),
                    &mut info,
                    libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
                ) == -1
                {
                    let err = io::Error::last_os_error();
                    if err.kind() == io::ErrorKind::Interrupted {
                        return Ok(None);
                    }
                    if err.raw_os_error() == Some(libc::ECHILD) {
                        self.reaped = true;
                    }
                    return Err(err);
                }
                if info.si_pid() == 0 {
                    return Ok(None);
                }
            }
            self.terminate(child);
        }
        let Some(status) = child.try_wait()? else {
            return Ok(None);
        };
        self.reaped = true;
        Ok(Some(i64::from(
            status
                .code()
                .unwrap_or_else(|| -status.signal().unwrap_or(1)),
        )))
    }
    pub fn terminate(&self, child: &Child) {
        if self.reaped {
            return;
        }
        // SAFETY: setsid made the child's pid its pgid before exec.
        unsafe {
            libc::killpg(child.id() as libc::pid_t, libc::SIGKILL);
        }
    }
}
