use super::*;
use windows_sys::Win32::{
    Foundation::{FILETIME, SYSTEMTIME, WAIT_OBJECT_0, WAIT_TIMEOUT},
    System::{Console::*, Threading::WaitForSingleObject},
    UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_F8},
};

unsafe extern "system" fn interrupt(event: u32) -> i32 {
    if matches!(event, CTRL_C_EVENT | CTRL_BREAK_EVENT) {
        STOP.store(true, Ordering::Relaxed);
        return 1;
    }
    0
}

pub(super) struct Handlers;
impl Drop for Handlers {
    fn drop(&mut self) {
        // SAFETY: remove the same process handler installed below.
        unsafe {
            SetConsoleCtrlHandler(Some(interrupt), 0);
        }
    }
}
pub(super) fn install() -> io::Result<Handlers> {
    // SAFETY: the handler uses only a process-lifetime atomic.
    if unsafe { SetConsoleCtrlHandler(Some(interrupt), 1) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(Handlers)
}

fn approval_key(key: KEY_EVENT_RECORD) -> bool {
    let modifiers = LEFT_ALT_PRESSED
        | RIGHT_ALT_PRESSED
        | LEFT_CTRL_PRESSED
        | RIGHT_CTRL_PRESSED
        | SHIFT_PRESSED;
    // SAFETY: this record was read using the wide-character console API.
    let character = unsafe { key.uChar.UnicodeChar };
    key.bKeyDown != 0
        && key.wVirtualKeyCode == VK_F8
        && key.wRepeatCount == 1
        && key.dwControlKeyState & modifiers == 0
        && character == 0
}

pub(super) fn fresh_reply() -> Result<bool> {
    // SAFETY: stdin is borrowed, never closed. Only the conversation thread
    // reads it here. All buffers are sized by element count, not byte length.
    unsafe {
        let handle = GetStdHandle(STD_INPUT_HANDLE);
        if FlushConsoleInputBuffer(handle) == 0 {
            return Err(io::Error::last_os_error().into());
        }
        if GetAsyncKeyState(VK_F8.into()) < 0 {
            return Ok(false);
        }
        write!(io::stderr(), " [F8 approves, any other key denies] ")?;
        io::stderr().flush()?;
        let mut events = [INPUT_RECORD::default(); 32];
        loop {
            check_interrupt()?;
            match WaitForSingleObject(handle, 40) {
                WAIT_TIMEOUT => continue,
                WAIT_OBJECT_0 => (),
                _ => return Err(io::Error::last_os_error().into()),
            }
            let mut count = 0;
            if ReadConsoleInputW(handle, events.as_mut_ptr(), events.len() as u32, &mut count) == 0
            {
                return Err(io::Error::last_os_error().into());
            }
            let mut keys = events[..count as usize]
                .iter()
                .filter(|e| e.EventType as u32 == KEY_EVENT)
                .map(|e| e.Event.KeyEvent)
                .filter(|k| k.bKeyDown != 0);
            let Some(key) = keys.next() else { continue };
            if !approval_key(key) || keys.next().is_some() {
                return Ok(false);
            }
            let mut pending = 0;
            if GetNumberOfConsoleInputEvents(handle, &mut pending) == 0 {
                return Err(io::Error::last_os_error().into());
            }
            return Ok(pending == 0);
        }
    }
}

pub(super) fn local_time(seconds: u64) -> Option<String> {
    // Kernel32 time conversion isn't part of the library's windows-sys feature set.
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn FileTimeToSystemTime(input: *const FILETIME, out: *mut SYSTEMTIME) -> i32;
        fn SystemTimeToTzSpecificLocalTime(
            zone: *const std::ffi::c_void,
            utc: *const SYSTEMTIME,
            out: *mut SYSTEMTIME,
        ) -> i32;
    }
    let ticks = seconds
        .checked_add(11_644_473_600)?
        .checked_mul(10_000_000)?;
    let file = FILETIME {
        dwLowDateTime: ticks as u32,
        dwHighDateTime: (ticks >> 32) as u32,
    };
    let (mut utc, mut t) = (SYSTEMTIME::default(), SYSTEMTIME::default());
    // SAFETY: valid converted FILETIME, writable output structs; null selects local zone.
    unsafe {
        if FileTimeToSystemTime(&file, &mut utc) == 0
            || SystemTimeToTzSpecificLocalTime(std::ptr::null(), &utc, &mut t) == 0
        {
            return None;
        }
    }
    Some(format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
        t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        fs::OpenOptions,
        os::windows::{io::AsRawHandle, process::CommandExt},
        process::Command,
    };
    use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;

    fn inject(keys: &[u16]) {
        let records: Vec<_> = keys
            .iter()
            .map(|&code| INPUT_RECORD {
                EventType: KEY_EVENT as u16,
                Event: INPUT_RECORD_0 {
                    KeyEvent: KEY_EVENT_RECORD {
                        bKeyDown: 1,
                        wVirtualKeyCode: code,
                        wRepeatCount: 1,
                        ..Default::default()
                    },
                },
            })
            .collect();
        write_records(&records);
    }
    fn write_records(records: &[INPUT_RECORD]) {
        let mut count = 0;
        // SAFETY: input belongs to the test process's isolated console only.
        unsafe {
            assert_ne!(
                WriteConsoleInputW(
                    GetStdHandle(STD_INPUT_HANDLE),
                    records.as_ptr(),
                    records.len() as u32,
                    &mut count
                ),
                0
            );
        }
        assert_eq!(count as usize, records.len());
    }

    // The isolated child has a watchdog for stalled input and joins.
    fn wait_for_drain() {
        loop {
            let mut n = 0;
            // SAFETY: the isolated input handle is live until test teardown.
            unsafe {
                assert_ne!(
                    GetNumberOfConsoleInputEvents(GetStdHandle(STD_INPUT_HANDLE), &mut n),
                    0
                )
            };
            if n == 0 {
                break;
            }
            thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn isolated_console_approval_and_interrupt() {
        if std::env::var_os("KOJI_TEST_CONSOLE").is_none() {
            let status = Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "cli::terminal::windows::tests::isolated_console_approval_and_interrupt",
                ])
                .env("KOJI_TEST_CONSOLE", "1")
                .creation_flags(CREATE_NO_WINDOW)
                .status()
                .unwrap();
            assert!(status.success(), "isolated console: {status}");
            return;
        }
        thread::spawn(|| {
            thread::sleep(Duration::from_secs(8));
            std::process::exit(124);
        });
        let input = OpenOptions::new()
            .read(true)
            .write(true)
            .open("CONIN$")
            .unwrap();
        let output = OpenOptions::new()
            .read(true)
            .write(true)
            .open("CONOUT$")
            .unwrap();
        // SAFETY: verify isolation *before* changing standard handles, writing
        // key records, or sending any control event. Keep both files alive.
        unsafe {
            let mut pid = 0;
            assert_eq!(GetConsoleProcessList(&mut pid, 1), 1);
            assert_eq!(pid, std::process::id());
            assert_ne!(SetStdHandle(STD_INPUT_HANDLE, input.as_raw_handle()), 0);
            assert_ne!(SetStdHandle(STD_ERROR_HANDLE, output.as_raw_handle()), 0);
        }
        let cancel = interrupts().unwrap();
        // Real console input records, synthetic characters and clipboard only.
        use crate::cli::{composer::Surface, images};
        use windows_sys::Win32::UI::Input::KeyboardAndMouse::{VK_LEFT, VK_V};
        let _vt = Output::enable(STD_ERROR_HANDLE).unwrap();
        let mut surface = Surface::default();
        surface.editor.clipboard = images::Clipboard(|| Ok(b"fixture".to_vec()));
        let key = |vk, ch, mods| {
            let mut k = KEY_EVENT_RECORD {
                bKeyDown: 1,
                wVirtualKeyCode: vk,
                wRepeatCount: 1,
                dwControlKeyState: mods,
                ..Default::default()
            };
            k.uChar.UnicodeChar = ch;
            INPUT_RECORD {
                EventType: KEY_EVENT as u16,
                Event: INPUT_RECORD_0 { KeyEvent: k },
            }
        };
        let text: Vec<_> = "/ima\t🌱\r"
            .encode_utf16()
            .map(|ch| key(0, ch, 0))
            .collect();
        write_records(&text);
        let line = surface.read().unwrap().unwrap();
        assert_eq!(line, "/image 🌱");
        assert!(surface.editor.image_command(&line));
        write_records(&[
            key(VK_V, 0, LEFT_ALT_PRESSED),
            key(VK_V, 22, LEFT_CTRL_PRESSED),
            key(VK_LEFT, 0, 0),
            key(0, 33, 0),
            key(0, 13, 0),
        ]);
        let line = surface.read().unwrap().unwrap();
        assert_eq!(line, "🌱 [Image #1] [Image #2] [Image #3]! ");
        assert_eq!(
            surface.editor.images.submit(line).as_array().unwrap().len(),
            4
        );
        let redirect: Vec<_> = "redirect\rkeep"
            .encode_utf16()
            .map(|ch| key(0, ch, 0))
            .collect();
        write_records(&redirect);
        crate::cli::tests::check_interactive_steering();

        // A single poll at a model response boundary must see Enter even
        // behind key-up records, modifiers and split UTF-16 characters.
        let mut live = crate::cli::composer::Live::default();
        live.surface.start("Thinking".into()).unwrap();
        let mut up = key(0, 0, 0);
        up.Event.KeyEvent.bKeyDown = 0;
        let mut records = vec![up; 80];
        for ch in "change \u{1f680}\rnext\rdraft".encode_utf16() {
            records.extend([key(0, ch, 0), up]);
        }
        write_records(&records);
        let queued = live.surface.steer().unwrap();
        assert_eq!(queued.messages, ["change \u{1f680}", "next"]);
        assert!(!queued.pause);
        assert_eq!(live.surface.editor.text, "draft");

        // The Bash reader queues edits without cancelling the command. A
        // partial draft survives Ctrl-G and the return to idle editing.
        live.command(cancel.token.clone()).unwrap();
        write_records(&[
            key(0, 13, 0),
            key(0, 120, 0),
            key(b'G' as u16, 7, LEFT_CTRL_PRESSED),
        ]);
        wait_for_drain();
        live.join().unwrap();
        let queued = live.surface.steer().unwrap();
        assert_eq!(queued.messages, ["draft"]);
        assert!(queued.pause && !cancel.token.is_cancelled());
        live.finish().unwrap();
        write_records(&[key(0, 13, 0)]);
        assert_eq!(live.surface.read().unwrap().as_deref(), Some("x"));

        live.surface.start("Thinking".into()).unwrap();
        inject(&[VK_F8]);
        assert!(live.surface.steer().unwrap().messages.is_empty());
        live.surface.before_approval().unwrap();
        // Even if command_finished is skipped, finish must reclaim the draft.
        live.surface.editor.insert("keep");
        let stop = Cancellation::new();
        live.command(stop.clone()).unwrap();
        stop.cancel();
        live.finish().unwrap();
        assert_eq!(live.surface.editor.text, "keep");

        let y = b'Y' as u16;
        for (stale, fresh, allowed) in [
            (VK_F8, vec![y], false),
            (y, vec![VK_F8], true),
            (y, vec![VK_F8, y], false),
        ] {
            inject(&[stale]);
            let writer = thread::spawn(move || {
                wait_for_drain();
                thread::sleep(Duration::from_millis(20));
                inject(&fresh);
            });
            assert_eq!(confirm("test?").unwrap(), allowed);
            writer.join().unwrap();
        }
        // SAFETY: this hidden console has no other attached processes.
        unsafe {
            assert_ne!(GenerateConsoleCtrlEvent(CTRL_BREAK_EVENT, 0), 0);
        }
        for _ in 0..100 {
            if cancel.token.is_cancelled() {
                return;
            }
            thread::sleep(Duration::from_millis(10));
        }
        panic!("interrupt did not cancel the shared token");
    }
}
