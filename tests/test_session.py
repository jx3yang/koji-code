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
from koji.storage import read_private
from tests.test_agent import call, delegate, message, response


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

    def test_list_and_resume_older_id_without_crossing_histories(self):
        rc, _, first = self.cli(['run', 'older private prompt'], [response(message('first'))])
        self.assertEqual(rc, 0)
        older, = self.root.rglob('*.json')
        self.assertIn('Session ID: ' + older.stem, first)
        self.assertIn('./koji-code resume ' + older.stem, first)
        os.utime(older, (10, 10))
        self.cli(['run', 'newer prompt'], [response(message('second'))])
        newer, = [p for p in self.root.rglob('*.json') if p != older]
        with patch('koji.cli.load_key', side_effect=AssertionError):
            rc, _, listing = self.cli(['sessions'], [])
        self.assertEqual(rc, 0)
        self.assertEqual([line.split()[0] for line in listing.splitlines()], [newer.stem, older.stem])
        self.assertNotIn('prompt', listing)
        rc, api, log = self.cli(['resume', older.stem], [response(message('continued'))],
                                '/session\nfollow up\n/exit\n')
        self.assertEqual(rc, 0)
        self.assertEqual(log.count('Session ID: ' + older.stem), 2)
        self.assertEqual(api.create.call_args.args[1][0]['content'], 'older private prompt')
        self.assertIn('follow up', read_private(older))
        self.assertNotIn('follow up', read_private(newer))
        self.assertEqual(Session(Path.cwd(), 'fake', resume=True).id, older.stem)

    def test_resume_command_is_last_on_exit_eof_and_interrupt(self):
        self.cli(['run', 'hello'], [response(message('done'))])
        saved, = self.root.rglob('*.json')
        for action, expected in [('/exit', 0), (EOFError(), 0), (KeyboardInterrupt(), 130)]:
            with self.subTest(action=action), patch('koji.cli.Editor.read', side_effect=[action]):
                rc, _, log = self.cli(['resume', saved.stem], [])
                self.assertEqual(rc, expected)
                self.assertEqual(log.splitlines()[-1], 'Resume: ./koji-code resume ' + saved.stem)
                self.assertEqual(log.count('./koji-code resume'), 1)

    def test_unknown_id_never_falls_back_to_latest(self):
        self.cli(['run', 'first'], [response(message('answer'))])
        saved, = self.root.rglob('*.json')
        for invalid in ('../' + saved.stem, saved.name, '', 'f' * 32):
            rc, api, _ = self.cli(['resume', invalid], [])
            self.assertEqual(rc, 1)
            api.create.assert_not_called()
        with self.assertRaises(AgentError):
            Session(self.root, 'example', session_id=saved.stem)
        if os.name == "nt":
            saved.write_bytes(b"invalid")
            self.assertEqual(self.cli(['resume', saved.stem], [])[0], 1)
            return
        saved.chmod(0o644)
        rc, _, log = self.cli(['resume', saved.stem], [])
        self.assertEqual(rc, 1)
        self.assertIn('non-private', log)

    def test_clear_allocates_a_new_id(self):
        rc, _, log = self.cli([], [response(message('done')), response(message('new'))],
                              'first\n/clear\nsecond\n/exit\n')
        self.assertEqual(rc, 0)
        first, second = [line.split()[-1] for line in log.splitlines() if line.startswith('Session ID:')]
        self.assertNotEqual(first, second)
        saved, = self.root.rglob('*.json')
        self.assertEqual(saved.stem, second)

    def test_restart_preserves_completed_actions(self):
        marker = self.root / "marker"
        rc, _, log = self.cli(["run", "--max-turns", "2", "do something"], [
            response(call(f'echo once >> "{marker}"')),
            response(call(f'echo twice >> "{marker}"', "b")),
        ])
        self.assertEqual(rc, 2)
        self.assertIn("checkpoint saved", log.lower())
        path, = self.root.rglob("*.json")
        if os.name != "nt":
            self.assertEqual(path.stat().st_mode & 0o777, 0o600)
        self.assertNotIn("dummy-private-example", read_private(path))
        self.assertEqual(json.loads(read_private(path))["status"], "paused")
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

    def test_cook_interactive_limit_across_phases(self):
        replies = [response(message(t)) for t in ("baseline", "experiment", "measured")]
        rc, api, log = self.cli(["--max-turns", "1"], replies,
                                "/cook improve this\n/continue\n/continue\n/exit\n")
        self.assertEqual(rc, 0)
        self.assertEqual(log.count("Checkpoint saved"), 2)
        self.assertEqual(api.create.call_count, 3)
        # The final request sees only completed earlier passes, not its own response.
        self.assertEqual(api.create.call_args.args[1][1::2], [r["output"][0] for r in replies[:-1]])
        path, = self.root.rglob("*.json")
        self.assertEqual(json.loads(read_private(path))["history"][1::2], [r["output"][0] for r in replies])
        self.assertIn("measured", log)

    def test_restore_legacy_swarm_workflow(self):
        session = Session(Path.cwd(), "fake")
        agent = Mock(history=[], usage={}, workflow={"mode": "swarm", "task": "inspect", "steps": {}})
        session.save(agent, "working", ask=False)
        session.restore(agent)
        self.assertEqual(agent.workflow["mode"], "zerg")

    def test_zerg_budget_and_restore_partial_batch(self):
        from tests.test_modes import node
        plan = [node("first"), node("second"), node("join", [0, 1])]
        rc, api, _ = self.cli(["zerg", "--max-turns", "2", "task"], [
            response(message(json.dumps(plan))), response(message("PASS\nfirst result"))])
        self.assertEqual(rc, 2)
        self.assertEqual(api.create.call_count, 2)
        with patch("koji.cli.Shell.run") as run:
            rc, api, _ = self.cli(["resume", "--max-turns", "1"], [response(call("never"))], "/exit\n")
            self.assertEqual(rc, 0)
            run.assert_not_called()
            self.assertIn("node: second", api.create.call_args.args[1][0]["content"])
        rc, api, log = self.cli(["resume"], [response(message(t)) for t in
                               ("PASS\nsecond result", "PASS\njoined", "verified")], "/exit\n")
        self.assertEqual(rc, 0)
        self.assertEqual(api.create.call_count, 3)
        self.assertIn("before execution", api.create.call_args_list[0].args[1][2]["output"])
        combined = api.create.call_args_list[1].args[1][0]["content"]
        self.assertIn("first result", combined)
        self.assertIn("second result", combined)
        self.assertIn("60 in", log)
        self.assertIn("verified", log)
        path, = self.root.rglob("*.json")
        self.assertIsNone(json.loads(read_private(path))["workflow"])

    def test_zerg_interrupted_worker_restores_approval_and_call_id(self):
        from tests.test_modes import node
        plan = [node("modify", kind="edit")]
        with patch("koji.cli.Shell.run", side_effect=KeyboardInterrupt):
            rc, _, _ = self.cli([], [response(message(json.dumps(plan))), response(call("true", "edit"))],
                                "/zerg change\n")
        self.assertEqual(rc, 130)
        rc, api, log = self.cli(["resume"], [response(message("FAIL\nuncertain")),
                                            response(message("not verified"))], "/exit\n")
        self.assertEqual(rc, 0)
        self.assertIn("ask before Bash", log)
        result = api.create.call_args_list[0].args[1][2]
        self.assertEqual(result["call_id"], "edit")
        self.assertIn("Outcome unknown", result["output"])

    def test_native_agent_fresh_history_private_scratch_and_report(self):
        task = 'Inspect $(echo literal); do not edit'
        command = 'echo "$KOJI_TMP"'
        rc, api, _ = self.cli(["run", "prior conversation"], [
            response(call(command, "before")), response(delegate("agent", task, "outer", tier="tiny")),
            response(call(command, "inner")), response(message("first report")),
            response(delegate("agent", "second investigation", "again")),
            response(message("second report")), response(message("done"))])
        self.assertEqual(rc, 0)
        requests = api.create.call_args_list
        for index, goal in [(2, task), (5, "second investigation")]:
            self.assertEqual(requests[index].args[1], [{"role": "user", "content": goal}])
            self.assertEqual([t["name"] for t in requests[index].args[2]], ["bash"])
        for index in (2, 3):
            self.assertEqual(requests[index].kwargs, dict(model="gpt-5-nano", effort="low"))
        self.assertEqual(requests[5].kwargs, dict(model=None, effort="medium"))
        outer = requests[4].args[1]
        self.assertNotEqual(json.loads(outer[2]["output"])["output"],
                            json.loads(requests[3].args[1][2]["output"])["output"])
        self.assertEqual(outer[-1]["call_id"], "outer")
        self.assertEqual(json.loads(outer[-1]["output"]), {"mode": "agent", "output": "first report"})
        self.assertNotIn("inner", [item.get("call_id") for item in outer])

    def test_explicit_agent_tier_without_classifier(self):
        rc, api, log = self.cli(["agent", "--tier", "tiny", "find tests"], [response(message("found"))])
        self.assertEqual(rc, 0)
        self.assertEqual(api.create.call_count, 1)
        self.assertEqual(api.create.call_args.kwargs, dict(model="gpt-5-nano", effort="low"))
        self.assertIn("gpt-5-nano/low", log)

    def test_explicit_agent_is_fresh_and_keeps_report_for_followup(self):
        rc, api, log = self.cli(["--no-auto"], [response(message("prior answer")),
                              response(message("report")), response(message("done"))],
                              "first\n/agent --tier small inspect\nfollow up\n/exit\n")
        self.assertEqual(rc, 0)
        self.assertEqual(api.create.call_args_list[1].args[1], [{"role": "user", "content": "inspect"}])
        self.assertEqual(api.create.call_args_list[1].kwargs, dict(model="gpt-5-mini", effort="low"))
        self.assertEqual(api.create.call_args.args[1][-2], {"role": "assistant", "content": "report"})
        self.assertIn("report", log)

    def test_resume_delegated_agent_retains_only_its_own_work(self):
        rc, _, _ = self.cli(["run", "--max-turns", "2", "private parent context"], [
            response(delegate("agent", "inspect", "parent", tier="small")), response(call("true", "child"))])
        self.assertEqual(rc, 2)
        rc, api, _ = self.cli(["resume"], [response(message("report")), response(message("done"))], "/exit\n")
        self.assertEqual(rc, 0)
        child = api.create.call_args_list[0].args[1]
        self.assertEqual(api.create.call_args_list[0].kwargs, dict(model="gpt-5-mini", effort="low"))
        self.assertEqual(child[0]["content"], "inspect")
        self.assertEqual(child[2]["call_id"], "child")
        self.assertNotIn("private parent context", str(child))
        self.assertEqual(api.create.call_args.args[1][2]["call_id"], "parent")

    def test_legacy_commands_cannot_dispatch_or_reach_bash(self):
        with patch("koji.cli.Shell.run") as run:
            rc, api, _ = self.cli(["run", "task"], [response(call("koji:zerg inspect; echo bad")),
                                                   response(message("done"))])
            self.assertEqual(rc, 0)
            self.assertIn("disabled", api.create.call_args.args[1][2]["output"])
            run.assert_not_called()

    def test_bash_zerg_cook_bash_in_one_conversation(self):
        from tests.test_modes import node
        replies = [response(call("echo context", "a")),
                   response(delegate("zerg", "inspect parser.py", "b")),
                   response(message(json.dumps([node("inspect parser.py")]))),
                   response(message("PASS\nparser.py:1")), response(message("reviewed")),
                   response(delegate("cook", "optimize the parser", "c")),
                   response(message("baseline")), response(message("trial")), response(message("measured")),
                   response(call("echo verify", "d")), response(message("integrated"))]
        rc, api, log = self.cli([], replies, "Review parser.py and optimize it\n/exit\n")
        self.assertEqual(rc, 0)
        self.assertEqual(api.create.call_count, 11)
        requests = api.create.call_args_list
        plan = requests[2].args[1]
        self.assertEqual(plan[0]["content"], "Review parser.py and optimize it")
        self.assertIn("context", plan[2]["output"])
        self.assertIn("inspect parser.py", plan[3]["content"])
        for index in (3, 4):  # Both the worker and integration check start fresh.
            self.assertEqual(len(requests[index].args[1]), 1)
            self.assertNotIn("Review parser.py and optimize it", str(requests[index].args[1]))
        self.assertIn("reviewed", requests[6].args[1][4]["output"])
        for i, request in enumerate(requests):
            names = ["bash", "agent", "zerg", "cook"] if i in (0, 1, 5, 9, 10) else ["bash"]
            self.assertEqual([tool["name"] for tool in request.args[2]], names)
            self.assertNotIn("koji:", request.args[0])
        history = requests[-1].args[1]
        results = [x for x in history if x.get("type") == "function_call_output"]
        self.assertEqual([r["call_id"] for r in results], list("abcd"))
        self.assertIn("measured", results[2]["output"])
        self.assertNotIn("baseline", log)
        self.assertIn("integrated", log)
        self.assertIn("110 in", log)

    def test_resume_inside_delegated_cook_then_return_to_parent(self):
        rc, api, _ = self.cli(["run", "--max-turns", "2", "Cook this"],
                              [response(delegate("cook", "optimize", "outer")), response(message("baseline"))])
        self.assertEqual(rc, 2)
        self.assertEqual(api.create.call_count, 2)
        rc, api, log = self.cli(["resume"], [response(message(t)) for t in
                                 ("trial", "measured", "finished")], "/exit\n")
        self.assertEqual(rc, 0)
        self.assertEqual(api.create.call_count, 3)
        history = api.create.call_args.args[1]
        self.assertEqual(history[2]["call_id"], "outer")
        self.assertIn("measured", history[2]["output"])
        self.assertIn("finished", log)
        self.assertIn("50 in", log)

    def test_disabled_and_text_mentions_never_dispatch(self):
        with patch("koji.cli.Shell.run") as run:
            rc, api, log = self.cli(["--no-auto", "run", "Explain zerg"],
                                    [response(delegate("zerg", "inspect")), response(message("KOJI:zerg"))])
            self.assertEqual(rc, 0)
            self.assertEqual([t["name"] for t in api.create.call_args.args[2]], ["bash"])
            self.assertIn("disabled", api.create.call_args.args[1][2]["output"])
            run.assert_not_called()
        rc, api, log = self.cli(["run", "quote the marker"], [response(message("KOJI:zerg"))])
        self.assertEqual(rc, 0)
        self.assertIn("KOJI:zerg", log)
        self.assertEqual(api.create.call_count, 1)

    def test_interrupted_delegated_command_closes_inner_then_outer_call(self):
        with patch("koji.cli.Shell.run", side_effect=KeyboardInterrupt):
            rc, _, _ = self.cli(["run", "test"], [response(delegate("cook", "improve", "parent")),
                                                  response(call("true", "child"))])
        self.assertEqual(rc, 130)
        rc, api, log = self.cli(["resume"], [response(message(t)) for t in
                                ("baseline", "experiment", "checked", "done")], "/exit\n")
        self.assertEqual(rc, 0)
        self.assertIn("ask before Bash", log)
        child = api.create.call_args_list[0].args[1][3]
        self.assertEqual(child["call_id"], "child")
        self.assertIn("Outcome unknown", child["output"])
        outer = api.create.call_args.args[1][2]
        self.assertEqual(outer["call_id"], "parent")
        self.assertIn("checked", outer["output"])

    def test_connection_loss_waits_for_explicit_continuation(self):
        from koji.api import ConnectionLost
        rc, api, log = self.cli([], [ConnectionLost('Disconnected'), response(message('done'))],
                                'start\n/usage\n/continue\n/exit\n')
        self.assertEqual(rc, 0)
        self.assertIn('Disconnected', log)
        self.assertIn('Checkpoint saved', log)
        self.assertEqual(api.create.call_count, 2)
        self.assertEqual(api.create.call_args.args[1], [{'role': 'user', 'content': 'start'}])
