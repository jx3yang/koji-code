import io
import sys
import json
from pathlib import Path
import tempfile
import unittest
from unittest.mock import Mock, patch

from koji.agent import Agent, AgentError, request_config
from koji.api import ApiError, Responses
from koji.cli import MODES
from koji.shell import Shell


def call(command, cid="a"):
    return {"type": "function_call", "call_id": cid, "name": "bash",
            "arguments": json.dumps({"command": command})}


def delegate(name, task, cid="a", *, tier="medium"):
    args = {"task": task}
    if name == "agent":
        args["tier"] = tier
    return {"type": "function_call", "call_id": cid, "name": name,
            "arguments": json.dumps(args)}


def message(text):
    return {"type": "message", "phase": "final_answer",
            "content": [{"type": "output_text", "text": text}]}


def response(*items):
    return {"status": "completed", "output": list(items), "usage": {"input_tokens": 10, "output_tokens": 2}}


class AgentTests(unittest.TestCase):
    def setUp(self):
        folder = tempfile.TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        self.cwd = Path(folder.name)
        self.shell = Shell(self.cwd, self.cwd / "scratch")
        self.answers = []

    @patch("koji.api.HTTPSConnection")
    def test_make_tool_replay_and_deny(self, connection):
        reasoning = {"type": "reasoning", "encrypted_content": "opaque"}
        program = """cat > "$KOJI_TMP/double.py" <<'END'
print(21 * 2)
END"""
        turns = [
            response(reasoning, call(program)),
            response(call(f'"{Path(sys.executable).as_posix()}" "$KOJI_TMP/double.py"', "b")),
            response(call("touch denied", "c")),
            response(message("42")),
        ]
        replies = []
        for data in turns:
            reply = io.BytesIO(json.dumps(data).encode())
            reply.status = 200
            replies.append(reply)
        connection.return_value.getresponse.side_effect = replies
        agent = Agent(Responses("fake-credential"), self.shell, Mock(side_effect=[True, True, False]),
                      self.answers.append)
        agent.ask("Double 21", modes=MODES)
        requests = [json.loads(c.args[2]) for c in connection.return_value.request.call_args_list]
        self.assertEqual(len(requests), 4)
        policy, _ = request_config(MODES)
        for req in requests:
            self.assertNotIn("instructions", req)
            self.assertEqual(req["input"][0], {"role": "developer", "content": policy})
            self.assertEqual(req["input"][1:], agent.history[:len(req["input"]) - 1])
            self.assertEqual([t["name"] for t in req["tools"]], ["bash", "agent", "zerg", "cook"])
            self.assertFalse(req["parallel_tool_calls"])
            for t in req["tools"]:
                self.assertTrue(t["strict"])
                argument = "command" if t["name"] == "bash" else "task"
                props = t["parameters"]["properties"]
                self.assertEqual(props[argument], {"type": "string"})
                fields = [argument]
                if t["name"] == "agent":
                    fields.append("tier")
                    self.assertEqual(props["tier"]["enum"], ["tiny", "small", "medium", "large"])
                self.assertEqual(t["parameters"]["required"], fields)
                self.assertEqual(list(props), fields)
                self.assertFalse(t["parameters"]["additionalProperties"])
            self.assertEqual(req["model"], "gpt-6.3-astra")
            self.assertFalse(req["store"])
        self.assertEqual(agent.history[0], {"role": "user", "content": "Double 21"})
        self.assertEqual(requests[1]["input"][2], reasoning)
        results = [item for item in requests[-1]["input"] if item.get("type") == "function_call_output"]
        self.assertEqual([r["call_id"] for r in results], ["a", "b", "c"])
        self.assertEqual(json.loads(results[1]["output"])["output"].splitlines(), ["42"])
        self.assertIn("denied", results[2]["output"])
        self.assertFalse((self.cwd / "denied").exists())
        self.assertEqual(self.answers, ["42"])
        self.assertEqual(agent.usage, {"input_tokens": 40, "output_tokens": 8})

    def test_bad_native_calls_never_reach_approval(self):
        for args in ({"command": "ls"}, {"task": " ", "tier": "tiny"}, {"task": 42, "tier": "small"},
                     {"task": "a"}, {"task": "a", "tier": "small", "extra": 1},
                     {"task": "a", "tier": []}, {"task": "a", "tier": "unknown"}):
            api = Mock()
            api.create.return_value = response(dict(delegate("agent", "test"), arguments=json.dumps(args)))
            agent = Agent(api, self.shell, Mock(), self.answers.append, 2)
            with self.assertRaises(AgentError):
                agent.ask("test", modes=MODES)
            agent.approve.assert_not_called()
            self.assertEqual(api.create.call_count, 1)

    def test_bad_calls_and_turn_limit_never_execute(self):
        for result, limit in [(response(call("touch ran")), 1),
                              (response(call("touch ran"), call("ls", "b")), 2),
                              (response(dict(call("touch ran"), name="unknown")), 2),
                              (response(dict(call("touch ran"), arguments="invalid")), 2)]:
            api = Mock()
            api.create.return_value = result
            agent = Agent(api, self.shell, Mock(return_value=True), self.answers.append, limit)
            with self.assertRaises(AgentError):
                agent.ask("test")
            agent.approve.assert_not_called()
            self.assertFalse((self.cwd / "ran").exists())

    @patch("koji.api.HTTPSConnection")
    def test_secret_in_output_stops_replay(self, connection):
        with self.assertRaises(ApiError):
            Responses("private-example").create("", [{"output": "private-example"}], [])
        connection.assert_not_called()
