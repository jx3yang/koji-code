import json
from pathlib import Path
import tempfile
import threading
import unittest
from unittest.mock import Mock, patch

from koji.agent import Agent, AgentError, BASH
from koji.modes import cook, parse_plan, zerg
from koji.shell import Shell
from tests.test_agent import call, delegate, message, response


def node(task, needs=(), kind="read", tier="small"):
    return dict(task=task, needs=needs, kind=kind, tier=tier)


class ModeTests(unittest.TestCase):
    def setUp(self):
        folder = tempfile.TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        cwd = Path(folder.name)
        self.api = Mock(model="default")
        self.output = []
        self.agent = Agent(self.api, Shell(cwd, cwd / "scratch"), Mock(return_value=True), self.output.append)

    def test_cook_shared_context_and_effort(self):
        self.api.create.side_effect = [response(message(t)) for t in ("baseline", "trial", "result")]
        cook(self.agent, "Target 5x")
        self.assertEqual(self.agent.usage["input_tokens"], 30)
        self.assertEqual(self.agent.history[1::2], [message(t) for t in ("baseline", "trial", "result")])
        self.assertIn("Target 5x", self.agent.history[0]["content"])
        for request in self.api.create.call_args_list:
            self.assertEqual(request.kwargs, {"effort": "high"})
            self.assertEqual(request.args[2], [BASH])

    def test_invalid_plans_rejected_before_work(self):
        for plan in ([], [node("a")] * 9, [node("a", [1]), node("b", [0])],
                     [node("a", [-1])], [node("a", kind="shell")], [node("a", tier="unknown")]):
            with self.assertRaises(AgentError):
                parse_plan(json.dumps(plan))

    def test_zerg_parallel_requests_serial_approval_and_failure_gate(self):
        plan = [node("lookup", tier="tiny"), node("inspect"), node("implement", [0, 1], "edit", "medium"),
                node("check", [2], "verify", "large"), node("publish", [3], "edit")]
        barrier = threading.Barrier(2, timeout=3)
        paths = []

        def create(instructions, history, tools, **options):
            self.assertEqual(tools, [BASH])
            prompt = history[0]["content"]
            if "Plan the user's task" in prompt:
                return response(message(json.dumps(plan)))
            if "read node:" in prompt:
                model = "gpt-5-nano" if "lookup" in prompt else "gpt-5-mini"
                self.assertEqual(options, dict(model=model, effort="low"))
                if len(history) == 1:
                    barrier.wait()
                    return response(call('echo "$KOJI_TMP"'))
                paths.append(json.loads(history[-1]["output"])["output"])
                return response(message("PASS\n" + ("one" if "lookup" in prompt else "two")))
            if "edit node:" in prompt:
                self.assertIn("implement", prompt)
                self.assertEqual(options, dict(model=None, effort="medium"))
                self.assertIn("one", prompt)
                self.assertIn("two", prompt)
                return response(message("PASS\nchanged"))
            if "verify node:" in prompt:
                self.assertEqual(options, dict(model=None, effort="high"))
                self.assertIn("changed", prompt)
                return response(message("FAIL\nregression"))
            self.assertIn("BLOCKED", prompt)
            self.assertIn("regression", prompt)
            return response(message("integration report"))

        self.api.create.side_effect = create
        self.agent.approve.side_effect = lambda cmd: threading.current_thread() is threading.main_thread()
        with patch("koji.modes.info") as info:
            zerg(self.agent, "test")
        log = "\n".join(call.args[0] for call in info.call_args_list)
        for label in ("Overmind · plan", "Overlord 0 · read", "Drone 2 · edit",
                      "Overseer 3 · verify · failed", "Cerebrate · integration review"):
            self.assertIn(label, log)
        self.assertNotIn("Drone 4", log)
        self.assertEqual(len(set(paths)), 2)
        self.assertEqual(self.agent.approve.call_count, 2)
        self.assertEqual(self.output[-1], "integration report")
        self.assertEqual(self.agent.usage, {"input_tokens": 80, "output_tokens": 16})

    def test_ungated_edits_and_ambiguous_edges_rejected(self):
        for plan in ([node("edit", kind="edit"), node("consume", [0])],
                     [node("check", kind="verify")],
                     [node("read"), node("check", [0, 0])],
                     [node("read"), node("check", [False])]):
            with self.assertRaises(AgentError):
                parse_plan(json.dumps(plan))

    def test_worker_errors_block_descendants_not_siblings(self):
        from koji.api import ApiError

        plan = [node("broken"), node("independent"), node("child", [0]),
                node("grandchild", [2]), node("other", [1])]
        for failure in (ApiError("transport failed"), response(call("true"), call("false", "b")),
                        response(message("PASS"))):
            def create(instructions, history, tools, **options):
                prompt = history[0]["content"]
                if "Plan the user's task" in prompt:
                    return response(message(json.dumps(plan)))
                if "node: broken" in prompt:
                    if isinstance(failure, Exception):
                        raise failure
                    return failure
                if "node: independent" in prompt or "node: other" in prompt:
                    return response(message("PASS\nchecked"))
                self.assertIn("Independently verify", prompt)
                self.assertEqual(prompt.count("BLOCKED"), 2)
                self.assertIn("FAIL", prompt)
                return response(message("partial report"))

            self.agent.history.clear()
            self.api.create.side_effect = create
            zerg(self.agent, "test")
            self.agent.approve.assert_not_called()
        self.assertEqual(self.output, ["partial report"] * 3)

    def test_cook_replays_real_measurements_for_final_review(self):
        sample = self.agent.shell.cwd / "sample"
        sample.write_bytes(b"aaaa")

        def review(instructions, history, tools, **options):
            self.assertIn("100x", history[0]["content"])
            self.assertIn("acceptance", history[0]["content"])
            self.assertIn("unmeasured", history[-1]["content"])
            sizes = [int(json.loads(item["output"])["output"]) for item in history
                     if item.get("type") == "function_call_output"]
            self.assertEqual(sizes, [4, 2])
            return response(message(f"{sizes[0] / sizes[1]:g}x smaller; target missed"))

        replies = iter([response(call("wc -c < sample")), response(message("baseline")),
                        response(call("printf aa > sample; wc -c < sample", "b")),
                        response(message("trial"))])
        self.api.create.side_effect = lambda *a, **kw: next(replies, None) or review(*a, **kw)
        cook(self.agent, "Reduce the size of sample")
        self.assertEqual(self.output[-1], "2x smaller; target missed")

    def test_denial_cannot_be_overridden_by_worker_pass(self):
        plan = [node("inspect"), node("change", [0], "edit")]
        self.agent.approve.return_value = False
        self.api.create.side_effect = [response(message(json.dumps(plan))), response(call("touch denied")),
                                       response(message("PASS\nignored")), response(message("blocked"))]
        zerg(self.agent, "test")
        self.assertFalse((self.agent.shell.cwd / "denied").exists())
        report = self.api.create.call_args.args[1][0]["content"]
        self.assertIn("Operator denied", report)
        self.assertIn("BLOCKED", report)

    def test_delegation_denial_and_protocol_failure_return_to_parent(self):
        self.agent.approve.side_effect = [False, True]
        self.api.create.side_effect = [response(delegate("cook", "try this")),
                                       response(delegate("zerg", "inspect", "b")),
                                       response(message("invalid plan")), response(message("handled"))]
        self.agent.ask("help", modes={"zerg": zerg, "cook": cook})
        self.assertEqual(self.output, ["handled"])
        self.assertIn("denied", self.agent.history[2]["output"])
        self.assertIn("Expected a JSON zerg plan", self.agent.history[4]["output"])
        self.assertIsNone(self.agent.workflow)

    def test_workers_cannot_delegate_and_reports_are_bounded(self):
        report = "result" * 100
        self.agent.shell.max_bytes = 64
        self.api.create.side_effect = [response(delegate("cook", "optimize")),
                                       response(delegate("zerg", "nested", "b")),
                                       response(message("baseline")), response(message("trial")),
                                       response(message(report)), response(message("done"))]
        self.agent.ask("help", modes={"zerg": zerg, "cook": cook})
        self.agent.approve.assert_called_once_with("optimize", mode="cook")
        self.assertIn("disabled", self.api.create.call_args_list[2].args[1][3]["output"])
        result = json.loads(self.agent.history[2]["output"])
        self.assertLessEqual(len(result["output"].encode()), 64)
        self.assertEqual(Path(result["full_output_path"]).read_text(), report)
