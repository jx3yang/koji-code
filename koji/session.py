"""Private, atomic checkpoints for conversations and active workflows."""
import hashlib
import json
import os
from pathlib import Path
import stat
import tempfile
import uuid

from .agent import AgentError


class Session:
    def __init__(self, cwd, key, resume=False):
        self.cwd = str(cwd.resolve())
        self.key = key
        root = Path(os.getenv("XDG_STATE_HOME") or Path.home() / ".local/state")
        if not root.is_absolute():
            raise AgentError("XDG_STATE_HOME must be absolute.")
        folder = root / "koji-code" / hashlib.sha256(os.fsencode(self.cwd)).hexdigest()
        folder.mkdir(parents=True, mode=0o700, exist_ok=True)
        check = folder.lstat()
        if not stat.S_ISDIR(check.st_mode) or check.st_uid != os.getuid() or check.st_mode & 0o077:
            raise AgentError("Expected a private session directory owned by you.")
        self.path = folder / (uuid.uuid4().hex + ".json")
        if resume:
            self.path = max(folder.glob("*.json"), key=lambda p: p.lstat().st_mtime_ns, default=None)
            if not self.path:
                raise AgentError("No saved session in this working directory.")

    def save(self, agent, status, ask=False):
        data = dict(version=1, ask=ask, cwd=self.cwd, status=status, history=agent.history,
                    usage=agent.usage, workflow=agent.workflow)
        payload = json.dumps(data, ensure_ascii=False)
        if self.key in payload:
            raise AgentError("Stopped before saving a session containing the configured API key.")
        with tempfile.NamedTemporaryFile("w", encoding="utf-8", dir=self.path.parent, delete=False) as f:
            try:
                f.write(payload)
                f.flush()
                os.replace(f.name, self.path)
            finally:
                Path(f.name).unlink(missing_ok=True)

    def restore(self, agent):
        info = self.path.lstat()
        if not stat.S_ISREG(info.st_mode) or info.st_uid != os.getuid() or info.st_mode & 0o077:
            raise AgentError("Refusing to load a non-private checkpoint.")
        data = json.loads(self.path.read_text(encoding="utf-8"))
        if data.get("version") != 1 or data.get("cwd") != self.cwd:
            raise AgentError("Checkpoint belongs to another directory or version.")
        self.ask = data.get("ask", False)
        agent.history = data["history"]
        agent.usage = data["usage"]
        agent.workflow = data.get("workflow")
        if data["status"] in ("executing", "proposed"):
            history = agent.history
            if agent.workflow:
                step = agent.workflow["steps"][agent.workflow["active"]]
                history = step.get("history", agent.workflow.get("history", history))
            # The process may have died after a side effect but before saving the result.
            call = next(i for i in reversed(history) if i.get("type") == "function_call")
            outcome = ("Interrupted before execution. No command ran."
                       if data["status"] == "proposed" else
                       "Interrupted. Outcome unknown. Check the workspace before proceeding.")
            history.append({"type": "function_call_output", "call_id": call["call_id"],
                            "output": outcome})
        return data["status"]
