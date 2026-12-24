"""Terminal-only presentation. Piped stdout stays plain."""
from contextlib import contextmanager
import os
import shutil
import sys
import threading
import time

from .images import Attachments
from .markdown import _glyphs, cells, render


def _fit(text, width, tail=False):
    """Clip a short viewport without cutting a double-width character in half."""
    if cells(text) <= width:
        return text
    result = []
    glyphs = _glyphs(text)
    for ch, size in reversed(list(glyphs)) if tail else glyphs:
        width -= size
        if width < 1:
            break
        result.append(ch)
    return '…' + ''.join(reversed(result)) if tail else ''.join(result) + '…'


def display(text):
    """Keep model text and shell commands from controlling the terminal."""
    return "".join(ch if ch.isprintable() or ch == "\n" else ascii(ch)[1:-1] for ch in text)


def color(text, code, stream):
    if stream.isatty() and os.getenv("TERM") != "dumb" and "NO_COLOR" not in os.environ:
        return f"\033[{code}m{text}\033[0m"
    return text


def info(text):
    print(color(text, "90", sys.stderr), file=sys.stderr, flush=True)


def welcome(model, policy, cwd, limit):
    if not sys.stderr.isatty() or os.getenv("TERM") == "dumb":
        info(f"koji-code · {model} · {policy} · {display(str(cwd))}")
        return
    title = color("◆ koji-code", "1;36", sys.stderr)
    budget = f"{limit} requests per task" if limit else "unlimited requests"
    print(f"\n{title}  {model}\n  {display(str(cwd))}", file=sys.stderr)
    print(color("  " + policy, "33", sys.stderr) + " · " + budget, file=sys.stderr, flush=True)


def answer(text):
    if sys.stdout.isatty() and os.getenv("TERM") != "dumb":
        width = min(110, shutil.get_terminal_size().columns - 1)
        print(color("\n◆ koji", "1;36", sys.stdout))
        text = render(display(text.expandtabs(4)), max(1, width), "NO_COLOR" not in os.environ)
    else:
        text = display(text)
    print(text, flush=True)


def command_line(command, ask, *, mode=None):
    lines = display(command).split("\n")
    if not ask and (len(lines) > 4 or len(command) > 320):
        lines = [lines[0][:160] + f" … ({len(command)} chars)"]
    label = color(f"  {mode} › " if mode else "  $ ", "1;33", sys.stderr)
    print(label + "\n  │ ".join(lines), file=sys.stderr, flush=True)


class ToolActivity:
    """One task's completed commands, shared with delegated workers."""
    def __init__(self):
        self.compact = False
        self.clear()

    def clear(self):
        self.entries = []
        self.reported = 0

    def record(self, command, result, elapsed):
        status = "timed out" if result.get("timed_out") else f"exit {result['exit_code']}"
        self.entries.append((command, status, elapsed))
        if not self.compact:
            info(f"    {status} · {elapsed:.1f}s")

    def flush(self):
        if not self.compact or self.reported == len(self.entries):
            return
        calls = self.entries[self.reported:]
        self.reported = len(self.entries)
        count = len(calls)
        failed = sum(status != 'exit 0' for _, status, _ in calls)
        elapsed = sum(seconds for _, _, seconds in calls)
        summary = f"  Ran {count} command{'s' if count != 1 else ''} · {elapsed:.1f}s"
        if failed:
            summary += f" · {failed} unsuccessful"
        info(summary)

    def show(self):
        if not self.entries:
            info("No completed commands in the last task.")
        for command, status, elapsed in self.entries:
            command_line(command, ask=True)
            info(f"    {status} · {elapsed:.1f}s")


class Editor:
    def __init__(self, commands):
        self.readline = None
        self.commands = commands
        self.attachments = Attachments()
        if os.name != "nt" and sys.stdin.isatty() and sys.stdout.isatty():
            try:
                import readline
            except ImportError:
                return
            self.readline = readline
            readline.set_auto_history(False)
            readline.set_completer_delims(" \t\n")
            readline.set_completer(self.complete)
            readline.parse_and_bind("tab: complete")
            # insert-completions calls our completer with type '*' and edits
            # the current buffer without accepting the line.
            readline.parse_and_bind(r'"\e*": abort')  # default insert-completions key
            readline.parse_and_bind(r'"\ev": insert-completions')
            readline.parse_and_bind(r'"\eV": insert-completions')
            # A macro survives Readline restoring the tty's literal-next key.
            readline.parse_and_bind(r'"\C-v": "\ev"')
            readline.parse_and_bind("set enable-bracketed-paste on")

    def complete(self, text, index):
        if self.readline.get_completion_type() == ord('*'):
            if index:
                return None
            try:
                marker = self.attachments.paste()
            except ValueError as exc:
                info('\n' + str(exc))
                self.readline.redisplay()
                return None
            # Readline appends a space after each completion.
            return text + (' ' if text else '') + marker.rstrip()
        matches = [cmd for cmd in self.commands if cmd.startswith(text)]
        return matches[index] if index < len(matches) else None

    def read(self, draft=""):
        while True:
            task = self._line(draft)
            if not sys.stdin.isatty() or task.split(maxsplit=1)[:1] != ['/image']:
                break
            draft = task.lstrip()[len('/image'):].removeprefix(' ')
            try:
                marker = self.attachments.paste()
                if draft and not draft[-1].isspace():
                    draft += ' '
                draft += marker
            except ValueError as exc:
                info(str(exc))
        if task.strip() == "/paste":
            info("Paste text. Finish with /end on its own line.")
            task = "\n".join(iter(input, "/end"))
        task = task.strip()
        if self.readline and task and task not in self.commands:
            self.readline.add_history(task)
        return task

    def _line(self, draft):
        if self.readline:
            prompt = color("koji", "1;36", sys.stdout)
            # Account for non-printing bytes in Readline's cursor positions.
            prompt = prompt.replace("\033[1;36m", "\001\033[1;36m\002").replace("\033[0m", "\001\033[0m\002")
            if draft:
                self.readline.set_startup_hook(lambda: self.readline.insert_text(draft))
            try:
                task = input(f"\n{prompt} › ")
            finally:
                self.readline.set_startup_hook()
        else:
            task = input("koji> " + display(draft) if sys.stdin.isatty() else "")
            if task.strip() not in ("/clear", "/exit") and task.strip():
                task = draft + task
        return task

    def clear(self):
        self.attachments.pending.clear()
        if self.readline:
            self.readline.clear_history()


@contextmanager
def progress(label):
    """One live line for a blocking request or command, never in a pipe."""
    if not sys.stderr.isatty() or os.getenv("TERM") == "dumb" or threading.current_thread() is not threading.main_thread():
        yield
        return
    stop = threading.Event()
    start = time.monotonic()

    def draw():
        frames = "⠋⠙⠹⠸⠼⠴⠦⠧⠇⠏"
        while not stop.wait(.12):
            elapsed = time.monotonic() - start
            width = shutil.get_terminal_size().columns
            line = f"  {frames[int(elapsed * 8) % len(frames)]} {label} · {elapsed:.0f}s · Ctrl-C stops"
            print("\r\033[K" + _fit(line, max(1, width-1)), end="", file=sys.stderr, flush=True)

    thread = threading.Thread(target=draw, daemon=True)
    thread.start()
    try:
        yield
    finally:
        stop.set()
        thread.join()
        print("\r\033[K", end="", file=sys.stderr, flush=True)
