"""Offline Linux PTY tests. The child has a real controlling terminal."""
import io
import os
if os.name != "nt":
    import pty
import select
import subprocess
import sys
import time
import unittest
from unittest.mock import patch

from koji.composer import Composer, _fit, confirm
from koji.markdown import cells


SAMPLES = ('Z', '你', 'e\u0301', '👩🏾', '👩\u200d💻', '✈️', '🇯🇵', '1️⃣')


class ComposerTests(unittest.TestCase):
    def test_status_prompt_spacing(self):
        for height, gap in ((24, '\r\n'), (2, '')):
            composer = Composer()
            with patch('sys.stderr', new_callable=io.StringIO) as stream, \
                    patch.object(stream, 'fileno', return_value=2), \
                    patch('os.get_terminal_size', return_value=os.terminal_size((80, height))):
                composer._draw('Running', 1)
                self.assertIn('Running · 1s\r\n' + gap + 'koji › ', stream.getvalue())
                self.assertEqual(composer._erase().count('\033[A'), 1 + bool(gap))

    def test_wrapped_cursor_and_resize(self):
        composer = Composer()
        text = '1234567你e\u0301👩\u200d💻xyz'
        composer._feed(text.encode())
        with patch('sys.stderr', new_callable=io.StringIO) as stream, \
                patch.object(stream, 'fileno', return_value=2), patch('os.get_terminal_size') as size:
            size.return_value = os.terminal_size((16, 7))
            composer._draw('Thinking', 1)
            self.assertIn('koji › 1234567\r\n你e\u0301👩\u200d💻xyz\r\033[9G', stream.getvalue())
            composer._feed(b'\x01')  # Home puts the cursor above the second row.
            composer._draw('Thinking', 1)
            self.assertTrue(stream.getvalue().endswith('\033[1A\r\033[8G'))
            size.return_value = os.terminal_size((70, 7))
            composer._draw('Thinking', 2)
            self.assertIn('\033[1B\r\033[K', stream.getvalue())
            self.assertIn('koji › ' + text, stream.getvalue())
            self.assertEqual(composer.take_draft(), text)

    def test_long_draft_scrolling_keeps_cursor_and_status(self):
        composer = Composer()
        text = 'start' + 'x' * 100 + 'finish'
        composer._feed(text.encode())
        composer.preview('preview')
        for height in (1, 2, 4):
            with patch('sys.stderr', new_callable=io.StringIO) as stream, \
                    patch.object(stream, 'fileno', return_value=2), \
                    patch('os.get_terminal_size', return_value=os.terminal_size((18, height))):
                composer._draw('Thinking', 1)
                self.assertEqual(composer._painted, height - 1)
                self.assertIn('finish', stream.getvalue().replace('\r\n', ''))
                self.assertNotIn('preview', stream.getvalue())
                composer._feed(b'\x01')
                composer._draw('Thinking', 1)
                self.assertIn('koji › start', stream.getvalue())
                composer._feed(b'\x05')
                composer._erase()
        composer._feed(b'\r')
        self.assertEqual(composer.drain(), [text])

    def test_chunk_boundaries(self):
        composer = Composer()
        data = 'a好c\033[D\x7fb\033[C!\r\033[200~one\r\n二\033[201~'
        for byte in data.encode():
            composer._feed(bytes([byte]))
        self.assertEqual(composer.drain(), ['abc!'])
        self.assertEqual(composer.drain(), [])
        self.assertEqual(composer.take_draft(), 'one\n二')
        self.assertEqual(composer.take_draft(), '')

    def test_arrow_recall_restores_draft_and_clears_with_queue(self):
        composer = Composer()
        composer._feed(b'past\rnext\033[A!\033[B\033[H>\033[F?')
        self.assertEqual(composer.drain(), ['past'])
        composer._feed(b'\033[A')
        self.assertEqual(composer.take_draft(), '>next?')

    def test_paste_does_not_inject_terminal_controls(self):
        composer = Composer()
        composer._feed(b'\033[200~abc\033[2J\rxyz\033[201~')
        self.assertEqual(composer.drain(), [])
        self.assertEqual(composer.take_draft(), 'abc\\x1b[2J\nxyz')

    def test_unicode_editing_across_reads_and_recall(self):
        for glyph in SAMPLES:
            for keys, expected in [(glyph, glyph), ('a' + glyph + '\x7f', 'a'),
                                   ('a' + glyph + '\033[D!', 'a!' + glyph),
                                   (glyph + 'a\x01\033[3~', 'a'),
                                   (glyph + '\r\033[A\x7f', '')]:
                with self.subTest(keys=keys):
                    for chunk in (1, 4096):
                        composer = Composer()
                        data = keys.encode()
                        for i in range(0, len(data), chunk):
                            composer._feed(data[i:i+chunk])
                        self.assertEqual(composer.take_draft(), expected)

    def test_narrow_viewports_keep_whole_glyphs(self):
        for glyph in SAMPLES:
            for width in range(1, 21):
                for tail in (False, True):
                    line = _fit(glyph * 40, width, tail)
                    self.assertLessEqual(cells(line), width)
                    self.assertEqual(line.replace(glyph, ''), '…')

    def test_multiline_paste_preserves_code_and_emoji(self):
        for text in (*SAMPLES, 'target:\n\t@echo ok', 'col1\tcol2', '\treturn 1\n'):
            composer = Composer()
            composer._feed(('\033[200~' + text + '\033[201~').encode())
            self.assertEqual(composer.drain(), [])
            composer._feed(b'\r')
            self.assertEqual(composer.drain(), [text])

    @unittest.skipUnless(os.name == "nt", "Windows console")
    def test_windows_approval_requires_fresh_function_key(self):
        with patch('sys.stdin.isatty', return_value=True), patch('sys.stderr') as stream, \
                patch('msvcrt.kbhit', side_effect=[True, False, False, False]), \
                patch('msvcrt.getwch', side_effect=['y', '\x00', 'B', 'y']):
            stream.isatty.return_value = True
            self.assertTrue(confirm('run?'))
            self.assertFalse(confirm('run?'))

    def test_noninteractive(self):
        stdin, stderr = io.StringIO('yes\n'), io.StringIO()
        with patch('sys.stdin', stdin), patch('sys.stderr', stderr):
            with Composer().progress('quiet'):
                self.assertFalse(confirm('confirm'))
        self.assertEqual(stdin.tell(), 0)
        self.assertEqual(stderr.getvalue(), '')

    def start(self, code):
        if os.name == "nt":
            self.skipTest("Linux PTY")
        self.fd, slave = pty.openpty()
        self.addCleanup(os.close, self.fd)
        blocker, self.release = os.pipe()
        self.addCleanup(os.close, self.release)
        setup = f'''
import fcntl, os, readline, termios
def block():
    os.read({blocker}, 1)
from koji.composer import Composer, confirm
fcntl.ioctl(0, termios.TIOCSCTTY, 0)
original = termios.tcgetattr(0)
composer = Composer()
'''
        check = '''
assert original == termios.tcgetattr(0)
print('RESTORED')
'''
        try:
            proc = subprocess.Popen([sys.executable, '-B', '-uc', setup + code + check],
                                    pass_fds=(blocker,), start_new_session=True,
                                    stdin=slave, stdout=slave, stderr=slave,
                                    env=dict(os.environ, TERM='xterm', NO_COLOR='1'))
        finally:
            os.close(slave)
            os.close(blocker)
        self.addCleanup(proc.wait)
        self.addCleanup(proc.kill)
        self.buffer = b''

    def until(self, marker):
        deadline = time.monotonic() + 3
        while marker not in self.buffer:
            if not select.select([self.fd], [], [], max(0, deadline - time.monotonic()))[0]:
                self.fail(f'timed out waiting for {marker!r}: {self.buffer!r}')
            try:
                data = os.read(self.fd, 4096)
            except OSError:
                data = b''
            if not data:
                self.fail(f'child exited before {marker!r}: {self.buffer!r}')
            self.buffer += data
        seen, _, self.buffer = self.buffer.partition(marker)
        return seen

    def test_wrapped_live_edit_across_rows(self):
        self.start('''
termios.tcsetwinsize(0, (8, 16))
with composer.progress('Thinking'):
    block()
print('DRAFT', repr(composer.take_draft()))
''')
        self.until(b'Thinking')
        os.write(self.fd, b'12345678abcdef')
        before = self.until(b'abcdef')
        self.assertIn(b'12345678\r\n', before.replace(b'\r\r\n', b'\r\n'))
        os.write(self.fd, b'\x01!')
        self.until('koji › !1234567'.encode())
        self.until(b'\033[1A\r\033[9G')
        os.write(self.release, b'.')
        self.until(b"DRAFT '!12345678abcdef'")
        self.until(b'RESTORED')

    def test_live_edit_paste_queue_and_handoff(self):
        self.start('''
with composer.progress('Thinking'):
    block()
print('QUEUE', composer.drain())
with composer.progress('Bash'):
    block()
print('DRAFT', repr(composer.take_draft()))
''')
        frame = self.until(b'Enter to steer')
        self.assertIn('\nkoji › '.encode(), frame)
        os.write(self.fd, b'first\r\033[200~two\rthree\033[201~')
        visible = self.until('two↵three'.encode())
        self.assertIn(b'1 steering', visible)
        os.write(self.fd, '撤\x7f\rhel!\033[D'.encode())
        self.until(b'2 steering')
        os.write(self.release, b'.')
        self.until(br"QUEUE ['first', 'two\nthree']")
        self.until(b'Bash')
        os.write(self.fd, b'lo')
        self.until(b'hello!')
        os.write(self.release, b'.')
        self.until(b"DRAFT 'hello!'")
        self.until(b'RESTORED')

    def test_draft_stays_painted_between_steps(self):
        self.start('''
termios.tcsetwinsize(0, (24, 90))
with composer.session():
    for label in ('Thinking · step 1', 'Running $ true', 'Thinking · step 2'):
        with composer.progress(label):
            block()
        assert composer._painted == 2
        assert not termios.tcgetattr(0)[3] & termios.ECHO
assert not composer._painted
assert composer.take_draft() == 'draft'
''')
        self.until(b'step 1')
        os.write(self.fd, b'draft')
        self.until(b'draft')
        for status in (b'Running $ true', b'step 2'):
            os.write(self.release, b'.')
            self.assertNotIn(b'\033[?2004l', self.until(status))
            self.until('koji › draft'.encode())
        os.write(self.release, b'.')
        self.until(b'RESTORED')

    def test_interrupt_reaches_main_thread(self):
        self.start('''
try:
    with composer.progress('Waiting'):
        block()
except KeyboardInterrupt:
    print('STOPPED')
''')
        self.until(b'Waiting')
        os.write(self.fd, b'\x03')
        self.assertIn(b'\033[?2004l', self.until(b'STOPPED'))
        self.until(b'RESTORED')

    def test_approval_rejects_typeahead_history_and_paste(self):
        self.start('''
readline.add_history('yes')
print('READY')
block()
for i in range(6):
    print('RESULT', confirm('Run?'))
''')
        self.until(b'READY')
        os.write(self.fd, b'yes\r')
        os.write(self.release, b'.')
        for reply, expected in [(b'\r', False), (b'\033[A\r', False),
                                (b'\033[200~yes\033[201~\r', False), (b'\033[200~a\ryes\033[201~', False),
                                (b'y\r', True), (b'YES\r', True)]:
            self.until(b'[y/N]')
            os.write(self.fd, reply)
            self.until(b'RESULT ' + str(expected).encode())
        self.until(b'RESTORED')

    def test_split_paste_cannot_cross_from_progress_to_approval(self):
        self.start('''
import koji.composer as ui
read_tail = ui._continuation
def signal_wait(fd):
    print('WAITING')
    return read_tail(fd)
ui._continuation = signal_wait
for i in range(6):
    with composer.progress('Thinking'):
        block()
    print('DRAFT', repr(composer.take_draft()))
    print('RESULT', confirm('Run?'))
''')
        marker = b'\033[200~'
        for cut in range(1, len(marker) + 1):
            self.until(b'Enter to steer')
            os.write(self.fd, marker[:cut])
            os.write(self.release, b'.')
            self.until(b'WAITING')
            os.write(self.fd, marker[cut:] + b'prefix\ryes\r')
            self.until(b'WAITING')
            os.write(self.fd, b'\033[201~')
            self.until(br"DRAFT 'prefix\nyes\n'")
            self.until(b'[y/N]')
            os.write(self.fd, b'\r')
            self.until(b'RESULT False')
        self.until(b'RESTORED')

    def test_split_typeahead_and_interrupted_paste(self):
        self.start('''
print('READY')
block()
print('RESULT', confirm('First?'))
try:
    print('UNEXPECTED', confirm('Second?'))
except KeyboardInterrupt:
    print('STOPPED')
''')
        self.until(b'READY')
        os.write(self.fd, b'\033[200~prefix\r')
        self.until(b'prefix')
        os.write(self.release, b'.')
        self.until(b'First?')
        os.write(self.fd, b'yes\r')
        self.assertFalse(select.select([self.fd], [], [], .05)[0])
        self.assertNotIn(b'[y/N]', self.buffer)
        os.write(self.fd, b'\033[201~')
        self.until(b'[y/N]')
        os.write(self.fd, b'\r')
        self.until(b'RESULT False')
        self.until(b'Second? [y/N]')
        os.write(self.fd, b'\033[200~yes\r')
        os.write(self.fd, b'\x03')
        self.until(b'STOPPED')
        self.until(b'RESTORED')

    def test_missing_paste_end_stops_handoff(self):
        self.start('''
import koji.composer as ui
# Force the idle timeout without a five-second delay.
ui.select = lambda *args: ([], [], [])
print('READY')
block()
try:
    confirm('Run?')
except TimeoutError:
    print('ABORTED')
''')
        self.until(b'READY')
        os.write(self.fd, b'\033[200~unfinished\r')
        self.until(b'unfinished')
        os.write(self.release, b'.')
        self.assertNotIn(b'[y/N]', self.until(b'ABORTED'))
        self.until(b'RESTORED')

    def test_interactive_cli_stream_steer_and_draft(self):
        self.start('''
import sys, tempfile
from unittest.mock import patch
from koji.cli import main
from tests.test_agent import response, call, message
termios.tcsetwinsize(0, (24, 90))
def create(instructions, items, tools, *, on_text):
    if len(items) == 1:
        on_text('preview text')
        block()
        return response(call('stale-command'))
    assert [i['content'] for i in items] == ['begin', 'redirect']
    return response(message('## Revised'))
with tempfile.TemporaryDirectory() as root, patch.dict(os.environ, XDG_STATE_HOME=root), \\
        patch('koji.cli.load_key', return_value='offline-example'), \\
        patch('koji.cli.Responses.create', side_effect=create), patch('koji.cli.Shell.run') as run:
    assert main() == 0
    run.assert_not_called()
''')
        self.until('koji › '.encode())
        os.write(self.fd, b'begin\r')
        self.until(b'preview text')
        os.write(self.fd, b'redirect\rdraft')
        # The original HTTP request stays blocked until the child exits.
        self.until('Revised\r\n───────'.encode())
        self.until('koji › draft'.encode())
        os.write(self.fd, b'\x15/exit\r')
        self.until(b'RESTORED')

    def test_ctrl_v_screenshot(self):
        self.check_screenshot(b'\x16')

    def test_alt_v_screenshot(self):
        self.check_screenshot(b'\x1bv')

    def test_alt_v_empty_prompt(self):
        self.start('''
from unittest.mock import patch
from koji.terminal import Editor
with patch('koji.images.clipboard_png', return_value=b'png'):
    assert Editor(['/image']).read() == '[Image #1]'
''')
        self.until('koji › '.encode())
        os.write(self.fd, b'\x1bv')
        self.assertEqual(self.until(b'[Image #1] '), b'')
        os.write(self.fd, b'\r')
        self.until(b'RESTORED')

    def check_screenshot(self, shortcut):
        self.start('''
from unittest.mock import patch
from koji.terminal import Editor
editor = Editor(['/image'])
with patch('koji.images.clipboard_png', return_value=b'png'):
    task = editor.read()
    assert task == 'look [Image #1] here', task
    text, image = editor.attachments.submit(task)
    assert text == {'type': 'input_text', 'text': task}
    assert image == {'type': 'input_image', 'image_url': 'data:image/png;base64,cG5n'}
    assert editor.attachments.submit(task) == task
    with composer.progress('Thinking'):
        block()
    (text, busy_image), = composer.drain()
    assert text['text'] == 'next [Image #1] '
    assert busy_image == image
''')
        self.until('koji › '.encode())
        os.write(self.fd, b'look ' + shortcut)
        output = self.until(b'[Image #1] ')
        self.assertNotIn(b'\n', output)
        self.assertNotIn(b'/image', output)
        os.write(self.fd, b'here\r')
        self.until(b'Enter to steer')
        os.write(self.fd, b'next ' + shortcut + b'\r')
        self.until(b'1 steering')
        os.write(self.release, b'.')
        self.until(b'RESTORED')

    def test_deleted_marker_and_bracketed_text_never_attach(self):
        composer = Composer()
        with patch('koji.images.clipboard_png', return_value=b'png') as read:
            composer._feed(b'\x16\x15plain\r[Image #1]\r\033[200~\x16\033[201~')
            read.assert_called_once_with()
        self.assertEqual(composer.drain(), ['plain', '[Image #1]'])

    def test_clipboard_fallback_and_non_image(self):
        from koji.images import clipboard_png
        png = b'\x89PNG\r\n\x1a\nexample'
        with patch.dict(os.environ, {'WAYLAND_DISPLAY': 'wayland-0', 'DISPLAY': ':0'}, clear=True), \
                patch('koji.images.os.name', 'posix'), \
                patch('koji.images.os.uname', create=True, return_value=unittest.mock.Mock(release='linux')), \
                patch('koji.images.shutil.which', return_value=True), \
                patch('koji.images.subprocess.run') as run:
            run.side_effect = [OSError(), subprocess.CompletedProcess([], 0, png)]
            self.assertEqual(clipboard_png(), png)
            self.assertEqual([call.args[0][0] for call in run.call_args_list], ['wl-paste', 'xclip'])
            run.side_effect = None
            run.return_value.stdout = b'plain text'
            with self.assertRaisesRegex(ValueError, 'No PNG'):
                clipboard_png()

    def test_pause_hung_request_and_continue_in_same_terminal(self):
        self.start('''
import tempfile
from unittest.mock import patch
from koji.cli import main
from tests.test_agent import response, call, message
termios.tcsetwinsize(0, (24, 90))
requests = []
def create(instructions, items, tools, *, on_text):
    requests.append(items)
    if len(requests) == 1:
        on_text('waiting for service')
        block()
        return response(call('stale-command'))
    assert requests[0] == items == [{'role': 'user', 'content': 'task'}]
    return response(message('Recovered'))
with tempfile.TemporaryDirectory() as root, patch.dict(os.environ, XDG_STATE_HOME=root), \\
        patch('koji.cli.load_key', return_value='offline-example'), \\
        patch('koji.cli.Responses.create', side_effect=create), patch('koji.cli.Shell.run') as run:
    assert main() == 0
    run.assert_not_called()
''')
        self.until('koji › '.encode())
        os.write(self.fd, b'task\r')
        self.until(b'waiting for service')
        os.write(self.fd, b'edited\x07')
        self.until(b'Checkpoint saved')
        self.until('koji › edited'.encode())
        os.write(self.fd, b'\x15/continue\r')
        self.until(b'Recovered')
        self.until('koji › '.encode())
        os.write(self.fd, b'/exit\r')
        self.until(b'RESTORED')

    def test_collapsed_commands_and_local_expansion(self):
        self.start('''
import tempfile
from unittest.mock import patch
from koji.cli import main
from tests.test_agent import response, call, message
termios.tcsetwinsize(0, (24, 90))
replies = [response(call('echo private-preview')), response(call('false', 'b')), response(message('All done'))]
with tempfile.TemporaryDirectory() as root, patch.dict(os.environ, XDG_STATE_HOME=root), \\
        patch('koji.cli.load_key', return_value='offline-example'), \\
        patch('koji.cli.Responses.create', side_effect=replies) as request, \\
        patch('koji.cli.Shell.run', side_effect=[{'exit_code': 0}, {'exit_code': 1}]):
    assert main() == 0
    assert request.call_count == 3
''')
        self.until('koji › '.encode())
        os.write(self.fd, b'begin\r')
        before = self.until(b'All done')
        self.assertNotIn(b'private-preview', before)
        self.assertNotIn(b'exit 0', before)
        self.assertEqual(before.count(b'Ran 2 commands'), 1)
        self.assertIn(b'1 unsuccessful', before)
        self.until('koji › '.encode())
        os.write(self.fd, b'/tools\r')
        self.until(b'$ echo private-preview')
        self.until(b'$ false')
        self.until(b'exit 1')
        self.until('koji › '.encode())
        os.write(self.fd, b'/clear\r/tools\r/exit\r')
        self.until(b'No completed commands')
        self.until(b'RESTORED')
