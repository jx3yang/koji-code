use super::{Result, check_interrupt, io};
use windows_sys::Win32::{
    Foundation::{WAIT_OBJECT_0, WAIT_TIMEOUT},
    System::{Console::*, Threading::WaitForSingleObject},
    UI::Input::KeyboardAndMouse::{
        VK_DELETE, VK_DOWN, VK_END, VK_HOME, VK_LEFT, VK_RIGHT, VK_UP, VK_V,
    },
};

pub(crate) fn size(stdout: bool) -> (usize, usize) {
    let mut s = CONSOLE_SCREEN_BUFFER_INFO::default();
    // SAFETY: the output handle is borrowed and s points to writable storage.
    if unsafe {
        GetConsoleScreenBufferInfo(
            GetStdHandle(if stdout {
                STD_OUTPUT_HANDLE
            } else {
                STD_ERROR_HANDLE
            }),
            &mut s,
        )
    } != 0
    {
        let r = s.srWindow;
        return (
            (r.Right - r.Left) as usize + 1,
            (r.Bottom - r.Top) as usize + 1,
        );
    }
    (80, 24)
}

pub(crate) struct Output(u32, u32);
impl Output {
    pub fn enable(stream: u32) -> io::Result<Self> {
        // SAFETY: standard handles remain owned by the host. Restore only modes
        // successfully changed by this scope, even if both outputs are shared.
        unsafe {
            let h = GetStdHandle(stream);
            let mut old = 0;
            if GetConsoleMode(h, &mut old) == 0
                || SetConsoleMode(
                    h,
                    old | ENABLE_PROCESSED_OUTPUT | ENABLE_VIRTUAL_TERMINAL_PROCESSING,
                ) == 0
            {
                return Err(io::Error::last_os_error());
            }
            Ok(Self(stream, old))
        }
    }
}
impl Drop for Output {
    fn drop(&mut self) {
        unsafe {
            SetConsoleMode(GetStdHandle(self.0), self.1);
        }
    }
}

// Move this decoder with the live draft during Bash. It is released before
// fresh_reply takes exclusive ownership of the input buffer for approval.
#[derive(Default)]
pub(crate) struct Keyboard {
    high: Option<u16>,
}
impl Keyboard {
    pub fn new() -> Result<Self> {
        Ok(Self::default())
    }
    pub fn read(&mut self, ms: i32) -> Result<Vec<u8>> {
        // A zero-timeout read is a live drain. An ignored key-up, resize or
        // high surrogate is not EOF: Enter may already be queued behind it.
        let mut records = [INPUT_RECORD::default(); 64];
        let mut bytes = Vec::new();
        // Bound even a flood of records that decode to no bytes (e.g. mouse
        // events). Never let it strand a command join or allow a stale action.
        for _ in 0..1024 {
            check_interrupt()?;
            // SAFETY: stdin is borrowed, this editor is the sole reader and
            // the union is inspected only for initialized key events.
            unsafe {
                let handle = GetStdHandle(STD_INPUT_HANDLE);
                match WaitForSingleObject(handle, ms as u32) {
                    WAIT_TIMEOUT => return Ok(bytes),
                    WAIT_OBJECT_0 => (),
                    _ => return Err(io::Error::last_os_error().into()),
                }
                let mut n = 0;
                let count = if ms == 0 { records.len() as u32 } else { 1 };
                if ReadConsoleInputW(handle, records.as_mut_ptr(), count, &mut n) == 0 {
                    return Err(io::Error::last_os_error().into());
                }
                for record in &records[..n as usize] {
                    if record.EventType as u32 == KEY_EVENT {
                        bytes.extend(self.decode(record.Event.KeyEvent));
                    }
                }
            }
            if ms != 0 || !bytes.is_empty() {
                return Ok(bytes);
            }
        }
        Err(io::Error::other("Console input overflow.").into())
    }
    fn decode(&mut self, key: KEY_EVENT_RECORD) -> Vec<u8> {
        if key.bKeyDown == 0 {
            return vec![];
        }
        let mods = key.dwControlKeyState;
        let text = match key.wVirtualKeyCode {
            VK_V if mods
                & (LEFT_ALT_PRESSED
                    | RIGHT_ALT_PRESSED
                    | LEFT_CTRL_PRESSED
                    | RIGHT_CTRL_PRESSED)
                != 0 =>
            {
                "\x16"
            }
            VK_UP => "\x1b[A",
            VK_DOWN => "\x1b[B",
            VK_LEFT => "\x1b[D",
            VK_RIGHT => "\x1b[C",
            VK_HOME => "\x1b[H",
            VK_END => "\x1b[F",
            VK_DELETE => "\x1b[3~",
            _ => {
                // SAFETY: records come from ReadConsoleInputW, never the ANSI API.
                let unit = unsafe { key.uChar.UnicodeChar };
                if unit == 0 || unit == 27 {
                    return vec![];
                }
                if (0xd800..=0xdbff).contains(&unit) {
                    self.high = Some(unit);
                    return vec![];
                }
                let scalars = char::decode_utf16(self.high.take().into_iter().chain([unit]))
                    .map(|v| v.unwrap_or(char::REPLACEMENT_CHARACTER))
                    .collect::<String>();
                return scalars.repeat(key.wRepeatCount as usize).into_bytes();
            }
        };
        text.repeat(key.wRepeatCount as usize).into_bytes()
    }
}
