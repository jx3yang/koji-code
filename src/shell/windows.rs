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
    let exe = PathBuf::from(env::var_os("SystemRoot").unwrap_or_else(|| r"C:\Windows".into()))
        .join(r"System32\WindowsPowerShell\v1.0\powershell.exe");
    (exe.is_absolute() && exe.is_file()).then_some(exe)
}

pub(super) fn configure(cmd: &mut Command, _: &Path, _: &Path, _: &str) -> io::Result<()> {
    use std::os::windows::process::CommandExt;
    super::inherit(
        cmd,
        &[
            "TEMP",
            "TMP",
            "USERPROFILE",
            "LOCALAPPDATA",
            "APPDATA",
            "PATHEXT",
            "COMSPEC",
            "SystemRoot",
            "SystemDrive",
            "ProgramFiles",
            "ProgramData",
            "WINDIR",
        ],
    );
    // No user script on argv. A missing or partial gate cannot execute.
    cmd.creation_flags(0x08000000).stdin(Stdio::piped()).args([
        "-NoLogo",
        "-NoProfile",
        "-NonInteractive",
        "-Command",
        r#"
$ErrorActionPreference='Stop'
[Console]::OutputEncoding=$OutputEncoding=[Text.UTF8Encoding]::new($false)
$payload=[Console]::In.ReadToEnd()
if (!$payload.EndsWith('!')) { exit 125 }
$source=[Text.Encoding]::UTF8.GetString([Convert]::FromBase64String($payload.TrimEnd('!')))
. ([ScriptBlock]::Create($source + [Environment]::NewLine + 'if (!$?) { if ($LASTEXITCODE) { exit $LASTEXITCODE }; exit 1 }'))
"#,
    ]);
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
    pub fn release(&self, child: &mut Child, command: &str) -> io::Result<()> {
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
            .ok_or_else(|| io::Error::other("Missing PowerShell start gate."))?
            .write_all(
                format!(
                    "{}!",
                    base64::Engine::encode(&base64::engine::general_purpose::STANDARD, command)
                )
                .as_bytes(),
            )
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
    let mut process = shell.launch("New-Item unsafe", &log).unwrap();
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
    assert!(
        process
            .group
            .release(&mut process.child, "New-Item unsafe")
            .is_err()
    );
    assert!(process.child.stdin.is_some());
    drop(process);
    assert!(!dir.path().join("unsafe").exists());
}

#[test]
fn native_unicode_and_exit_status() {
    use crate::Runner;
    let dir = tempfile::tempdir().unwrap();
    let shell = super::Shell::temporary(dir.path()).unwrap();
    let source = format!(
        "# {}\n[Console]::Write('\"?\"'); cmd.exe /d /c exit 17",
        "z".repeat(40000)
    );
    let result = shell.run(&source).unwrap();
    assert_eq!(result.output, "\"?\"");
    assert_eq!(result.exit_code, 17);
    assert_ne!(
        shell
            .run("Get-Item -LiteralPath missing.txt")
            .unwrap()
            .exit_code,
        0
    );
}
