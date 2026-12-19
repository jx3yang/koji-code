from contextlib import redirect_stderr, redirect_stdout
import io
import os
import sys
import tempfile
import unittest
from unittest.mock import patch

from koji.cli import main, display


class CLITest(unittest.TestCase):
    def setUp(self):
        state = tempfile.TemporaryDirectory()
        self.addCleanup(state.cleanup)
        env = patch.dict(os.environ, XDG_STATE_HOME=state.name)
        env.start()
        self.addCleanup(env.stop)

    def test_doctor_offline(self):
        out = io.StringIO()
        with patch.dict(os.environ, OPENAI_API_KEY="example-private"), patch.object(sys, "argv", ["koji-code", "doctor"]), redirect_stdout(out):
            self.assertEqual(main(), 0)
        self.assertNotIn("example-private", out.getvalue())
        self.assertIn("4 (bash, agent, swarm, cook)", out.getvalue())
        self.assertIn("1 (bash)", out.getvalue())

    def test_escape_terminal_controls(self):
        self.assertEqual(display("a\x1bb\r\u202e"), r"a\x1bb\r\u202e")

    @patch("koji.cli.Responses")
    def test_auto_approve_by_default(self, api):
        for argv, stdin in [(["run", "hello"], ""), ([], "hello\n/exit\n")]:
            api.return_value.create.side_effect = [
                {"output": [{"type": "function_call", "name": "bash", "call_id": "1",
                             "arguments": '{"command":"echo test"}'}]},
                {"output": [{"type": "message", "content": [{"text": "done"}]}]},
            ]
            log = io.StringIO()
            with patch.dict(os.environ, OPENAI_API_KEY="example-private"), \
                    patch.object(sys, "argv", ["koji-code", *argv]), \
                    patch.object(sys, "stdin", io.StringIO(stdin)), \
                    redirect_stderr(log), redirect_stdout(io.StringIO()), \
                    patch("koji.cli.Shell.run", return_value={"exit_code": 0}) as run:
                self.assertEqual(main(), 0)
                run.assert_called_once_with("echo test")
                self.assertIn("echo test", log.getvalue())
                self.assertNotIn("[y/N]", log.getvalue())

    @patch("koji.cli.Responses")
    def test_no_approval_via_pipe(self, api):
        api.return_value.create.return_value = {"output": [
            {"type": "function_call", "name": "bash", "call_id": "1", "arguments": '{"command":"echo test"}'}
        ]}
        with patch.dict(os.environ, OPENAI_API_KEY="example-private"), \
                patch.object(sys, "argv", ["koji-code", "--ask", "run", "hello"]), \
                patch.object(sys, "stdin", io.StringIO("yes\n")), \
                redirect_stderr(io.StringIO()), patch("koji.cli.Shell.run") as run:
            self.assertEqual(main(), 1)
            run.assert_not_called()
