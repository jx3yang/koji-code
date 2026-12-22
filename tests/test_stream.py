from http.client import HTTPResponse
import io
import json
import unittest
from unittest.mock import Mock, patch

from koji.api import ApiError, Responses


def event(kind, **fields):
    return b'data: ' + json.dumps(dict(type=kind, **fields)).encode() + b'\n\n'


DELTA = 'response.output_text.delta'
FINAL = {'status': 'completed', 'usage': {'output_tokens': 12}, 'output': [
    {'type': 'reasoning', 'encrypted_content': 'opaque'},
    {'type': 'message', 'phase': 'commentary',
     'content': [{'type': 'output_text', 'text': 'canonical'}]},
    {'type': 'function_call', 'status': 'completed', 'name': 'bash',
     'call_id': 'a', 'arguments': '{"command":"pwd"}'},
]}
COMPLETE = event('response.completed', response=FINAL)


class StreamTests(unittest.TestCase):
    def setUp(self):
        patcher = patch('koji.api.HTTPSConnection')
        self.connect = patcher.start()
        self.addCleanup(patcher.stop)
        self.connection = self.connect.return_value
        self.client = Responses('dummy-key')
        self.seen = []

    def respond(self, body, status=200):
        stream = io.BytesIO(body)
        stream.status = status
        self.connection.getresponse.return_value = stream
        return stream

    def create(self):
        return self.client.create('policy', [], [], effort='high', on_text=self.seen.append)

    def test_incremental_preview_and_independent_canonical_result(self):
        first = (': heartbeat\r\nid: 4\r\nevent: response.output_text.delta\r\n'
                 'data: {"type":"response.output_text.delta",\r\n'
                 'data:"delta":"初"}\r\n\r\n').encode()
        rest = (event('response.function_call_arguments.delta', delta='not a command') +
                event('response.reasoning_text.delta', delta='not visible') +
                event(DELTA, delta='!') + event('response.output_text.done', text='初!'))
        stream = self.respond(first + rest + COMPLETE)
        positions = []

        def preview(text):
            positions.append(stream.tell())
            self.seen.append(text)

        answer = self.client.create('policy', [], [], effort='high', on_text=preview)
        self.assertEqual(self.seen, ['初', '!'])
        self.assertEqual(positions[0], len(first))  # no waiting for the second event
        self.assertEqual(answer, FINAL)
        body = json.loads(self.connection.request.call_args.args[2])
        self.assertNotIn('instructions', body)
        self.assertEqual(body['input'], [{'role': 'developer', 'content': 'policy'}])
        self.assertIs(body['stream'], True)
        self.assertEqual(body['text'], {'verbosity': 'low'})
        self.assertEqual(body['reasoning'], {'effort': 'high'})
        self.assertFalse(body['store'])
        self.assertTrue(stream.closed)

    def test_chunked_http_can_split_utf8_and_frame_boundaries(self):
        payload = 'data: {"type":"response.output_text.delta","delta":"初"}\n\n'.encode() + COMPLETE
        # Exercise http.client's actual chunked reader, with a byte per chunk.
        wire = (b'HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n' +
                b''.join(b'1\r\n%c\r\n' % byte for byte in payload) + b'0\r\n\r\n')
        sock = Mock()
        sock.makefile.return_value = io.BufferedReader(io.BytesIO(wire))
        response = HTTPResponse(sock)
        response.begin()
        self.connection.getresponse.return_value = response
        self.assertEqual(self.create(), FINAL)
        self.assertEqual(self.seen, ['初'])

    def test_early_eof_never_yields_partial_result(self):
        for tail in (b'', b'data: [DONE]\n\n', COMPLETE[:-1], COMPLETE[:30],
                     event('response.output_item.done', item=FINAL['output'][-1])):
            with self.subTest(tail=tail):
                self.seen.clear()
                stream = self.respond(event(DELTA, delta='preview') + tail)
                with self.assertRaises(ApiError):
                    self.create()
                self.assertEqual(self.seen, ['preview'])
                self.assertTrue(stream.closed)

    def test_bad_event_fails_even_if_followed_by_completion(self):
        for frame in [b'data: sensitive\n\n', b'data: \xff\n\n', b'data: {}\n\n',
                      b'data: null\n\n', b'event: error\n' + event(DELTA, delta='hidden'),
                      b'event: error\nevent: response.output_text.delta\n' + event(DELTA, delta='hidden'),
                      b'data: {"type":"error","type":"response.created"}\n\n',
                      b'data: {"type":"response.created","response":NaN}\n\n',
                      event('response.failed '), event('response.incomplete\x00'),
                      event(' '), event('response.error'), event(DELTA, delta='\udc00'),
                      event(DELTA, delta=42), event(DELTA), event('response.completed'),
                      event('error', message='sensitive'), event('response.failed'),
                      event('response.incomplete'), event('response.cancelled')]:
            with self.subTest(frame=frame):
                self.seen.clear()
                self.respond(frame + COMPLETE)
                with self.assertRaises(ApiError) as error:
                    self.create()
                self.assertNotIn('sensitive', str(error.exception))
                self.assertEqual(self.seen, [])

    def test_invalid_completion_rejected_in_both_modes(self):
        for answer in (dict(FINAL, status='incomplete'), dict(FINAL, output=[None]),
                       dict(FINAL, error={'message': 'sensitive'}),
                       dict(FINAL, incomplete_details={'reason': 'max_output_tokens'}),
                       dict(FINAL, usage=[1]), dict(FINAL, usage={'input_tokens': 'oops'}),
                       dict(FINAL, usage={'output_tokens': -1}),
                       dict(FINAL, output=[{}]), dict(FINAL, output=[{'type': ' '}]),
                       dict(FINAL, output=[dict(FINAL['output'][-1], status='incomplete')]),
                       dict(FINAL, output=[dict(FINAL['output'][-1], status='failed')])):
            for streaming in (False, True):
                with self.subTest(answer=answer, streaming=streaming):
                    self.respond(event('response.completed', response=answer) if streaming
                                 else json.dumps(answer).encode())
                    with self.assertRaises(ApiError):
                        self.client.create('', [], [], on_text=self.seen.append if streaming else None)

    def test_ambiguous_json_cannot_override_failure(self):
        for prefix in (b'"status":"failed",', b'"unused":NaN,'):
            with self.subTest(prefix=prefix):
                self.respond(b'{' + prefix + json.dumps(FINAL).encode()[1:])
                with self.assertRaises(ApiError):
                    self.client.create('', [], [])

    def test_disconnect_after_preview_closes_connection_without_retry(self):
        class Broken(io.BytesIO):
            status = 200

            def __iter__(self):
                yield from event(DELTA, delta='visible').splitlines(keepends=True)
                raise ConnectionResetError('sensitive')

        stream = Broken()
        self.connection.getresponse.return_value = stream
        with self.assertRaises(ApiError) as exc:
            self.create()
        self.assertNotIn('sensitive', str(exc.exception))
        self.assertEqual(self.seen, ['visible'])
        self.assertTrue(stream.closed)
        self.connection.request.assert_called_once()
        self.connection.close.assert_called_once()

    def test_no_text_and_no_cross_request_state(self):
        self.respond(COMPLETE)
        self.assertEqual(self.create(), FINAL)
        self.assertEqual(self.seen, [])
        self.respond(json.dumps(FINAL).encode())
        self.assertEqual(self.client.create('', [], [], on_text=None), FINAL)
        self.assertIs(json.loads(self.connection.request.call_args.args[2])['stream'], False)

    def test_key_guard_and_http_error(self):
        with self.assertRaises(ApiError):
            self.client.create('dummy-key', [], [], on_text=self.seen.append)
        self.connect.assert_not_called()
        self.respond(event(DELTA, delta='sensitive'), 429)
        with self.assertRaisesRegex(ApiError, 'HTTP 429') as error:
            self.create()
        self.assertNotIn('sensitive', str(error.exception))
        self.assertEqual(self.seen, [])
        self.connection.request.assert_called_once()
        self.connection.close.assert_called_once()
