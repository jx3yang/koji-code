use crate::{Error, Result, storage};
use std::{
    env,
    io::{self, IsTerminal, Write},
    path::{Path, PathBuf},
};
use zeroize::Zeroizing;

#[derive(Clone)]
pub struct Secret(Zeroizing<String>);

impl Secret {
    pub fn new(value: &str) -> Result<Self> {
        let key = value.trim();
        if key.is_empty() || !key.bytes().all(|b| b.is_ascii_graphic()) {
            return Err(Error::Storage(
                "Expected a single non-empty API key.".into(),
            ));
        }
        Ok(Self(Zeroizing::new(key.into())))
    }
    pub(crate) fn expose(&self) -> &str {
        &self.0
    }
    pub(crate) fn in_json(&self, text: &str) -> bool {
        let key = self.expose();
        if text.contains(key) {
            return true;
        }
        if key.contains(['"', '\\']) {
            let quoted = Zeroizing::new(serde_json::to_string(key).expect("string is JSON"));
            return text.contains(&quoted[1..quoted.len() - 1]);
        }
        false
    }
}

pub fn location() -> Result<PathBuf> {
    Ok(storage::home()?.join(".config/koji-code/api_key"))
}

pub fn load_key() -> Result<Secret> {
    match env::var("OPENAI_API_KEY") {
        Ok(s) if !s.is_empty() => return Secret::new(&Zeroizing::new(s)),
        Err(env::VarError::NotUnicode(_)) => return Err(Error::Storage("Invalid API key.".into())),
        _ => (),
    }
    load_at(&location()?)
}

fn load_at(path: &Path) -> Result<Secret> {
    match storage::read_private(path) {
        Ok(text) => Secret::new(&Zeroizing::new(text)),
        Err(Error::Io(e)) if e.kind() == io::ErrorKind::NotFound => Err(Error::Storage(
            "Run koji-code auth or set OPENAI_API_KEY first.".into(),
        )),
        Err(e) => Err(e),
    }
}

fn save_at(path: &Path, key: &Secret) -> Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| Error::Storage("Invalid credential path.".into()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        if let Ok(info) = parent.symlink_metadata() {
            // SAFETY: getuid has no arguments or failure case.
            if !info.is_dir() || info.uid() != unsafe { libc::getuid() } {
                return Err(Error::Storage(
                    "Use a private configuration directory owned by you.".into(),
                ));
            }
            std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700))?;
        }
    }
    storage::create_private_dir(parent)?;
    storage::write_private(path, &Zeroizing::new(format!("{}\n", key.expose())))
}

/// Prompt on a real terminal only. No command-line or echoed fallback.
pub fn save_key() -> Result<PathBuf> {
    let stdin = io::stdin();
    if !stdin.is_terminal() {
        return Err(Error::Storage(
            "Open a terminal to enter a key securely.".into(),
        ));
    }
    let mut line = Zeroizing::new(String::new());
    {
        let _guard = Hidden::enter()?;
        eprint!("OpenAI API key (hidden): ");
        io::stderr().flush()?;
        let n = stdin.read_line(&mut line)?;
        eprintln!();
        if n == 0 {
            return Err(Error::Interrupted);
        }
    }
    let key = Secret::new(&line)?;
    let path = location()?;
    save_at(&path, &key)?;
    Ok(path)
}

#[cfg(windows)]
use windows_sys::Win32::System::Console::{
    ENABLE_ECHO_INPUT, GetConsoleMode, GetStdHandle, STD_INPUT_HANDLE, SetConsoleMode,
};
#[cfg(windows)]
struct Hidden(windows_sys::Win32::Foundation::HANDLE, u32);
#[cfg(windows)]
impl Hidden {
    fn enter() -> io::Result<Self> {
        let mut mode = 0;
        // SAFETY: borrowed standard handle, valid writable output pointer.
        unsafe {
            let handle = GetStdHandle(STD_INPUT_HANDLE);
            if GetConsoleMode(handle, &mut mode) == 0
                || SetConsoleMode(handle, mode & !ENABLE_ECHO_INPUT) == 0
            {
                return Err(io::Error::last_os_error());
            }
            Ok(Self(handle, mode))
        }
    }
}
#[cfg(windows)]
impl Drop for Hidden {
    fn drop(&mut self) {
        // SAFETY: restore the borrowed handle's original mode.
        unsafe {
            SetConsoleMode(self.0, self.1);
        }
    }
}

#[cfg(unix)]
struct Hidden(libc::termios);
#[cfg(unix)]
impl Hidden {
    fn enter() -> io::Result<Self> {
        // SAFETY: tcgetattr initializes the output on success; tcsetattr copies it.
        unsafe {
            let mut mode = std::mem::MaybeUninit::uninit();
            if libc::tcgetattr(0, mode.as_mut_ptr()) != 0 {
                return Err(io::Error::last_os_error());
            }
            let old = mode.assume_init();
            let mut new = old;
            new.c_lflag &= !(libc::ECHO | libc::ECHONL);
            if libc::tcsetattr(0, libc::TCSAFLUSH, &new) != 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(Self(old))
        }
    }
}
#[cfg(unix)]
impl Drop for Hidden {
    fn drop(&mut self) {
        // SAFETY: original terminal attributes for stdin.
        unsafe {
            libc::tcsetattr(0, libc::TCSAFLUSH, &self.0);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn synthetic_key_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config/api_key");
        for bad in ["", " ", "a b", "a\nb", "a\u{7f}", "\u{3c0}"] {
            assert!(Secret::new(bad).is_err());
        }
        for key in ["offline-test-one", "offline-test-two"] {
            save_at(&path, &Secret::new(&format!(" {key}\n")).unwrap()).unwrap();
            assert_eq!(load_at(&path).unwrap().expose(), key);
            assert_eq!(storage::read_private(&path).unwrap(), format!("{key}\n"));
            #[cfg(windows)]
            assert!(
                !std::fs::read(&path)
                    .unwrap()
                    .windows(key.len())
                    .any(|x| x == key.as_bytes())
            );
        }
        assert_eq!(path.parent().unwrap().read_dir().unwrap().count(), 1);
        std::fs::write(&path, b"\xff").unwrap();
        assert!(load_at(&path).is_err());
    }
}
