"""Run an approved command as the current user."""

import math
import os
from pathlib import Path
import shutil
import signal
import subprocess
import tempfile
import time


def bash_path():
    if os.name != "nt":
        return shutil.which("/bin/bash")
    roots = [Path(os.getenv("ProgramFiles", r"C:\Program Files")) / "Git"]
    if "LOCALAPPDATA" in os.environ:
        roots.append(Path(os.environ["LOCALAPPDATA"]) / "Programs/Git")
    for entry in os.get_exec_path():
        directory = Path(entry)
        if directory.is_absolute() and (directory / "git.exe").is_file():
            roots.append(directory.parent)
    return next((str(root / "usr/bin/bash.exe") for root in roots if (root / "usr/bin/bash.exe").is_file()), None)


def _windows_wait(proc, timeout):
    """Release Bash only after its descendants will inherit our job."""
    import ctypes as c

    kernel = c.windll.kernel32
    kernel.CreateJobObjectW.restype = c.c_void_p
    job = c.c_void_p(kernel.CreateJobObjectW(None, None))
    try:
        if not job or not kernel.AssignProcessToJobObject(job, c.c_void_p(int(proc._handle))):
            raise c.WinError()
        with proc.stdin:
            proc.stdin.write(b"start\n")
        return proc.wait(timeout=timeout)
    finally:
        if job:
            kernel.TerminateJobObject(job, 1)
            kernel.CloseHandle(job)
        if proc.returncode is None:
            proc.kill()
            proc.wait()
        proc.stdin.close()


def _preview(log, limit: int) -> tuple[str, bool]:
    """Keep a bounded UTF-8 preview and preserve oversized or binary output."""
    size = log.seek(0, os.SEEK_END)
    log.seek(0)
    if size <= limit:
        data = log.read(size)
        try:
            return data.decode(), False
        except UnicodeDecodeError:
            return data.decode(errors="ignore"), True

    marker = "\n...\n" if limit >= 8 else ""
    room = limit - len(marker)
    head, tail = (room + 1) // 2, room // 2
    first = log.read(head).decode(errors="ignore")
    log.seek(-tail, os.SEEK_END)
    last = log.read(tail).decode(errors="ignore")
    return first + marker + last, True


class Shell:
    def __init__(self, cwd: Path, scratch: Path, timeout: float = 120, max_bytes: int = 8192):
        if not math.isfinite(timeout) or timeout <= 0 or max_bytes < 1:
            raise ValueError("timeout and max_bytes must be positive")
        self.cwd = Path(cwd).resolve()
        self.scratch = Path(scratch).resolve()
        self.scratch.mkdir(mode=0o700, parents=True, exist_ok=True)
        self.timeout = timeout
        self.max_bytes = max_bytes

    def report(self, text: str) -> dict:
        """Apply the same preview limit to an in-process command's report."""
        data = text.encode()
        if len(data) <= self.max_bytes:
            return {"output": text}
        with tempfile.NamedTemporaryFile(dir=self.scratch, prefix="report-", delete=False) as log:
            log.write(data)
            preview, _ = _preview(log, self.max_bytes)
            return {"output": preview, "full_output_path": Path(log.name).as_posix()}

    def run(self, command: str) -> dict:
        """Use a new process group and log file for each command."""
        env = {k: os.environ[k] for k in ("PATH", "HOME", "LANG", "LC_ALL", "USER", "GODEBUG") if k in os.environ}
        bash = bash_path()
        if not bash:
            raise FileNotFoundError("Bash missing. Install Git for Windows or /bin/bash.")
        env["KOJI_TMP"] = self.scratch.as_posix()
        if os.name == "nt":
            for name in ("SystemRoot", "TEMP", "TMP", "USERPROFILE", "LOCALAPPDATA", "PATHEXT", "COMSPEC"):
                if name in os.environ:
                    env[name] = os.environ[name]
            env.setdefault("SystemRoot", r"C:\Windows")
            env.setdefault("HOME", str(Path.home()) if "USERPROFILE" in env else str(self.cwd))
            root = Path(bash).parents[2]
            env["PATH"] = os.pathsep.join([str(root / "usr/bin"), str(root / "bin"), env.get("PATH", "")]).rstrip(os.pathsep)
            command = "read -r || exit 1\nexec </dev/null\n" + command
        timed_out = False
        keep = False
        with tempfile.NamedTemporaryFile(dir=self.scratch, prefix="output-", suffix=".log", delete=False) as log:
            path = Path(log.name)
            try:
                proc = subprocess.Popen(
                    [bash, "--noprofile", "--norc", "-c", command],
                    cwd=self.cwd,
                    env=env,
                    stdin=subprocess.PIPE if os.name == "nt" else subprocess.DEVNULL,
                    stdout=log,
                    stderr=subprocess.STDOUT,
                    start_new_session=True,
                )
                try:
                    if os.name == "nt":
                        code = _windows_wait(proc, self.timeout)
                    else:
                        code = proc.wait(timeout=self.timeout)
                except subprocess.TimeoutExpired:
                    timed_out = True
                    code = 124
                finally:
                    # On timeout or Ctrl-C stop the whole pipeline, including helpers.
                    if os.name != "nt" and proc.returncode is None:
                        try:
                            os.killpg(proc.pid, signal.SIGKILL)
                        except ProcessLookupError:
                            pass
                        proc.wait()

                output, keep = _preview(log, self.max_bytes)
                result = {"exit_code": code, "output": output, "timed_out": timed_out}
                if keep:
                    result["full_output_path"] = path.as_posix()
                return result
            finally:
                log.close()
                if not keep:
                    # Terminated Windows children can briefly retain inherited handles.
                    for retry in range(21):
                        try:
                            path.unlink(missing_ok=True)
                            break
                        except PermissionError:
                            if os.name != "nt" or retry == 20:
                                raise
                            time.sleep(.025)
