//! Clipboard access is an explicit editor operation, never a model tool.

use base64::{Engine, engine::general_purpose::STANDARD};
use koji_code::Content;
use serde_json::json;
use std::{
    env,
    io::Read,
    process::{ChildStdout, Command, Stdio},
    thread,
    time::{Duration, Instant},
};

const LIMIT: usize = 10 * 1024 * 1024;
const WINDOWS: &str = r#"
Add-Type -AssemblyName System.Windows.Forms
$image = [Windows.Forms.Clipboard]::GetImage()
if (!$image) { exit 1 }
$buffer = New-Object IO.MemoryStream
$image.Save($buffer, [Drawing.Imaging.ImageFormat]::Png)
$buffer.WriteTo([Console]::OpenStandardOutput())"#;

// The helper may stall, fill its stdout pipe, or leave a writer open in a
// descendant. Only read bytes already buffered. There is no detached reader
// to outlive cancellation, and no image file on disk.
#[cfg(unix)]
fn available(pipe: &ChildStdout) -> Option<usize> {
    use std::os::fd::AsRawFd;
    let mut n: libc::c_int = 0;
    // SAFETY: the fd is borrowed and the ioctl fills one int.
    (unsafe { libc::ioctl(pipe.as_raw_fd(), libc::FIONREAD, &mut n) } == 0).then_some(n as usize)
}
#[cfg(windows)]
fn available(pipe: &ChildStdout) -> Option<usize> {
    use std::{os::windows::io::AsRawHandle, ptr::null_mut};
    use windows_sys::Win32::{Foundation::ERROR_BROKEN_PIPE, System::Pipes::PeekNamedPipe};
    let mut n = 0;
    // SAFETY: the pipe is borrowed, no bytes are copied, and n is writable.
    if unsafe {
        PeekNamedPipe(
            pipe.as_raw_handle(),
            null_mut(),
            0,
            null_mut(),
            &mut n,
            null_mut(),
        )
    } != 0
    {
        Some(n as usize)
    } else {
        (std::io::Error::last_os_error().raw_os_error() == Some(ERROR_BROKEN_PIPE as i32))
            .then_some(0)
    }
}
fn run(mut command: Command) -> Option<Vec<u8>> {
    super::terminal::check_interrupt().ok()?;
    let mut child = command
        .env_remove("OPENAI_API_KEY")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .stdout(Stdio::piped())
        .spawn()
        .ok()?;
    let mut pipe = child.stdout.take().unwrap();
    let start = Instant::now();
    let mut data = Vec::new();
    let mut buf = [0u8; 32768];
    while start.elapsed() < Duration::from_secs(5) && super::terminal::check_interrupt().is_ok() {
        let Ok(status) = child.try_wait() else { break };
        let Some(n) = available(&pipe) else { break };
        if n == 0 {
            if let Some(status) = status {
                return status.success().then_some(data);
            }
            thread::sleep(Duration::from_millis(2));
            continue;
        }
        let len = n.min(buf.len()).min(LIMIT + 1 - data.len());
        let Ok(count) = pipe.read(&mut buf[..len]) else {
            break;
        };
        if count == 0 {
            break;
        }
        data.extend_from_slice(&buf[..count]);
        if data.len() > LIMIT {
            break;
        }
    }
    drop(pipe);
    let _ = child.kill();
    let _ = child.wait();
    (data.len() > LIMIT).then_some(data)
}

pub struct Clipboard(pub fn() -> Result<Vec<u8>, &'static str>);
impl Default for Clipboard {
    fn default() -> Self {
        Self(clipboard)
    }
}
fn clipboard() -> Result<Vec<u8>, &'static str> {
    let mut commands = vec![];
    let present = |key| env::var_os(key).is_some_and(|v| !v.is_empty());
    if cfg!(windows) || present("WSL_DISTRO_NAME") || present("WSL_INTEROP") {
        let mut cmd = if cfg!(windows) {
            Command::new(
                std::path::PathBuf::from(
                    env::var_os("SystemRoot").unwrap_or_else(|| r"C:\Windows".into()),
                )
                .join(r"System32\WindowsPowerShell\v1.0\powershell.exe"),
            )
        } else {
            Command::new("powershell.exe")
        };
        cmd.args(["-NoProfile", "-NonInteractive", "-STA", "-Command", WINDOWS]);
        commands.push(cmd);
    }
    if cfg!(unix) && present("WAYLAND_DISPLAY") {
        let mut cmd = Command::new("wl-paste");
        cmd.args(["--no-newline", "--type", "image/png"]);
        commands.push(cmd);
    }
    if cfg!(unix) && present("DISPLAY") {
        let mut cmd = Command::new("xclip");
        cmd.args(["-selection", "clipboard", "-t", "image/png", "-o"]);
        commands.push(cmd);
    }
    commands
        .into_iter()
        .filter_map(run)
        .find(|data| data.starts_with(b"\x89PNG\r\n\x1a\n"))
        .ok_or("No PNG found. Copy a screenshot and check PowerShell, wl-paste or xclip.")
}

#[derive(Default)]
pub struct Attachments {
    number: usize,
    pending: Vec<(String, String)>,
}
impl Attachments {
    pub fn add(&mut self, data: Vec<u8>) -> Result<String, &'static str> {
        if data.len() > LIMIT {
            return Err("Screenshot exceeds 10 MiB. Crop it and try again.");
        }
        self.number += 1;
        let marker = format!("[Image #{}]", self.number);
        self.pending.push((
            marker.clone(),
            format!("data:image/png;base64,{}", STANDARD.encode(data)),
        ));
        Ok(format!("{marker} "))
    }
    pub fn clear(&mut self) {
        self.pending.clear();
    }
    pub fn submit(&mut self, text: String) -> Content {
        let images: Vec<_> = self
            .pending
            .drain(..)
            .filter(|(marker, _)| text.contains(marker))
            .map(|(_, url)| json!({"type":"input_image","image_url":url}))
            .collect();
        if images.is_empty() {
            return text.into();
        }
        let mut parts = vec![json!({"type":"input_text","text":text})];
        parts.extend(images);
        Content::Array(parts)
    }
}

pub fn prompt(content: &Content) -> String {
    if let Some(s) = content.as_str() {
        return s.to_owned();
    }
    content
        .as_array()
        .into_iter()
        .flatten()
        .filter(|v| v["type"] == "input_text")
        .filter_map(|v| v["text"].as_str())
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(all(test, windows))]
#[test]
fn synthetic_helper_drains_binary_output_and_reaps_failure() {
    let helper = |script: &str| {
        let path = std::path::PathBuf::from(env::var_os("SystemRoot").unwrap())
            .join(r"System32\WindowsPowerShell\v1.0\powershell.exe");
        let mut cmd = Command::new(path);
        cmd.args(["-NoProfile", "-NonInteractive", "-Command", script]);
        run(cmd)
    };
    let data=helper("$b = New-Object byte[] 131072; $b[0]=137; $b[131071]=255; [Console]::OpenStandardOutput().Write($b,0,$b.Length)").unwrap();
    assert_eq!(data.len(), 131072);
    assert_eq!(data[0], 137);
    assert_eq!(data[131071], 255);
    assert!(helper("Write-Output 'not a PNG'; exit 1").is_none());
}
