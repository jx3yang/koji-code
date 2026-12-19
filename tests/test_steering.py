"""Steering at request, command and workflow boundaries, without network access."""
import io
import os
from pathlib import Path
import tempfile
import unittest
from unittest.mock import Mock, patch

from koji.agent import Agent, TurnLimit
from koji.composer import Composer
from koji.modes import cook, swarm
from koji.session import Session
from koji.terminal import answer
from tests.test_agent import call, delegate, message, response


class SteeringTests(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.enterContext(patch.dict(os.environ, XDG_STATE_HOME=tmp.name))
        self.session = Session(self.root, 'private-example')
        self.agent = Agent(Mock(), Mock(), Mock(return_value=True), Mock())
        self.agent.checkpoint = lambda status: self.session.save(self.agent, status)
        self.agent.shell.scratch = self.root
        self.agent.shell.cwd = self.root
        self.agent.shell.timeout = 10
        self.agent.shell.max_bytes = 1000
        self.agent.composer = Composer()
        self.agent.api.create.side_effect = self.reply
        self.requests = []

    def reply(self, instructions, items, tools, **options):
        self.requests.append(items.copy())
        if len(self.requests) == 1:
            options['on_text']('provisional')
            self.agent.composer._feed(b'change plans\rno edits\r')
            return response(message('obsolete'), delegate('cook', 'wrong task'))
        return response(message('updated'))

    def test_stale_delegation_and_answer_discarded(self):
        self.agent.ask('start', modes={'cook': cook})
        self.agent.approve.assert_not_called()
        self.agent.emit.assert_called_once_with('updated')
        self.assertEqual([i['content'] for i in self.requests[1]], ['start', 'change plans', 'no edits'])
        self.assertEqual(self.agent.usage['input_tokens'], 20)

    def test_steering_survives_limit_and_restart(self):
        self.agent.max_turns = 1
        with self.assertRaises(TurnLimit):
            self.agent.ask('start')
        restored = Agent(Mock(), Mock(), Mock(), Mock())
        self.assertEqual(self.session.restore(restored), 'paused')
        self.assertEqual(restored.history[-1]['content'], 'no edits')
        self.assertEqual(len(self.requests), 1)

    def test_compact_command_only_appears_in_live_status(self):
        command = 'echo hi\x1b[2J\necho more'
        self.agent.activity.compact = True
        self.agent.shell.run.return_value = {'exit_code': 0, 'output': 'done'}
        self.agent.api.create.side_effect = [response(call(command)), response(message('ok'))]
        composer = self.agent.composer
        with patch.object(composer, 'progress', wraps=composer.progress) as progress, \
                patch('sys.stderr', new_callable=io.StringIO) as output:
            self.agent.ask('start')
            self.agent.activity.flush()
        progress.assert_any_call(r'Running $ echo hi\x1b[2J …')
        self.agent.shell.run.assert_called_once_with(command)
        self.assertNotIn('echo', output.getvalue())
        self.assertIn('Ran 1 command', output.getvalue())

    def test_during_bash_preserves_result_once(self):
        def command(cmd):
            self.agent.composer._feed(b'now just explain\r')
            return {'exit_code': 0, 'output': 'done'}
        self.agent.shell.run.side_effect = command
        self.agent.api.create.side_effect = [response(call('make')), response(message('explanation'))]
        self.agent.ask('start')
        self.agent.shell.run.assert_called_once_with('make')
        self.assertEqual(self.agent.history[2]['call_id'], 'a')
        self.assertIn('done', self.agent.history[2]['output'])
        self.assertEqual(self.agent.history[3]['content'], 'now just explain')

    def test_during_delegation_closes_outer_call(self):
        def responses(*args, **kwargs):
            yield response(delegate('cook', 'test'))
            self.agent.composer._feed(b'new direction\r')
            yield response(call('stale work', 'b'))
            yield response(message('ok'))
        self.agent.api.create.side_effect = responses()
        self.agent.ask('start', modes={'cook': cook})
        self.assertIsNone(self.agent.workflow)
        self.assertEqual(self.agent.history[2]['call_id'], 'a')
        self.assertEqual(self.agent.history[3]['content'], 'new direction')
        self.agent.shell.run.assert_not_called()

    def test_swarm_discards_entire_parallel_round(self):
        plan = '[{"kind":"read","task":"one","tier":"small","needs":[]},' \
               '{"kind":"read","task":"two","tier":"small","needs":[]}]'
        def reply(_, history, tools, **options):
            if 'on_text' in options:
                return response(message('redirected'))
            if 'Only perform' in history[-1]['content']:
                if 'node: one' in history[-1]['content']:
                    self.agent.composer._feed(b'stop workers\r')
                return response(call('stale'))
            return response(message(plan))
        self.agent.api.create.side_effect = reply
        self.agent.max_turns = 4
        self.assertEqual(self.agent.ask('review', explicit=swarm), 'redirected')
        self.assertEqual(self.agent.remaining, 0)
        self.agent.approve.assert_not_called()
        self.assertEqual(self.agent.history[-2]['content'], 'stop workers')

    def test_interrupted_approval_is_not_an_unknown_execution(self):
        self.agent.api.create.side_effect = [response(call('example'))]
        self.agent.approve.side_effect = KeyboardInterrupt
        with self.assertRaises(KeyboardInterrupt):
            self.agent.ask('start')
        self.assertEqual(self.session.restore(self.agent), 'proposed')
        self.assertIn('No command ran', self.agent.history[-1]['output'])

    def test_tty_markdown_and_plain_pipes(self):
        for tty, term in [(False, 'xterm'), (True, 'dumb'), (True, 'xterm')]:
            out = io.StringIO()
            out.isatty = lambda: tty
            with patch('sys.stdout', out), patch.dict(os.environ, TERM=term, NO_COLOR='1'):
                answer('# **Title**\n\x1b[2J')
            self.assertNotIn('\x1b', out.getvalue())
            if tty and term != 'dumb':
                self.assertIn('Title\n═════', out.getvalue())
            else:
                self.assertEqual(out.getvalue(), '# **Title**\n\\x1b[2J\n')

    def test_watchdog_preserves_command_and_discards_late_response(self):
        from threading import Event
        from koji.agent import Paused
        release, finished = Event(), Event()
        self.addCleanup(release.set)
        self.agent.shell.run.return_value = {'exit_code': 0, 'output': 'saved'}

        def reply(_, items, tools, *, on_text):
            if len(items) == 1:
                return response(call('make'))
            release.wait(3)
            on_text('obsolete')
            finished.set()
            return response(call('touch stale', 'b'))

        self.agent.api.create.side_effect = reply
        with patch('koji.agent.REQUEST_DEADLINE', .15), self.assertRaisesRegex(Paused, 'exceeded'):
            self.agent.ask('start')
        self.assertEqual(self.session.restore(self.agent), 'paused')
        self.assertIn('saved', self.agent.history[-1]['output'])
        self.agent.api.create.side_effect = [response(message('resumed'))]
        self.assertEqual(self.agent.ask(None), 'resumed')
        release.set()
        self.assertTrue(finished.wait(1))
        self.assertNotIn('obsolete', self.agent.composer._preview)
        self.agent.shell.run.assert_called_once_with('make')
        self.agent.emit.assert_called_once_with('resumed')

    def test_steering_shutdown_wakes_transport(self):
        from threading import Event
        from koji.api import Responses
        released = Event()
        self.addCleanup(released.set)
        self.agent.api = Responses('offline-example')
        self.agent.max_turns = 1
        def stalled():
            self.agent.composer._feed(b'corrected\r')
            released.wait(3)
            raise OSError()
        with patch('koji.api.HTTPSConnection') as connect:
            conn = connect.return_value
            conn.getresponse.side_effect = stalled
            conn.sock.shutdown.side_effect = lambda how: released.set()
            with self.assertRaises(TurnLimit):
                self.agent.ask('begin')
            conn.sock.shutdown.assert_called_once()
        self.assertEqual(self.agent.history[-1]['content'], 'corrected')
