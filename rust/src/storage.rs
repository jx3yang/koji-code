//! Private UTF-8 files. Windows uses headerless current-user DPAPI, not Base64.
use crate::{Error, Result};
use std::{
    fs::{self, Metadata, OpenOptions},
    io::{Read, Write},
    path::{Path, PathBuf},
};

pub(crate) fn home() -> Result<PathBuf> {
    #[cfg(windows)]
    if let Some(dir) = std::env::var_os("USERPROFILE") {
        return Ok(dir.into());
    }
    std::env::home_dir().ok_or_else(|| Error::Storage("Cannot determine home directory.".into()))
}

/// Use Python's native spelling, not Rust's verbatim Windows path, for hashes,
/// checkpoint metadata and paths handed to Git Bash.
pub fn resolve(path: &Path) -> Result<PathBuf> {
    let resolved = path.canonicalize()?;
    #[cfg(windows)]
    {
        use std::path::{Component, Prefix};
        if let Some(Component::Prefix(prefix)) = resolved.components().next() {
            match prefix.kind() {
                Prefix::VerbatimDisk(_) | Prefix::VerbatimUNC(_, _) => {
                    let s = resolved
                        .to_str()
                        .ok_or_else(|| Error::Storage("Invalid workspace path.".into()))?;
                    if matches!(prefix.kind(), Prefix::VerbatimUNC(_, _)) {
                        return Ok(format!(r"\\{}", &s[8..]).into());
                    }
                    return Ok(s[4..].into());
                }
                _ => (),
            }
        }
    }
    Ok(resolved)
}

pub fn private(info: &Metadata) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        private_mode(info.uid(), info.mode() as libc::mode_t)
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
        info.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0
    }
}

pub(crate) fn create_private_dir(path: &Path) -> Result<()> {
    let mut builder = fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.recursive(true).create(path)?;
    verify_dir(path)
}

fn verify_dir(path: &Path) -> Result<()> {
    verify_dir_info(&path.symlink_metadata()?)
}

fn verify_dir_info(meta: &Metadata) -> Result<()> {
    if !meta.is_dir() || !private(meta) {
        return Err(Error::Storage(
            "Expected a private directory owned by you.".into(),
        ));
    }
    Ok(())
}

fn verify_file(info: &Metadata) -> Result<()> {
    if !info.is_file() || !private(info) {
        return Err(Error::Storage(
            "Expected a regular private file owned by you.".into(),
        ));
    }
    Ok(())
}

fn parent(path: &Path) -> Result<&Path> {
    let dir = path
        .parent()
        .ok_or_else(|| Error::Storage("Invalid storage path.".into()))?;
    verify_dir(dir)?;
    Ok(dir)
}

#[cfg(unix)]
fn private_mode(uid: libc::uid_t, mode: libc::mode_t) -> bool {
    // SAFETY: getuid takes no arguments and cannot fail.
    uid == unsafe { libc::getuid() } && mode & 0o077 == 0
}

/// Only an absent leaf is benign. Validate the directory through the handle
/// kept alive until deletion, not through a separate path lookup.
pub(crate) fn remove_private(path: &Path) -> Result<()> {
    let dir = path
        .parent()
        .ok_or_else(|| Error::Storage("Invalid storage path.".into()))?;
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_READ,
        };
        // Deny rename/delete and writes (including reparse point changes).
        options
            .share_mode(FILE_SHARE_READ)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT);
    }
    let directory = options.open(dir)?;
    verify_dir_info(&directory.metadata()?)?;
    #[cfg(windows)]
    {
        remove_by_handle(path)
    }
    #[cfg(unix)]
    remove_at(&directory, path)
}

#[cfg(windows)]
fn remove_by_handle(path: &Path) -> Result<()> {
    use std::os::windows::{fs::OpenOptionsExt, io::AsRawHandle};
    use windows_sys::Win32::Foundation::ERROR_FILE_NOT_FOUND;
    use windows_sys::Win32::Storage::FileSystem::{
        DELETE, FILE_DISPOSITION_INFO, FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES,
        FILE_SHARE_READ, FileDispositionInfo, SetFileInformationByHandle,
    };
    let file = match OpenOptions::new()
        .access_mode(DELETE | FILE_READ_ATTRIBUTES)
        .share_mode(FILE_SHARE_READ)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
    {
        Ok(file) => file,
        Err(e) if e.raw_os_error() == Some(ERROR_FILE_NOT_FOUND as i32) => return Ok(()),
        Err(e) => return Err(e.into()),
    };
    verify_file(&file.metadata()?)?;
    let disposition = FILE_DISPOSITION_INFO { DeleteFile: true };
    // SAFETY: the validated handle and correctly sized disposition live through the call.
    let ok = unsafe {
        SetFileInformationByHandle(
            file.as_raw_handle(),
            FileDispositionInfo,
            std::ptr::from_ref(&disposition).cast(),
            size_of::<FILE_DISPOSITION_INFO>() as u32,
        )
    };
    if ok == 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    Ok(())
}

#[cfg(unix)]
fn remove_at(directory: &fs::File, path: &Path) -> Result<()> {
    use std::os::{fd::AsRawFd, unix::ffi::OsStrExt};
    let name = path
        .file_name()
        .and_then(|n| std::ffi::CString::new(n.as_bytes()).ok())
        .ok_or_else(|| Error::Storage("Invalid storage path.".into()))?;
    let fd = directory.as_raw_fd();
    let mut info = std::mem::MaybeUninit::<libc::stat>::uninit();
    // SAFETY: fd and the terminated basename remain live; fstatat writes one stat.
    if unsafe {
        libc::fstatat(
            fd,
            name.as_ptr(),
            info.as_mut_ptr(),
            libc::AT_SYMLINK_NOFOLLOW,
        )
    } != 0
    {
        let e = std::io::Error::last_os_error();
        return if e.kind() == std::io::ErrorKind::NotFound {
            Ok(())
        } else {
            Err(e.into())
        };
    }
    // SAFETY: fstatat succeeded.
    let info = unsafe { info.assume_init() };
    if info.st_mode & libc::S_IFMT != libc::S_IFREG || !private_mode(info.st_uid, info.st_mode) {
        return Err(Error::Storage(
            "Expected a regular private file owned by you.".into(),
        ));
    }
    // SAFETY: same live directory and basename. unlinkat never follows a
    // replacement symlink, though it cannot condition removal on inode identity.
    if unsafe { libc::unlinkat(fd, name.as_ptr(), 0) } != 0 {
        let e = std::io::Error::last_os_error();
        if e.kind() != std::io::ErrorKind::NotFound {
            return Err(e.into());
        }
    }
    Ok(())
}

pub fn read_private(path: &Path) -> Result<String> {
    parent(path)?;
    verify_file(&path.symlink_metadata()?)?;
    let mut opts = OpenOptions::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT;
        opts.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
    let mut file = opts.read(true).open(path)?;
    verify_file(&file.metadata()?)?;
    let mut data = Vec::new();
    file.read_to_end(&mut data)?;
    #[cfg(windows)]
    let data = dpapi(&data, false)?;
    String::from_utf8(data).map_err(|_| Error::Storage("Invalid private file encoding.".into()))
}

pub fn write_private(path: &Path, text: &str) -> Result<()> {
    let dir = parent(path)?;
    match path.symlink_metadata() {
        Ok(meta) => verify_file(&meta)?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
        Err(e) => return Err(e.into()),
    }
    #[cfg(windows)]
    let data = dpapi(text.as_bytes(), true)?;
    #[cfg(unix)]
    let data = text.as_bytes();
    let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        tmp.as_file()
            .set_permissions(fs::Permissions::from_mode(0o600))?;
    }
    tmp.write_all(data.as_ref())?;
    tmp.as_file().sync_all()?;
    // Closing first also permits replacement on Windows. TempPath removes on failure.
    let closed = tmp.into_temp_path();
    closed.persist(path).map_err(|e| e.error)?;
    Ok(())
}

#[cfg(windows)]
fn dpapi(data: &[u8], encrypt: bool) -> Result<Vec<u8>> {
    use std::ptr::{null, null_mut};
    use windows_sys::Win32::{
        Foundation::LocalFree,
        Security::Cryptography::{
            CRYPT_INTEGER_BLOB, CRYPTPROTECT_UI_FORBIDDEN, CryptProtectData, CryptUnprotectData,
        },
    };
    use zeroize::Zeroize;
    let source = CRYPT_INTEGER_BLOB {
        cbData: data
            .len()
            .try_into()
            .map_err(|_| Error::Storage("Private file too large.".into()))?,
        pbData: data.as_ptr().cast_mut(),
    };
    let mut result = CRYPT_INTEGER_BLOB::default();
    // SAFETY: DPAPI reads exactly cbData bytes synchronously. On success the
    // output is owned by this caller until LocalFree, including on decryption.
    unsafe {
        let ok = if encrypt {
            CryptProtectData(
                &source,
                null(),
                null(),
                null(),
                null(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut result,
            )
        } else {
            CryptUnprotectData(
                &source,
                null_mut(),
                null(),
                null(),
                null(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut result,
            )
        };
        if ok == 0 {
            return Err(Error::Storage("Windows DPAPI operation failed.".into()));
        }
        if result.pbData.is_null() {
            return Ok(Vec::new());
        }
        let bytes = std::slice::from_raw_parts_mut(result.pbData, result.cbData as usize);
        let copy = bytes.to_vec();
        if !encrypt {
            bytes.zeroize();
        }
        LocalFree(result.pbData.cast());
        Ok(copy)
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::{PermissionsExt, symlink};

    #[test]
    fn unlink_stays_in_pinned_directory_after_rename() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("private");
        let moved = tmp.path().join("moved");
        create_private_dir(&dir).unwrap();
        let path = dir.join("checkpoint");
        write_private(&path, "original").unwrap();
        let pinned = fs::File::open(&dir).unwrap();
        fs::rename(&dir, &moved).unwrap();
        create_private_dir(&dir).unwrap();
        write_private(&path, "decoy").unwrap();
        remove_at(&pinned, &path).unwrap();
        assert!(!moved.join("checkpoint").exists());
        assert_eq!(read_private(&path).unwrap(), "decoy");
    }

    #[test]
    fn private_modes_and_no_symlinks() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("private");
        create_private_dir(&dir).unwrap();
        assert_eq!(dir.metadata().unwrap().permissions().mode() & 0o777, 0o700);
        let file = dir.join("item");
        write_private(&file, "first").unwrap();
        write_private(&file, "second").unwrap();
        assert_eq!(read_private(&file).unwrap(), "second");
        assert_eq!(file.metadata().unwrap().permissions().mode() & 0o777, 0o600);
        let alias = dir.join("alias");
        symlink(&file, &alias).unwrap();
        assert!(read_private(&alias).is_err());
        assert!(write_private(&alias, "other").is_err());
        let redirected = tmp.path().join("redirect");
        symlink(&dir, &redirected).unwrap();
        assert!(read_private(&redirected.join("item")).is_err());
        fs::set_permissions(&file, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(read_private(&file).is_err());
        assert!(remove_private(&file).is_err());
        assert!(file.exists());
    }
}
