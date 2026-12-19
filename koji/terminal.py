"""Terminal-only presentation. Piped stdout stays plain."""
from contextlib import contextmanager
import os
import shutil
import sys
import threading
import time

from .markdown import render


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


def command_line(command, ask):
    lines = display(command).split("\n")
    if not ask and (len(lines) > 4 or len(command) > 320):
        lines = [lines[0][:160] + f" … ({len(command)} chars)"]
    label = color("  $ ", "1;33", sys.stderr)
    print(label + "\n  │ ".join(lines), file=sys.stderr, flush=True)


class Editor:
    def __init__(self, commands):
        self.readline = None
        self.commands = commands
        if sys.stdin.isatty() and sys.stdout.isatty():
            try:
                import readline
            except ImportError:
                return
            self.readline = readline
            readline.set_auto_history(False)
            readline.set_completer_delims(" \t\n")
            readline.set_completer(self.complete)
            readline.parse_and_bind("tab: complete")
            readline.parse_and_bind("set enable-bracketed-paste on")

    def complete(self, text, index):
        matches = [cmd for cmd in self.commands if cmd.startswith(text)]
        return matches[index] if index < len(matches) else None

    def read(self, draft=""):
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
            task = input()
        if task.strip() == "/paste":
            info("Paste text. Finish with /end on its own line.")
            task = "\n".join(iter(input, "/end"))
        task = task.strip()
        if self.readline and task and task not in self.commands:
            self.readline.add_history(task)
        return task

    def clear(self):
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
            print("\r\033[K" + line[:max(0, width-1)], end="", file=sys.stderr, flush=True)

    thread = threading.Thread(target=draw, daemon=True)
    thread.start()
    try:
        yield
    finally:
        stop.set()
        thread.join()
        print("\r\033[K", end="", file=sys.stderr, flush=True)
