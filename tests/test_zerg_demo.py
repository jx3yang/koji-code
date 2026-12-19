import subprocess
import sys
import unittest
from pathlib import Path


class ZergDemoTests(unittest.TestCase):
    def mission(self, minerals):
        return subprocess.run(
            [sys.executable, "-B", "-m", "examples.zerg", "--minerals", str(minerals)],
            cwd=Path(__file__).resolve().parents[1], env={}, check=True, text=True,
            stdout=subprocess.PIPE, stderr=subprocess.STDOUT, timeout=10,
        ).stdout

    def test_exact_cost(self):
        log = self.mission(300)
        self.assertIn("4/4 passed", log)
        self.assertIn("Two Hatcheries online. 0 minerals left.", log)

    def test_shortfall_blocks_expansion(self):
        log = self.mission(299)
        self.assertIn("Mine 1 more.", log)
        for role in ("Drone", "Overseer"):
            self.assertNotIn(f"starting · {role}", log)
            self.assertIn(f"{role}: BLOCKED", log)
