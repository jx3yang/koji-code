import os
from pathlib import Path
import tempfile
import unittest
from unittest.mock import patch

from koji.credentials import load_key, save_key, location


class KeyTest(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        env = patch.dict(os.environ, USERPROFILE=tmp.name, HOME=tmp.name, OPENAI_API_KEY="")
        env.start()
        self.addCleanup(env.stop)

    @patch("builtins.print")
    @patch("getpass.getpass", return_value="example-credential")
    def test_setup(self, getpass, output):
        with self.assertRaises(ValueError):
            load_key()
        save_key()
        self.assertNotIn("example-credential", str(output.call_args_list))
        self.assertEqual(load_key(), "example-credential")
        if os.name == "nt":
            self.assertNotIn(b"example-credential", location().read_bytes())
            location().write_bytes(b"invalid")
            with self.assertRaises(OSError):
                load_key()
            return
        self.assertEqual(location().stat().st_mode & 0o777, 0o600)
        self.assertEqual(location().parent.stat().st_mode & 0o777, 0o700)
        location().chmod(0o644)
        with self.assertRaises(ValueError):
            load_key()
        os.environ["OPENAI_API_KEY"] = "override"
        self.assertEqual(load_key(), "override")

    @unittest.skipIf(os.name == "nt", "POSIX symlink")
    def test_no_symlink(self):
        location().parent.mkdir(parents=True)
        location().symlink_to(Path.home() / "other")
        with self.assertRaises(OSError):
            load_key()
