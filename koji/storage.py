"""Atomic private files. Windows uses current-user DPAPI with UI disabled."""
import os
from pathlib import Path
import stat
import tempfile


def private(info):
    if os.name == "nt":
        return not info.st_file_attributes & stat.FILE_ATTRIBUTE_REPARSE_POINT
    return info.st_uid == os.getuid() and not info.st_mode & 0o077


def _dpapi(data, encrypt):
    import ctypes as c

    class Blob(c.Structure):
        _fields_ = [("size", c.c_ulong), ("data", c.c_void_p)]

    buf = c.create_string_buffer(data)
    source = Blob(len(data), c.addressof(buf))
    result = Blob()
    api = c.windll.crypt32
    transform = api.CryptProtectData if encrypt else api.CryptUnprotectData
    if not transform(c.byref(source), None, None, None, None, 1, c.byref(result)):
        raise c.WinError()
    try:
        return c.string_at(result.data, result.size)
    finally:
        c.windll.kernel32.LocalFree(c.c_void_p(result.data))


def read_private(path):
    if os.name == "nt":
        info = path.lstat()
        if not stat.S_ISREG(info.st_mode) or not private(info):
            raise ValueError("Expected a regular private file.")
        return _dpapi(path.read_bytes(), False).decode()
    fd = os.open(path, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
    with os.fdopen(fd, encoding="utf-8") as stream:
        info = os.fstat(fd)
        if not stat.S_ISREG(info.st_mode) or not private(info):
            raise ValueError(f"Expected a private file owned by you. Check permissions on {path}.")
        return stream.read()


def write_private(path, text):
    data = text.encode()
    if os.name == "nt":
        data = _dpapi(data, True)
    tmp = tempfile.NamedTemporaryFile(dir=path.parent, delete=False)
    try:
        with tmp:
            tmp.write(data)
        os.replace(tmp.name, path)
    finally:
        Path(tmp.name).unlink(missing_ok=True)
