//! Fresh supervised shell per approved command. This is not a filesystem sandbox.
use crate::{Cancellation, Error, Report, Result, Runner, ToolResult, storage};
use std::{
    env,
    fs::File,
    io::{self, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    process::{Child, Command},
    thread,
    time::{Duration, Instant},
};
use tempfile::{Builder, NamedTempFile};

#[cfg_attr(windows, path = "shell/windows.rs")]
#[cfg_attr(unix, path = "shell/unix.rs")]
mod platform;
use platform::Group;
pub use platform::bash_path;

pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(120);
pub const DEFAULT_MAX_BYTES: usize = 8192;

#[derive(Clone)]
pub struct Shell {
    cwd: PathBuf,
    scratch: PathBuf,
    timeout: Duration,
    max_bytes: usize,
    cancel: Cancellation,
    root: Option<std::sync::Arc<tempfile::TempDir>>,
}

fn private_dirs() -> Builder<'static, 'static> {
    #[cfg(windows)]
    {
        Builder::new()
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut dir = Builder::new();
        dir.permissions(std::fs::Permissions::from_mode(0o700));
        dir
    }
}
impl Shell {
    /// A private root, shared by clones and removed after the last runner drops.
    pub fn temporary(cwd: &Path) -> Result<Self> {
        let root = private_dirs().prefix("koji-").tempdir()?;
        let mut shell = Self::new(cwd, root.path())?;
        shell.root = Some(std::sync::Arc::new(root));
        Ok(shell)
    }
    /// Caller owns the lifetime and cleanup of an explicitly supplied scratch tree.
    pub fn new(cwd: &Path, scratch: &Path) -> Result<Self> {
        storage::create_private_dir(scratch)?;
        Ok(Self {
            cwd: storage::resolve(cwd)?,
            scratch: storage::resolve(scratch)?,
            timeout: DEFAULT_TIMEOUT,
            max_bytes: DEFAULT_MAX_BYTES,
            cancel: Cancellation::new(),
            root: None,
        })
    }
    pub fn with_limits(mut self, timeout: Duration, max_bytes: usize) -> Result<Self> {
        if timeout.is_zero() || max_bytes == 0 {
            return Err(Error::Protocol(
                "timeout and max_bytes must be positive".into(),
            ));
        }
        self.timeout = timeout;
        self.max_bytes = max_bytes;
        Ok(self)
    }
    /// Only a hard interrupt, never steering, should cancel a running command.
    pub fn with_cancellation(mut self, cancel: Cancellation) -> Self {
        self.cancel = cancel;
        self
    }
    pub fn cwd(&self) -> &Path {
        &self.cwd
    }
    pub fn scratch(&self) -> &Path {
        &self.scratch
    }
    pub fn isolated(&self) -> Result<Self> {
        let scratch = private_dirs()
            .prefix("worker-")
            .tempdir_in(&self.scratch)?
            .keep();
        Ok(Self {
            scratch,
            ..self.clone()
        })
    }
    fn launch(&self, command: &str, file: &File) -> Result<Process> {
        let bash = bash_path().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                "Native shell unavailable. Check Windows PowerShell or /bin/bash.",
            )
        })?;
        let mut cmd = Command::new(&bash);
        cmd.current_dir(&self.cwd).env_clear();
        #[cfg(unix)]
        cmd.args(["--noprofile", "--norc", "-c"]);
        inherit(
            &mut cmd,
            &["PATH", "HOME", "LANG", "LC_ALL", "USER", "GODEBUG"],
        );
        cmd.env("KOJI_TMP", forward(&self.scratch))
            .stdout(file.try_clone()?)
            .stderr(file.try_clone()?);
        platform::configure(&mut cmd, &bash, &self.cwd, command)?;
        let group = Group::new()?;
        let child = cmd.spawn()?;
        Ok(Process { group, child })
    }
}

impl Runner for Shell {
    fn child(&self) -> Result<Box<dyn Runner>> {
        Ok(Box::new(self.isolated()?))
    }
    fn run(&self, command: &str) -> Result<ToolResult> {
        if self.cancel.is_cancelled() {
            return Err(Error::Interrupted);
        }
        if command.trim_start().starts_with("koji:") {
            return Err(Error::Protocol(
                "Legacy koji: commands are disabled.".into(),
            ));
        }
        let log = Builder::new()
            .prefix("output-")
            .suffix(".log")
            .tempfile_in(&self.scratch)?;
        let (exit_code, timed_out) = {
            let mut process = self.launch(command, log.as_file())?;
            if self.cancel.is_cancelled() {
                return Err(Error::Interrupted);
            }
            #[cfg(windows)]
            process.group.release(&mut process.child, command)?;
            #[cfg(unix)]
            process.group.release(&mut process.child)?;
            process.wait(self.timeout, &self.cancel)?
        };
        let Report {
            output,
            full_output_path,
        } = finish(log, self.max_bytes)?;
        Ok(ToolResult {
            exit_code,
            output,
            timed_out,
            full_output_path,
        })
    }
    fn report(&self, text: &str) -> Result<Report> {
        if text.len() <= self.max_bytes {
            return Ok(Report {
                output: text.into(),
                full_output_path: None,
            });
        }
        let mut file = Builder::new()
            .prefix("report-")
            .tempfile_in(&self.scratch)?;
        file.write_all(text.as_bytes())?;
        finish(file, self.max_bytes)
    }
}

fn forward(path: &Path) -> String {
    let s = path.to_string_lossy();
    if cfg!(windows) {
        s.replace('\\', "/")
    } else {
        s.into_owned()
    }
}
fn inherit(cmd: &mut Command, names: &[&str]) {
    for name in names {
        if let Some(value) = env::var_os(name) {
            cmd.env(name, value);
        }
    }
}

struct Process {
    group: Group,
    child: Child,
}
impl Process {
    fn wait(&mut self, timeout: Duration, cancel: &Cancellation) -> Result<(i64, bool)> {
        let start = Instant::now();
        loop {
            if cancel.is_cancelled() {
                return Err(Error::Interrupted);
            }
            if let Some(code) = self.group.poll(&mut self.child)? {
                return Ok((code, false));
            }
            let remaining = timeout.saturating_sub(start.elapsed());
            if remaining.is_zero() {
                return Ok((124, true));
            }
            thread::sleep(remaining.min(Duration::from_millis(10)));
        }
    }
}
impl Drop for Process {
    fn drop(&mut self) {
        self.group.terminate(&self.child);
        // Also handles failed job assignment: close gate and reap the waiting Bash.
        self.child.stdin.take();
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
fn finish(mut log: NamedTempFile, limit: usize) -> Result<Report> {
    let file = log.as_file_mut();
    let size = file.seek(SeekFrom::End(0))?;
    file.rewind()?;
    let mut output = String::new();
    let keep = if size <= limit as u64 {
        read_part(file, size as usize, &mut output)?
    } else {
        let marker = if limit >= 8 { "\n...\n" } else { "" };
        let room = limit - marker.len();
        read_part(file, room.div_ceil(2), &mut output)?;
        output.push_str(marker);
        file.seek(SeekFrom::Start(size - (room / 2) as u64))?;
        read_part(file, room / 2, &mut output)?;
        true
    };
    let full_output_path = if keep {
        let (_, path) = log.keep().map_err(|e| e.error)?;
        Some(forward(&path))
    } else {
        let mut path = log.into_temp_path();
        for attempt in 0..=20 {
            match std::fs::remove_file(&path) {
                Ok(()) => break,
                Err(e) if e.kind() == io::ErrorKind::NotFound => break,
                Err(e)
                    if cfg!(windows)
                        && e.kind() == io::ErrorKind::PermissionDenied
                        && attempt < 20 =>
                {
                    thread::sleep(Duration::from_millis(25))
                }
                Err(e) => return Err(e.into()),
            }
        }
        path.disable_cleanup(true);
        None
    };
    Ok(Report {
        output,
        full_output_path,
    })
}

/// Match decode(errors="ignore"): no replacement character, even at cut points.
fn read_part(file: &mut File, n: usize, out: &mut String) -> io::Result<bool> {
    let mut buf = vec![0; n];
    file.read_exact(&mut buf)?;
    let mut binary = false;
    for chunk in buf.utf8_chunks() {
        out.push_str(chunk.valid());
        binary |= !chunk.invalid().is_empty();
    }
    Ok(binary)
}

#[cfg(test)]
mod tests;
