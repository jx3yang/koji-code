use super::*;
use std::mem::MaybeUninit;

extern "C" fn interrupt(_: libc::c_int) {
    STOP.store(true, Ordering::Relaxed);
}

pub(super) struct Handlers(Vec<(libc::c_int, libc::sigaction)>);
impl Drop for Handlers {
    fn drop(&mut self) {
        for (sig, old) in &self.0 {
            // SAFETY: each entry was initialized by a successful sigaction.
            unsafe {
                libc::sigaction(*sig, old, std::ptr::null_mut());
            }
        }
    }
}
pub(super) fn install() -> io::Result<Handlers> {
    let mut handlers = Handlers(vec![]);
    // SAFETY: the handler only sets a process-lifetime lock-free atomic.
    // Treat terminal suspend as an interrupt rather than suspending in cbreak.
    unsafe {
        let mut action: libc::sigaction = std::mem::zeroed();
        action.sa_sigaction = interrupt as *const () as libc::sighandler_t;
        libc::sigemptyset(&mut action.sa_mask);
        for sig in [
            libc::SIGINT,
            libc::SIGTERM,
            libc::SIGHUP,
            libc::SIGQUIT,
            libc::SIGTSTP,
        ] {
            let mut old = MaybeUninit::uninit();
            if libc::sigaction(sig, &action, old.as_mut_ptr()) != 0 {
                return Err(io::Error::last_os_error());
            }
            handlers.0.push((sig, old.assume_init()));
        }
    }
    Ok(handlers)
}

pub(crate) fn size(stdout: bool) -> (usize, usize) {
    let mut s = MaybeUninit::<libc::winsize>::uninit();
    // SAFETY: the ioctl fills the winsize on success.
    unsafe {
        if libc::ioctl(if stdout { 1 } else { 2 }, libc::TIOCGWINSZ, s.as_mut_ptr()) == 0 {
            let s = s.assume_init();
            if s.ws_col > 0 && s.ws_row > 0 {
                return (s.ws_col.into(), s.ws_row.into());
            }
        }
    }
    (80, 24)
}

pub(super) fn local_time(seconds: u64) -> Option<String> {
    let mut out = MaybeUninit::uninit();
    let input = libc::time_t::try_from(seconds).ok()?;
    // SAFETY: localtime_r initializes the caller-owned struct on success.
    let t = unsafe {
        if libc::localtime_r(&input, out.as_mut_ptr()).is_null() {
            return None;
        }
        out.assume_init()
    };
    Some(format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
        t.tm_year + 1900,
        t.tm_mon + 1,
        t.tm_mday,
        t.tm_hour,
        t.tm_min,
        t.tm_sec
    ))
}

pub(crate) struct Keyboard(libc::termios, libc::c_int);
impl Drop for Keyboard {
    fn drop(&mut self) {
        // SAFETY: restore the borrowed terminal's original settings on all paths.
        unsafe {
            while libc::tcsetattr(0, self.1, &self.0) != 0
                && io::Error::last_os_error().kind() == io::ErrorKind::Interrupted
            {}
        }
        let _ = write!(io::stderr(), "\x1b[?2004l");
    }
}

impl Keyboard {
    pub fn new() -> Result<Self> {
        let mut attrs = MaybeUninit::uninit();
        // SAFETY: tcgetattr initializes on success. Nonblocking reads keep SIGINT
        // observable even if the terminal flushes between poll and read.
        let guard = unsafe {
            if libc::tcgetattr(0, attrs.as_mut_ptr()) != 0 {
                return Err(io::Error::last_os_error().into());
            }
            let old = attrs.assume_init();
            let mut mode = old;
            mode.c_lflag &= !(libc::ICANON | libc::ECHO | libc::IEXTEN);
            mode.c_lflag |= libc::ISIG;
            mode.c_iflag &= !(libc::ICRNL | libc::IXON);
            mode.c_cc[libc::VMIN] = 0;
            mode.c_cc[libc::VTIME] = 0;
            if libc::tcsetattr(0, libc::TCSANOW, &mode) != 0 {
                return Err(io::Error::last_os_error().into());
            }
            Keyboard(old, libc::TCSANOW)
        };
        write!(io::stderr(), "\x1b[?2004h")?;
        Ok(guard)
    }
    pub fn read(&mut self, ms: i32) -> Result<Vec<u8>> {
        check_interrupt()?;
        let mut poll = libc::pollfd {
            fd: 0,
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: one initialized pollfd and a valid writable buffer. VMIN and
        // VTIME are zero so a concurrent signal flush cannot strand the reader.
        let ready = unsafe { libc::poll(&mut poll, 1, ms) };
        check_interrupt()?;
        if ready < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                return Ok(vec![]);
            }
            return Err(err.into());
        }
        if ready == 0 {
            return Ok(vec![]);
        }
        if poll.revents & libc::POLLIN == 0 {
            return Err(Error::Interrupted);
        }
        let mut buf = vec![0; 4096];
        let n = unsafe { libc::read(0, buf.as_mut_ptr().cast(), buf.len()) };
        check_interrupt()?;
        if n < 0 {
            return Err(io::Error::last_os_error().into());
        }
        if n == 0 {
            return Err(Error::Interrupted);
        }
        buf.truncate(n as usize);
        Ok(buf)
    }
}

pub(super) fn fresh_reply() -> Result<bool> {
    let mut guard = Keyboard::new()?;
    guard.1 = libc::TCSAFLUSH;
    // Drain queued input, including the tail of any bracketed paste. Merely
    // tcflushing can discard an opening marker while leaving a delayed "yes".
    reply(true)?;
    write!(io::stderr(), " [y/N] ")?;
    io::stderr().flush()?;
    reply(false)
}

fn reply(discard: bool) -> Result<bool> {
    const OPEN: &[u8] = b"\x1b[200~";
    const CLOSE: &[u8] = b"\x1b[201~";
    let mut paste = false;
    let mut partial = false;
    let mut answer = Vec::new();
    let mut buf = [0u8; 4096];
    let mut last = std::time::Instant::now();
    loop {
        check_interrupt()?;
        let wait = paste || partial;
        let mut poll = libc::pollfd {
            fd: 0,
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: one valid pollfd and a writable buffer of buf.len() bytes.
        let n = unsafe {
            let ready = libc::poll(&mut poll, 1, if discard && !wait { 0 } else { 40 });
            check_interrupt()?;
            if ready < 0 {
                return Err(io::Error::last_os_error().into());
            }
            if ready == 0 {
                if wait && last.elapsed() > Duration::from_secs(5) {
                    return Err(Error::Protocol(
                        "Incomplete terminal input. No tool executed.".into(),
                    ));
                }
                if discard && !wait {
                    return Ok(false);
                }
                continue;
            }
            libc::read(0, buf.as_mut_ptr().cast(), buf.len())
        };
        if n < 0 {
            return Err(io::Error::last_os_error().into());
        }
        if n == 0 {
            return Err(Error::Interrupted);
        }
        last = std::time::Instant::now();
        let mut done = false;
        for &b in &buf[..n as usize] {
            answer.push(b.to_ascii_lowercase());
            if answer.ends_with(OPEN) {
                paste = true;
            }
            if answer.ends_with(CLOSE) {
                paste = false;
                done = true;
            }
            done |= matches!(b, b'\n' | b'\r' | 4);
            if answer.len() > 16 {
                answer.drain(..10);
                answer[0] = b'!';
            }
        }
        partial = answer
            .iter()
            .rposition(|b| *b == 27)
            .is_some_and(|i| OPEN.starts_with(&answer[i..]));
        if !discard && done && !paste && !partial {
            return Ok(matches!(
                answer.as_slice(),
                b"y\n" | b"yes\n" | b"y\r" | b"yes\r"
            ));
        }
    }
}

#[cfg(all(test, target_os = "linux"))]
#[test]
fn isolated_pty_steering_and_signal_restore() {
    use crate::cli::composer::Live;
    use std::{fs::File, os::fd::FromRawFd, process::Command};
    // Keep fd replacement and process-wide signal actions out of the test host.
    if std::env::var_os("KOJI_TEST_PTY").is_none() {
        let result = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "cli::terminal::unix::isolated_pty_steering_and_signal_restore",
            ])
            .env("KOJI_TEST_PTY", "1")
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stdout)
        );
        return;
    }
    thread::spawn(|| {
        thread::sleep(Duration::from_secs(8));
        std::process::exit(124)
    });
    let (mut master, mut slave) = (-1, -1);
    // SAFETY: openpty initializes two owned fds, dup2 gives stdin a separate
    // reference to the slave. No other reader is running in this subprocess.
    let mut writer = unsafe {
        assert_eq!(
            libc::openpty(
                &mut master,
                &mut slave,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut()
            ),
            0
        );
        assert_eq!(libc::dup2(slave, 0), 0);
        libc::close(slave);
        File::from_raw_fd(master)
    };
    let attrs = || {
        let mut value = MaybeUninit::uninit();
        // SAFETY: tcgetattr initializes value on success.
        unsafe {
            assert_eq!(libc::tcgetattr(0, value.as_mut_ptr()), 0);
            value.assume_init()
        }
    };
    let original = attrs();
    let signals = interrupts().unwrap();
    let mut live = Live::default();
    live.surface.start("Thinking".into()).unwrap();
    assert_eq!(attrs().c_lflag & (libc::ECHO | libc::ICANON), 0);
    writer.write_all(b"first\r").unwrap();
    live.command(signals.token.clone()).unwrap();
    writer.write_all(b"second\r\x07draft").unwrap();
    live.join().unwrap();
    // The pty line discipline can deliver the final write after the join.
    let mut pending = koji_code::agent::Steering::default();
    while live.surface.editor.text != "draft" || pending.messages.len() < 2 {
        let part = live.surface.steer().unwrap();
        pending.messages.extend(part.messages);
        pending.pause |= part.pause;
        thread::sleep(Duration::from_millis(2));
    }
    assert!(pending.pause);
    assert_eq!(
        pending.messages,
        vec![serde_json::json!("first"), serde_json::json!("second")]
    );
    assert_eq!(live.surface.editor.text, "draft");
    live.command(signals.token.clone()).unwrap();
    // SAFETY: interrupt only this isolated process after installing handlers.
    assert_eq!(unsafe { libc::raise(libc::SIGINT) }, 0);
    while !signals.token.is_cancelled() {
        thread::sleep(Duration::from_millis(5));
    }
    let _ = live.finish();
    assert_eq!(attrs().c_lflag, original.c_lflag);
    assert_eq!(attrs().c_iflag, original.c_iflag);
    assert_eq!(attrs().c_cc, original.c_cc);
}
