"""Temporary terminal ownership during blocking work and command approval."""
import codecs
from concurrent.futures import ThreadPoolExecutor
from contextlib import contextmanager
import os
from select import select
import sys
import termios
import time
import unicodedata

from .images import Attachments, prompt_text
from .markdown import _glyphs, cells, render
from .terminal import _fit, color, display


@contextmanager
def _keyboard():
    """Cbreak with signals enabled. Never discard input between progress spans."""
    fd = sys.stdin.fileno()
    old = termios.tcgetattr(fd)
    mode = termios.tcgetattr(fd)
    mode[0] &= ~(termios.ICRNL | termios.IXON)
    mode[3] = (mode[3] & ~(termios.ICANON | termios.ECHO | termios.IEXTEN)) | termios.ISIG
    # A signal can flush input between select and read. Don't block on that race.
    mode[6][termios.VMIN] = mode[6][termios.VTIME] = 0
    try:
        termios.tcsetattr(fd, termios.TCSANOW, mode)
        if os.getenv('TERM') != 'dumb':
            print('\033[?2004h', end='', file=sys.stderr, flush=True)
        yield fd
    finally:
        termios.tcsetattr(fd, termios.TCSANOW, old)
        if os.getenv('TERM') != 'dumb':
            print('\033[?2004l', end='', file=sys.stderr, flush=True)


def _continuation(fd):
    # Never pass the tail of a paste to a different reader. A missing end
    # marker must stop the handoff, not turn a late fragment into approval.
    if not select([fd], [], [], 5)[0]:
        raise TimeoutError('Incomplete terminal input; stopping before handoff.')
    data = os.read(fd, 4096)
    if not data:
        raise EOFError
    return data


def _reply(fd, *, discard=False):
    """Discard typeahead or read a fresh reply, respecting paste boundaries."""
    reply = b''
    pasting = partial = False
    while True:
        if pasting or partial:
            chunk = _continuation(fd)
        else:
            if not discard:
                select([fd], [], [])
            chunk = os.read(fd, 4096)  # VMIN=0: empty when typeahead is exhausted
            if not chunk:
                return False
        reply += chunk.lower()
        start, end = reply.rfind(b'\033[200~'), reply.rfind(b'\033[201~')
        if start != end:
            pasting = start > end
        # Don't drop the first half of an opening marker at the prompt.
        partial = discard and b'\033' in reply and b'\033[200~'.startswith(reply[reply.rindex(b'\033'):])
        if not discard and not pasting and (end >= 0 or any(c in reply for c in b'\r\n\x04')):
            return reply in (b'y\r', b'yes\r', b'y\n', b'yes\n')
        # Keep split markers, but never truncate a long reply into a valid one.
        if len(reply) > 16:
            reply = b'!' + reply[-5:]


def confirm(question):
    """One fresh y/yes and Enter. Never consult Readline, its history or a draft."""
    if not (sys.stdin.isatty() and sys.stderr.isatty()):
        return False
    with _keyboard() as fd:
        print(display(question), end='', file=sys.stderr, flush=True)
        _reply(fd, discard=True)  # tcflush could discard just the opening marker
        print(' [y/N] ', end='', file=sys.stderr, flush=True)
        allowed = _reply(fd)
        print('yes' if allowed else 'no', file=sys.stderr, flush=True)
        return allowed


def _insert(left, text):
    """Use the renderer's editing units, even when UTF-8 spans reads."""
    # Letters, numbers and punctuation can't join the preceding character
    # unless it ends in a joiner. Avoid measuring large code pastes here.
    simple = text.isascii() or all(c.isascii() or unicodedata.category(c)[0] in 'LNP' for c in text)
    if simple and not (left and left[-1].endswith('\u200d')):
        left.extend(text)
    elif text:
        # A combining mark, emoji modifier or flag can extend the last glyph.
        if left:
            text = left.pop() + text
        left.extend(glyph for glyph, _ in _glyphs(text))
        if len(left) > 1 and left[-1] == '\u200d':
            left.pop()  # next read may complete the joined emoji
            left[-1] += '\u200d'


class Composer:
    def __init__(self, attachments=None):
        self.attachments = attachments or Attachments()
        self._notice = None
        self._queue = []
        self.pause = False
        self._session_fd = None
        self._preview = ""
        self._painted = 0
        self._recall = 0
        self._saved = ''
        self._left, self._right = [], []  # stacks either side of the cursor
        self._escape = ''
        self._paste = None
        self._decode = codecs.getincrementaldecoder('utf-8')('replace')

    @property
    def interrupted(self):
        return self.pause or bool(self._queue)

    def drain(self):
        messages, self._queue = self._queue, []
        self._recall = 0
        self._saved = ''
        return messages

    def _text(self):
        return ''.join(self._left) + ''.join(reversed(self._right))

    def take_draft(self) -> str:
        text = self._text()
        self._notice = None
        self._left.clear()
        self._right.clear()
        self._paste = None
        self._escape = ''
        self._recall = 0
        self._saved = ''
        self._decode.reset()
        return text

    def _feed(self, data):
        # UTF-8 characters and escape sequences can span multiple reads.
        run = []
        left, right = self._left, self._right
        for ch in self._decode.decode(data):
            if self._paste is not None:
                self._paste.append(ch)
                if ch == '~' and self._paste[-6:] == list('\033[201~'):
                    text = ''.join(self._paste[:-6]).replace('\r\n', '\n').replace('\r', '\n')
                    if not text.isprintable():
                        text = ''.join(c if c.isprintable() or c in '\n\t\u200d' else display(c) for c in text)
                    _insert(self._left, text)
                    self._paste = None
                continue
            if ch == '\033':
                self._escape = ch
                continue
            if self._escape:
                self._escape += ch
                if self._escape in ('\033[', '\033O') or (ch in '0123456789;?' and len(self._escape) < 24):
                    continue
                ch, self._escape = self._escape, ''
            self._notice = None
            if ch.isprintable() or ch == '\u200d':
                run.append(ch)
                continue
            if run:
                _insert(left, ''.join(run))
                run.clear()
            if ch == '\x07':  # Ctrl-G
                self.pause = True
            elif ch in ('\x16', '\033v', '\033V'):  # Ctrl-V or Alt-V outside text paste
                try:
                    _insert(left, self.attachments.paste())
                except ValueError as exc:
                    self._notice = str(exc)
            elif ch == '\033[200~':
                self._paste = []
            elif ch in ('\r', '\n'):
                message = self._text()
                content = self.attachments.submit(message)
                if message.strip():
                    self._queue.append(content)
                self._recall = 0
                left.clear()
                right.clear()
            elif ch in ('\033[A', '\033[B', '\033OA', '\033OB'):
                if not self._recall:
                    self._saved = self._text()
                index = self._recall + (1 if ch.endswith('A') else -1)
                if 0 <= index <= len(self._queue):
                    self._recall = index
                    left.clear()
                    _insert(left, prompt_text(self._queue[-index]) if index else self._saved)
                    right.clear()
            elif ch in ('\x7f', '\b') and left:
                left.pop()
            elif ch in ('\033[3~', '\x04') and right:
                right.pop()
            elif ch in ('\033[D', '\033OD', '\x02') and left:
                right.append(left.pop())
            elif ch in ('\033[C', '\033OC', '\x06') and right:
                left.append(right.pop())
            elif ch in ('\033[H', '\033OH', '\033[1~', '\x01'):
                right.extend(reversed(left))
                left.clear()
            elif ch in ('\033[F', '\033OF', '\033[4~', '\x05'):
                left.extend(reversed(right))
                right.clear()
            elif ch == '\x15':
                left.clear()
            elif ch == '\x0b':
                right.clear()
            elif ch == '\x17':
                while left and left[-1].isspace():
                    left.pop()
                while left and not left[-1].isspace():
                    left.pop()
        if run:
            _insert(left, ''.join(run))

    def preview(self, delta):
        # One writer (the main request), one renderer. Deltas are never printed
        # directly or shared with the approval prompt.
        self._preview = (self._preview + display(delta))[-1024:]

    def clear_frame(self):
        if self._painted:
            print(self._erase(), end='', file=sys.stderr, flush=True)

    @contextmanager
    def session(self):
        """Hold the keyboard and draft across compact, auto-approved steps."""
        if self._session_fd is not None:
            yield self._session_fd
            return
        if not (sys.stdin.isatty() and sys.stderr.isatty()) or os.getenv('TERM') == 'dumb':
            yield None
            return
        with _keyboard() as fd:
            self._session_fd = fd
            try:
                yield fd
            finally:
                self._session_fd = None
                self.clear_frame()

    def _erase(self):
        prefix = '\r\033[K'
        if self._painted:
            prefix += '\033[A\r\033[K' * self._painted
            self._painted = 0
        return prefix

    def _draw(self, label, elapsed):
        stream = sys.stderr
        size = os.get_terminal_size(stream.fileno())
        width = max(1, (size.columns or 80) - 1)
        spinner = '⠋⠙⠹⠸⠼⠴⠦⠧⠇⠏'[int(elapsed * 10) % 10]
        state = f'{spinner} {label} · {int(elapsed)}s'
        if self.pause:
            state = 'Pausing · ' + state
        elif self._queue:
            action = 'steering' if label.startswith('Thinking') else 'queued'
            state = f'{len(self._queue)} {action} · {state}'
        prefix = 'koji › '
        if cells(prefix) >= width:
            prefix = ''
        room = width - cells(prefix)
        before = ''.join(self._left[-room-1:]).replace('\n', '↵').replace('\t', '⇥')
        after = ''.join(reversed(self._right[-room-1:])).replace('\n', '↵').replace('\t', '⇥')
        before = _fit(before, room - min(room // 3, cells(after)), tail=True)
        if self._paste is not None:
            after = 'Pasting…'
        elif not before and not after:
            after = 'Enter to steer · Ctrl-G pauses · Ctrl-C stops'
        space = room - cells(before)
        after = _fit(after, space) if space else ''
        if not self._right:
            after = color(after, '90', stream)
        line = color(prefix, '36', stream) + before + after
        frame = self._erase()
        preview = self._preview
        if preview and width > 12 and size.lines > 2:
            rows = min(5, size.lines // 3)
            tail = render(preview, min(width - 4, 110), 'NO_COLOR' not in os.environ)
            for row in tail.split('\n')[-rows:]:
                frame += color('  │ ', '36', stream) + row + '\r\n'
                self._painted += 1
        if size.lines != 1:
            frame += color(_fit(self._notice or state, width), '36', stream) + '\r\n'
            self._painted += 1
            if self._painted + 1 < size.lines:
                frame += '\r\n'
                self._painted += 1
        print(frame + line + '\r\033[%dG' % (cells(prefix + before) + 1), end='', file=stream, flush=True)

    def _listen(self, fd, stop, label):
        start = time.monotonic()
        # Replace an existing frame in one write. Delay only the first paint
        # so short tasks don't flash a spinner.
        if self._painted:
            self._draw(label, 0)
        while True:
            ready = select([fd, stop], [], [], .1)[0]
            if fd in ready:
                data = os.read(fd, 4096)
                if not data:
                    return
                self._feed(data)
            if stop in ready:
                # Finish already-buffered keystrokes before the decision point.
                while chunk := os.read(fd, 4096):
                    self._feed(chunk)
                return
            self._draw(label, time.monotonic() - start)

    @contextmanager
    def progress(self, label):
        with self.session() as fd:
            if fd is None:
                yield
                return
            reader, writer = os.pipe()
            try:
                with ThreadPoolExecutor(max_workers=1) as pool:
                    try:
                        label = display(label).replace('\n', ' ')
                        listener = pool.submit(self._listen, fd, reader, label)
                        yield
                    finally:
                        os.close(writer)  # wake select immediately, even on Ctrl-C
                listener.result()
                # Finish on the main thread so Ctrl-C can still interrupt a
                # stalled paste even after the listener has been joined.
                while self._paste is not None or (self._escape and '\033[200~'.startswith(self._escape)):
                    self._feed(_continuation(fd))
            finally:
                os.close(reader)
                self._preview = ''
