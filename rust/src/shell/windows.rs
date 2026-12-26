use std::{
    env,
    io::{self, Write},
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    ptr::null,
};
use windows_sys::Win32::System::JobObjects::*;

pub fn bash_path() -> Option<PathBuf> {
    let mut roots = vec![
        PathBuf::from(env::var_os("ProgramFiles").unwrap_or_else(|| r"C:\Program Files".into()))
            .join("Git"),
    ];
    if let Some(local) = env::var_os("LOCALAPPDATA") {
        roots.push(PathBuf::from(local).join("Programs/Git"));
    }
    for dir in env::split_paths(&env::var_os("PATH").unwrap_or_default()) {
        if dir.is_absolute()
            && dir.join("git.exe").is_file()
            && let Some(parent) = dir.parent()
        {
            roots.push(parent.to_owned());
        }
    }
    roots
        .into_iter()
        .filter(|r| r.is_absolute())
        .map(|r| r.join("usr/bin/bash.exe"))
        .find(|p| p.is_file())
}

pub(super) fn configure(
    cmd: &mut Command,
    bash: &Path,
    cwd: &Path,
    command: &str,
) -> io::Result<()> {
    super::inherit(
        cmd,
        &[
            "TEMP",
            "TMP",
            "USERPROFILE",
            "LOCALAPPDATA",
            "PATHEXT",
            "COMSPEC",
        ],
    );
    let root = bash
        .ancestors()
        .nth(3)
        .ok_or_else(|| io::Error::other("Invalid Git for Windows installation."))?;
    let paths = env::var_os("PATH").unwrap_or_default();
    let mut path = root.join("usr/bin").into_os_string();
    path.push(";");
    path.push(root.join("bin"));
    if !paths.is_empty() {
        path.push(";");
        path.push(paths);
    }
    cmd.env("PATH", path)
        .env(
            "SystemRoot",
            env::var_os("SystemRoot").unwrap_or_else(|| r"C:\Windows".into()),
        )
        .env(
            "HOME",
            env::var_os("HOME")
                .or_else(|| env::var_os("USERPROFILE"))
                .unwrap_or_else(|| cwd.into()),
        )
        .stdin(Stdio::piped())
        .arg(format!("read -r || exit 1\nexec </dev/null\n{command}"));
    Ok(())
}

pub(super) struct Group(OwnedHandle);
impl Group {
    pub fn new() -> io::Result<Self> {
        // SAFETY: null SECURITY_ATTRIBUTES gives a non-inheritable, unnamed job.
        // OwnedHandle closes the new handle on every path, including set failure.
        unsafe {
            let raw = CreateJobObjectW(null(), null());
            if raw.is_null() {
                return Err(io::Error::last_os_error());
            }
            let job = Self(OwnedHandle::from_raw_handle(raw));
            let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
            limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            if SetInformationJobObject(
                raw,
                JobObjectExtendedLimitInformation,
                std::ptr::from_ref(&limits).cast(),
                size_of_val(&limits) as u32,
            ) == 0
            {
                return Err(io::Error::last_os_error());
            }
            Ok(job)
        }
    }
    pub fn poll(&mut self, child: &mut Child) -> io::Result<Option<i64>> {
        Ok(child
            .try_wait()?
            .map(|status| i64::from(status.code().unwrap_or(1) as u32)))
    }
    pub fn release(&self, child: &mut Child) -> io::Result<()> {
        // SAFETY: both handles stay live across synchronous assignment. The only
        // writer to the start gate is here, strictly after successful assignment.
        unsafe {
            if AssignProcessToJobObject(self.0.as_raw_handle(), child.as_raw_handle()) == 0 {
                return Err(io::Error::last_os_error());
            }
        }
        child
            .stdin
            .take()
            .ok_or_else(|| io::Error::other("Missing Bash start gate."))?
            .write_all(b"start\n")
    }
    pub fn terminate(&self, _: &Child) {
        // SAFETY: the job handle remains owned until the guard is dropped.
        unsafe {
            TerminateJobObject(self.0.as_raw_handle(), 1);
        }
    }
}

#[test]
fn assignment_failure_never_releases_gate() {
    let dir = tempfile::tempdir().unwrap();
    let shell = super::Shell::new(dir.path(), &dir.path().join("scratch")).unwrap();
    let log = tempfile::tempfile_in(dir.path()).unwrap();
    let mut process = shell.launch("touch unsafe", &log).unwrap();
    std::thread::sleep(std::time::Duration::from_millis(200));
    assert!(process.child.try_wait().unwrap().is_none());
    assert!(!dir.path().join("unsafe").exists());
    let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
    limits.BasicLimitInformation.LimitFlags =
        JOB_OBJECT_LIMIT_ACTIVE_PROCESS | JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
    limits.BasicLimitInformation.ActiveProcessLimit = 0;
    // SAFETY: same valid job handle and limit struct as in Group::new.
    assert_ne!(
        unsafe {
            SetInformationJobObject(
                process.group.0.as_raw_handle(),
                JobObjectExtendedLimitInformation,
                std::ptr::from_ref(&limits).cast(),
                size_of_val(&limits) as u32,
            )
        },
        0
    );
    assert!(process.group.release(&mut process.child).is_err());
    assert!(process.child.stdin.is_some());
    drop(process);
    assert!(!dir.path().join("unsafe").exists());
}
