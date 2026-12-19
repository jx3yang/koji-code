"""koji-code terminal interface."""
import argparse
import json
import os
from pathlib import Path
import sys
import tempfile

from .agent import Agent, AgentError, BASH, INSTRUCTIONS
from .api import ApiError, Responses
from .credentials import load_key, save_key
from .shell import Shell


def display(text):
    """Prevent commands and assistant messages from controlling the terminal."""
    return "".join(ch if ch.isprintable() or ch == "\n" else ascii(ch)[1:-1] for ch in text)


def authorize(command, ask):
    print("\n  │ " + display(command).replace("\n", "\n  │ "), file=sys.stderr, flush=True)
    if not ask:
        return True
    if not sys.stdin.isatty() or not sys.stderr.isatty():
        raise AgentError("Bash approval requires an interactive terminal. No command executed.")
    print("Run as your user and send output to OpenAI? [y/N] ", end="", file=sys.stderr, flush=True)
    return input().strip().lower() in {"y", "yes"}


def main():
    parser = argparse.ArgumentParser(prog="koji-code", description="One coding agent. One Bash tool.")
    parser.add_argument("--ask", action="store_true",
                        help="confirm each Bash command (default: run automatically as your user)")
    sub = parser.add_subparsers(dest="action")
    sub.add_parser("auth", help="save an API key using a hidden prompt")
    sub.add_parser("doctor", help="check local settings without an API request")
    run = sub.add_parser("run", help="work on a single task")
    run.add_argument("task")
    run.add_argument("--max-turns", type=int, default=12, choices=range(1, 101), metavar="1-100")
    args = parser.parse_args()
    os.umask(0o077)
    try:
        if args.action == "auth":
            save_key()
            return 0
        if args.action == "doctor":
            print("Model      gpt-6.3-astra")
            print("Bash       " + ("/bin/bash" if os.access("/bin/bash", os.X_OK) else "missing"))
            size = len(INSTRUCTIONS.encode()) + len(json.dumps([BASH]).encode())
            print(f"Tools      1 (bash) · instructions and schema {size} bytes")
            load_key()
            print("API key    configured locally, access untested")
            return 0
        key = load_key()
        api = Responses(key)
        cwd = Path.cwd()
        def approve(command):
            return authorize(command, args.ask)

        policy = "ask before Bash" if args.ask else "Bash auto-approved"
        print(f"koji-code · {api.model} · {policy} · {display(str(cwd))}", file=sys.stderr)
        with tempfile.TemporaryDirectory(prefix="koji-") as tmp:
            shell = Shell(cwd, Path(tmp))
            agent = Agent(api, shell, approve, lambda text: print(display(text), flush=True),
                          max_turns=getattr(args, "max_turns", 12))
            try:
                while True:
                    if args.action == "run":
                        task = args.task.strip()
                    else:
                        print("\nkoji › ", end="", file=sys.stderr, flush=True)
                        task = input().strip()
                        if task == "/exit":
                            break
                        if task == "/clear":
                            agent.history.clear()
                            print("Conversation cleared. Session files remain until exit.", file=sys.stderr)
                            continue
                        if not task:
                            continue
                    if not task:
                        raise AgentError("Provide a non-empty task.")
                    agent.ask(task)
                    if args.action == "run":
                        break
            finally:
                u = agent.usage
                print(f"Session tokens · {u['input_tokens']} in · {u['output_tokens']} out", file=sys.stderr)
        return 0
    except (AgentError, ApiError, ValueError, OSError) as exc:
        print("koji-code · " + display(str(exc)), file=sys.stderr)
        return 1
    except (KeyboardInterrupt, EOFError):
        print("\nStopped.", file=sys.stderr)
        return 130
