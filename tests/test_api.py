import io
import json
import unittest
from unittest.mock import patch

from koji.api import ApiError, Responses


class ResponsesTests(unittest.TestCase):
    def setUp(self):
        connection = patch("koji.api.HTTPSConnection")
        self.connect = connection.start()
        self.addCleanup(connection.stop)
        self.client = Responses("test-key")

    def respond(self, status, body):
        response = io.BytesIO(body)
        response.status = status
        self.connect.return_value.getresponse.return_value = response

    def test_stateless_replay(self):
        answer = {"status": "completed", "output": [
            {"type": "reasoning", "encrypted_content": "opaque"},
            {"type": "message", "phase": "commentary"},
            {"type": "function_call", "name": "bash", "call_id": "call_1"},
        ]}
        self.respond(200, json.dumps(answer).encode())
        items = [{"role": "user", "content": "task"}]
        tools = [{"type": "function", "name": "bash"}]
        self.assertEqual(self.client.create("policy", items, tools), answer)
        self.connect.assert_called_once_with("api.openai.com", timeout=600)
        method, path, body, headers = self.connect.return_value.request.call_args.args
        self.assertEqual((method, path), ("POST", "/v1/responses"))
        self.assertEqual(headers["Authorization"], "Bearer test-key")
        self.assertEqual(json.loads(body), {
            "model": "gpt-6.3-astra",
            "text": {"verbosity": "low"},
            "input": [{"role": "developer", "content": "policy"}, *items],
            "tools": tools, "store": False,
            "include": ["reasoning.encrypted_content"],
            "stream": False, "parallel_tool_calls": False,
        })
        self.assertNotIn(b"test-key", body)

    def test_per_request_model_and_effort(self):
        self.respond(200, b'{"status":"completed","output":[]}')
        self.client.create("", [], [], model="gpt-5-mini", effort="low")
        body = json.loads(self.connect.return_value.request.call_args.args[2])
        self.assertEqual(body["model"], "gpt-5-mini")
        self.assertEqual(body["reasoning"], {"effort": "low"})
        self.assertEqual(self.client.model, "gpt-6.3-astra")

    def test_http_error_no_redirect_or_retry(self):
        self.respond(307, b"secret")
        with self.assertRaisesRegex(ApiError, "HTTP 307") as error:
            self.client.create("secret", [], [])
        self.assertNotIn("secret", str(error.exception))
        self.connect.return_value.request.assert_called_once()
        self.connect.return_value.close.assert_called_once()

    def test_transport_failure(self):
        self.connect.return_value.request.side_effect = TimeoutError("test-key")
        with self.assertRaises(ApiError) as error:
            self.client.create("", [], [])
        self.assertNotIn("test-key", str(error.exception))
        self.connect.return_value.request.assert_called_once()

    def test_unusable_responses(self):
        for raw in [b"secret", b"null", b'{"status":"completed","output":[null]}',
                    b'{"status":"incomplete","output":[{"type":"function_call"}]}']:
            with self.subTest(raw=raw):
                self.respond(200, raw)
                with self.assertRaises(ApiError):
                    self.client.create("", [], [])

    def test_bad_credentials(self):
        for key in ["", "   ", "test-key\r\nx-test: yes"]:
            with self.assertRaises(ApiError):
                Responses(key)
        self.connect.assert_not_called()
