"""Run an approved command as the current user on Linux."""

import math
import os
from pathlib import Path
import signal
import subprocess
import tempfile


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
            return {"output": preview, "full_output_path": log.name}

    def run(self, command: str) -> dict:
        """Use a new process group and log file for each command."""
        env = {k: os.environ[k] for k in ("PATH", "HOME", "LANG", "LC_ALL", "USER", "GODEBUG") if k in os.environ}
        env["KOJI_TMP"] = str(self.scratch)
        timed_out = False
        keep = False
        with tempfile.NamedTemporaryFile(dir=self.scratch, prefix="output-", suffix=".log", delete=False) as log:
            path = Path(log.name)
            try:
                proc = subprocess.Popen(
                    ["/bin/bash", "--noprofile", "--norc", "-c", command],
                    cwd=self.cwd,
                    env=env,
                    stdin=subprocess.DEVNULL,
                    stdout=log,
                    stderr=subprocess.STDOUT,
                    start_new_session=True,
                )
                try:
                    code = proc.wait(timeout=self.timeout)
                except subprocess.TimeoutExpired:
                    timed_out = True
                    code = 124
                finally:
                    # On timeout or Ctrl-C stop the whole pipeline, including helpers.
                    if proc.returncode is None:
                        try:
                            os.killpg(proc.pid, signal.SIGKILL)
                        except ProcessLookupError:
                            pass
                        proc.wait()

                output, keep = _preview(log, self.max_bytes)
                result = {"exit_code": code, "output": output, "timed_out": timed_out}
                if keep:
                    result["full_output_path"] = str(path)
                return result
            finally:
                if not keep:
                    path.unlink(missing_ok=True)
