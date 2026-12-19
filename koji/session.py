"""Private, atomic checkpoints for conversations and active workflows."""
import hashlib
import json
import os
from pathlib import Path
import re
import stat
import tempfile
import uuid

from .agent import AgentError


SESSION_ID = re.compile(r"[0-9a-f]{32}")


class Session:
    @staticmethod
    def folder(cwd):
        root = Path(os.getenv("XDG_STATE_HOME") or Path.home() / ".local/state")
        if not root.is_absolute():
            raise AgentError("XDG_STATE_HOME must be absolute.")
        folder = root / "koji-code" / hashlib.sha256(os.fsencode(cwd.resolve())).hexdigest()
        folder.mkdir(parents=True, mode=0o700, exist_ok=True)
        check = folder.lstat()
        if not stat.S_ISDIR(check.st_mode) or check.st_uid != os.getuid() or check.st_mode & 0o077:
            raise AgentError("Expected a private session directory owned by you.")
        return folder

    @staticmethod
    def saved(cwd):
        """Newest first. Listing must not open transcripts or follow symlinks."""
        entries = []
        for path in Session.folder(cwd).glob("*.json"):
            if not SESSION_ID.fullmatch(path.stem):
                continue
            info = path.lstat()
            if stat.S_ISREG(info.st_mode) and info.st_uid == os.getuid() and not info.st_mode & 0o077:
                entries.append((info.st_mtime_ns, path))
        return sorted(entries, reverse=True)

    def __init__(self, cwd, key, resume=False, session_id=None):
        self.cwd = str(cwd.resolve())
        self.key = key
        if session_id is not None:
            if not SESSION_ID.fullmatch(session_id):
                raise AgentError("Invalid session ID. Use ./koji-code sessions to list IDs.")
            self.path = self.folder(cwd) / (session_id + ".json")
            if not self.path.exists():
                raise AgentError("Session not found in this working directory.")
        elif resume:
            # Fail closed on an unsafe latest checkpoint, never silently run an older task.
            paths = (p for p in self.folder(cwd).glob("*.json") if SESSION_ID.fullmatch(p.stem))
            self.path = max(paths, key=lambda p: p.lstat().st_mtime_ns, default=None)
            if not self.path:
                raise AgentError("No saved session in this working directory.")
        else:
            self.path = self.folder(cwd) / (uuid.uuid4().hex + ".json")

    @property
    def id(self):
        return self.path.stem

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
        if agent.workflow and agent.workflow.get("mode") == "swarm":
            agent.workflow["mode"] = "zerg"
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
