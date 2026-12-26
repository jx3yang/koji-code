//! Platform input, signal handling and the plain (non-interactive) fallback. Approval never reads through the buffered line editor.
use koji_code::{Cancellation, Error, Result};
use std::{
    io::{self, IsTerminal, Write},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, SystemTime},
};

#[cfg(unix)]
mod unix;
#[cfg(unix)]
use unix as platform;
#[cfg(windows)]
mod windows;
#[cfg(windows)]
use windows as platform;

pub fn display(text: &str) -> String {
    use std::fmt::Write;
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '\n' => out.push(c),
            '\r' => out.push_str(r"\r"),
            '\t' => out.push_str(r"\t"),
            c if c.is_control() => write!(out, r"\x{:02x}", c as u32).unwrap(),
            '\u{ad}'
            | '\u{61c}'
            | '\u{200b}'..='\u{200f}'
            | '\u{2028}'..='\u{202e}'
            | '\u{2060}'..='\u{206f}'
            | '\u{feff}' => write!(out, r"\u{:04x}", c as u32).unwrap(),
            _ => out.push(c),
        }
    }
    out
}

pub fn timestamp(time: SystemTime) -> String {
    time.duration_since(SystemTime::UNIX_EPOCH)
        .ok()
        .and_then(|d| platform::local_time(d.as_secs()))
        .unwrap_or_else(|| "unknown time".into())
}

static STOP: AtomicBool = AtomicBool::new(false);
pub(super) fn check_interrupt() -> Result<()> {
    if STOP.load(Ordering::Relaxed) {
        Err(Error::Interrupted)
    } else {
        Ok(())
    }
}

#[cfg(unix)]
pub(crate) use platform::{Keyboard, size};
#[cfg(windows)]
mod windows_editor;
#[cfg(windows)]
pub(crate) use windows_editor::{Keyboard, Output, size};

pub struct Interrupts {
    pub token: Cancellation,
    watcher: Option<thread::JoinHandle<()>>,
    _handlers: platform::Handlers,
}
impl Drop for Interrupts {
    fn drop(&mut self) {
        self.token.cancel();
        if let Some(handle) = self.watcher.take() {
            let _ = handle.join();
        }
    }
}
/// CancellationToken may lock or wake tasks; never call it in a signal handler.
pub fn interrupts() -> Result<Interrupts> {
    STOP.store(false, Ordering::Relaxed);
    let handlers = platform::install()?;
    let token = Cancellation::new();
    let cancel = token.clone();
    let watcher = thread::Builder::new()
        .name("interrupt".into())
        .spawn(move || {
            while !cancel.is_cancelled() {
                if STOP.load(Ordering::Relaxed) {
                    cancel.cancel();
                    break;
                }
                thread::sleep(Duration::from_millis(10));
            }
        })?;
    Ok(Interrupts {
        token,
        watcher: Some(watcher),
        _handlers: handlers,
    })
}

// A blocking read (including from a pipe) needn't return on Ctrl-C. Request
// exactly one line at a time; no reader competes for stdin during approval.
type InputChannels = (mpsc::Sender<()>, mpsc::Receiver<io::Result<Option<String>>>);
#[derive(Default)]
pub struct Input {
    channels: Option<InputChannels>,
}
impl Input {
    pub fn line(&mut self) -> Result<Option<String>> {
        check_interrupt()?;
        if self.channels.is_none() {
            let (ask, requests) = mpsc::channel();
            let (send, replies) = mpsc::channel();
            thread::Builder::new()
                .name("prompt".into())
                .spawn(move || {
                    while requests.recv().is_ok() {
                        let mut line = String::new();
                        let result = io::stdin()
                            .read_line(&mut line)
                            .map(|n| (n != 0).then(|| line.trim_end_matches(['\r', '\n']).into()));
                        if send.send(result).is_err() {
                            break;
                        }
                    }
                })?;
            self.channels = Some((ask, replies));
        }
        let (ask, replies) = self.channels.as_ref().unwrap();
        ask.send(()).map_err(|_| Error::Interrupted)?;
        loop {
            let result = replies.recv_timeout(Duration::from_millis(40));
            check_interrupt()?;
            match result {
                Ok(line) => return Ok(line?),
                Err(mpsc::RecvTimeoutError::Disconnected) => return Err(Error::Interrupted),
                Err(mpsc::RecvTimeoutError::Timeout) => (),
            }
        }
    }
}

pub fn confirm(question: &str) -> Result<bool> {
    if !io::stdin().is_terminal() || !io::stderr().is_terminal() {
        return Err(Error::Protocol(
            "Approval requires an interactive terminal. No tool executed.".into(),
        ));
    }
    write!(io::stderr(), "{question}")?;
    io::stderr().flush()?;
    let allowed = platform::fresh_reply()?;
    check_interrupt()?;
    writeln!(io::stderr(), "{}", if allowed { "yes" } else { "no" })?;
    Ok(allowed)
}
