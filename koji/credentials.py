"""A single local credential. Never log it or put it on the command line."""
import getpass
import os
from pathlib import Path
import stat
import tempfile
import warnings


def location():
    return Path.home() / ".config" / "koji-code" / "api_key"


def validate(key):
    key = key.strip()
    if not key or not key.isascii() or not key.isprintable() or " " in key:
        raise ValueError("Expected a single non-empty API key.")
    return key


def load_key():
    if os.environ.get("OPENAI_API_KEY"):
        return validate(os.environ["OPENAI_API_KEY"])
    path = location()
    try:
        fd = os.open(path, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
    except FileNotFoundError:
        raise ValueError("Run koji-code auth or set OPENAI_API_KEY first.") from None
    with os.fdopen(fd, encoding="utf-8") as f:
        info = os.fstat(fd)
        if not stat.S_ISREG(info.st_mode) or info.st_uid != os.getuid() or info.st_mode & 0o077:
            raise ValueError(f"Expected a private file owned by you. Check permissions on {path}.")
        return validate(f.read())


def save_key():
    path = location()
    with warnings.catch_warnings():
        warnings.simplefilter("error", getpass.GetPassWarning)
        try:
            key = validate(getpass.getpass("OpenAI API key (hidden): "))
        except getpass.GetPassWarning:
            raise ValueError("Open a terminal to enter a key securely.") from None
    path.parent.mkdir(mode=0o700, parents=True, exist_ok=True)
    parent = path.parent.lstat()
    if not stat.S_ISDIR(parent.st_mode) or parent.st_uid != os.getuid():
        raise ValueError("Use a private configuration directory owned by you.")
    path.parent.chmod(0o700)
    with tempfile.NamedTemporaryFile("w", dir=path.parent, delete=False) as tmp:
        try:
            tmp.write(key + "\n")
            tmp.flush()
            os.replace(tmp.name, path)
        finally:
            Path(tmp.name).unlink(missing_ok=True)
    print(f"Saved {path} (0600). No API request made.")
    if os.environ.get("OPENAI_API_KEY"):
        print("OPENAI_API_KEY takes precedence while it is set.")
