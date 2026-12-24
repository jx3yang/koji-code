import os
from pathlib import Path
import signal
import subprocess
import tempfile
import unittest
from unittest.mock import patch

from koji.shell import Shell


class ShellTests(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.cwd = Path(tmp.name).resolve()
        self.scratch = self.cwd / "scratch dir"
        self.pwd = "pwd -W" if os.name == "nt" else "pwd"
        self.shell = Shell(self.cwd, self.scratch)

    def test_environment_and_exit_code(self):
        with patch.dict(os.environ, OPENAI_API_KEY="secret", BASH_ENV="/dev/null", GH_TOKEN="secret"):
            result = self.shell.run(
                f'printf "%s" "$({self.pwd})|$KOJI_TMP|$OPENAI_API_KEY$GH_TOKEN$BASH_ENV"; echo failed >&2; exit 7'
            )
        self.assertEqual(result, {"exit_code": 7, "output": f"{self.cwd.as_posix()}|{self.scratch.as_posix()}|failed\n", "timed_out": False})
        self.assertEqual(list(self.scratch.iterdir()), [])

    def test_godebug_is_inherited_only_when_set(self):
        command = 'printf %s "${GODEBUG-unset}"'
        with patch.dict(os.environ, clear=True):
            self.assertEqual(self.shell.run(command)["output"], "unset")
            os.environ["GODEBUG"] = "netedns0=0,netdns=go"
            self.assertEqual(self.shell.run(command)["output"], "netedns0=0,netdns=go")

    def test_generated_helper_survives_across_calls(self):
        self.shell.run('echo "echo helper" > "$KOJI_TMP/helper.sh"; cd /')
        result = self.shell.run('bash "$KOJI_TMP/helper.sh"; ' + self.pwd)
        self.assertEqual(result["output"], f"helper\n{self.cwd.as_posix()}\n")
        self.assertEqual(result["exit_code"], 0)

    def test_large_output(self):
        shell = Shell(self.cwd, self.scratch, max_bytes=64)
        result = shell.run("printf 'start%0100000dend' 1")
        self.assertEqual(len(result["output"].encode()), 64)
        self.assertTrue(result["output"].startswith("start"))
        self.assertTrue(result["output"].endswith("end"))
        path = Path(result["full_output_path"])
        self.assertEqual(path.parent, self.scratch)
        if os.name != "nt":
            self.assertEqual(path.stat().st_mode & 0o777, 0o600)
        self.assertEqual(path.read_text(), "start" + "1".zfill(100000) + "end")

    def test_binary_and_tiny_output_limits(self):
        for limit in (1, 2, 7, 8, 12, 14):
            result = Shell(self.cwd, self.scratch, max_bytes=limit).run(r"printf 'X\xff\xff\xff\xffY'")
            self.assertLessEqual(len(result["output"].encode()), limit)
            self.assertEqual(Path(result["full_output_path"]).read_bytes(), b"X" + b"\xff" * 4 + b"Y")

    def test_timeout_kills_pipeline(self):
        shell = Shell(self.cwd, self.scratch, timeout=0.2)
        result = shell.run("printf started; sleep 20 | cat")
        self.assertEqual(result, {"exit_code": 124, "output": "started", "timed_out": True})
        self.assertEqual(list(self.scratch.iterdir()), [])

    def test_interrupt_kills_group_and_removes_log(self):
        wait = subprocess.Popen.wait
        def interrupted(proc, timeout=None):
            if timeout is not None:
                raise KeyboardInterrupt
            return wait(proc)

        with patch.object(subprocess.Popen, "wait", autospec=True, side_effect=interrupted) as mocked:
            with self.assertRaises(KeyboardInterrupt):
                self.shell.run("sleep 20")
            code = mocked.call_args.args[0].returncode
            if os.name == "nt":
                self.assertTrue(code)
            else:
                self.assertEqual(code, -signal.SIGKILL)
        self.assertEqual(list(self.scratch.iterdir()), [])
