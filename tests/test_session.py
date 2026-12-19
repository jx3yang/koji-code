from contextlib import redirect_stderr, redirect_stdout
import io
import json
import os
from pathlib import Path
import sys
import tempfile
import unittest
from unittest.mock import Mock, patch

from koji.agent import Agent, AgentError
from koji.cli import main
from koji.session import Session
from tests.test_agent import call, message, response


class SessionTests(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        env = patch.dict(os.environ, XDG_STATE_HOME=tmp.name, OPENAI_API_KEY="dummy-private-example")
        env.start()
        self.addCleanup(env.stop)

    def cli(self, argv, replies, stdin=""):
        log = io.StringIO()
        with patch.object(sys, "argv", ["koji-code", *argv]), patch.object(sys, "stdin", io.StringIO(stdin)), \
                patch("koji.cli.Responses") as api, redirect_stderr(log), redirect_stdout(log):
            client = api.return_value
            client.create.side_effect = replies
            rc = main()
            return rc, client, log.getvalue()

    def test_restart_preserves_completed_actions(self):
        marker = self.root / "marker"
        rc, _, log = self.cli(["run", "--max-turns", "2", "do something"], [
            response(call(f'echo once >> "{marker}"')),
            response(call(f'echo twice >> "{marker}"', "b")),
        ])
        self.assertEqual(rc, 2)
        self.assertIn("checkpoint saved", log.lower())
        path, = self.root.rglob("*.json")
        self.assertEqual(path.stat().st_mode & 0o777, 0o600)
        self.assertNotIn("dummy-private-example", path.read_text())
        self.assertEqual(json.loads(path.read_text())["status"], "paused")
        rc, api, log = self.cli(["resume", "--max-turns", "2"], [response(message("finished"))], "/exit\n")
        self.assertEqual(rc, 0)
        self.assertIn("finished", log)
        self.assertIn("30 in", log)
        self.assertEqual(marker.read_text(), "once\n")
        history = api.create.call_args.args[1]
        self.assertEqual(history[0]["content"], "do something")
        self.assertEqual(history[4]["call_id"], "b")
        self.assertIn("before execution", history[4]["output"])
        rc, api, _ = self.cli(["resume"], [], "/exit\n")
        api.create.assert_not_called()
        self.assertEqual(rc, 0)

    def test_interactive_pause_and_clear(self):
        rc, api, log = self.cli(["--max-turns", "1"], [response(call("false")), response(message("ok"))],
                                "start\n/continue\n/clear\n/exit\n")
        self.assertEqual(rc, 0)
        self.assertEqual(api.create.call_count, 2)
        self.assertIn("/continue", log)
        self.assertFalse(list(self.root.rglob("*.json")))

    def test_interrupted_command_is_not_replayed(self):
        marker = self.root / "marker"
        def interrupted(cmd):
            marker.write_text("changed")
            raise KeyboardInterrupt
        with patch("koji.cli.Shell.run", side_effect=interrupted):
            rc, _, _ = self.cli(["run", "go"], [response(call("example"))])
        self.assertEqual(rc, 130)
        with patch("koji.cli.Shell.run") as run:
            rc, api, log = self.cli(["resume"], [response(message("check changes"))], "/exit\n")
            self.assertEqual(rc, 0)
            self.assertIn("unknown", log)
            self.assertIn("Outcome unknown", api.create.call_args.args[1][2]["output"])
            run.assert_not_called()
        self.assertEqual(marker.read_text(), "changed")

    def test_workspace_and_secret(self):
        session = Session(self.root, "fake-secret")
        agent = Agent(Mock(), Mock(), Mock(), Mock())
        agent.history = [{"role": "user", "content": "fake-secret"}]
        with self.assertRaises(AgentError):
            session.save(agent, "working")
        self.assertFalse(session.path.exists())
        agent.history.clear()
        session.save(agent, "complete")
        with self.assertRaises(AgentError):
            Session(self.root / "other", "fake-secret", resume=True)

    def test_handoff_and_unlimited_default(self):
        notes = self.root / "notes.md"
        notes.write_text("finish both modes")
        replies = [response(call("true", str(i))) for i in range(52)] + [response(message("finished"))]
        with patch("koji.cli.Shell.run", return_value={"exit_code": 0}) as run:
            rc, api, log = self.cli(["resume", "--from-file", str(notes)], replies, "/usage\n/exit\n")
        self.assertEqual(rc, 0)
        self.assertEqual(run.call_count, 52)
        self.assertEqual(api.create.call_count, 53)
        self.assertEqual(api.create.call_args.args[1][0]["content"], "finish both modes")
        self.assertIn("530 input", log)

    def test_multiline_and_restored_ask_policy(self):
        rc, api, _ = self.cli(["--ask"], [response(message("done"))], "/paste\nfirst\nsecond\n/end\n/exit\n")
        self.assertEqual(rc, 0)
        self.assertEqual(api.create.call_args.args[1][0]["content"], "first\nsecond")
        with patch("koji.cli.Shell.run") as run:
            rc, _, log = self.cli(["resume"], [response(call("true"))], "follow up\n")
        self.assertEqual(rc, 1)
        self.assertIn("ask before Bash", log)
        run.assert_not_called()
