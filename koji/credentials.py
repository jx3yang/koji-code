"""A single local credential. Never log it or put it on the command line."""
import getpass
import os
from pathlib import Path
import stat
from .storage import private, read_private, write_private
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
        return validate(read_private(path))
    except FileNotFoundError:
        raise ValueError("Run koji-code auth or set OPENAI_API_KEY first.") from None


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
    owned = private(parent) if os.name == "nt" else parent.st_uid == os.getuid()
    if not stat.S_ISDIR(parent.st_mode) or not owned:
        raise ValueError("Use a private configuration directory owned by you.")
    if os.name != "nt":
        path.parent.chmod(0o700)
    write_private(path, key + "\n")
    protection = "Windows DPAPI" if os.name == "nt" else "0600"
    print(f"Saved {path} ({protection}). No API request made.")
    if os.environ.get("OPENAI_API_KEY"):
        print("OPENAI_API_KEY takes precedence while it is set.")
