"""koji-code terminal interface."""
import argparse
import json
import os
from pathlib import Path
import sys
import tempfile
import time

from .agent import Agent, AgentError, BASH, INSTRUCTIONS, DELEGATION, Paused
from .api import ApiError, Responses
from .composer import Composer, confirm
from .credentials import load_key, save_key
from .images import prompt_text
from .session import Session
from .shell import Shell
from .terminal import Editor, answer, command_line, display, info, welcome
from .modes import cook, swarm

MODES = {"cook": cook, "swarm": swarm}


def authorize(command, ask, *, compact=False):
    if ask or not compact:
        command_line(command, ask)
    if not ask:
        return True
    if not sys.stdin.isatty() or not sys.stderr.isatty():
        raise AgentError("Bash approval requires an interactive terminal. No command executed.")
    question = ("Delegate using additional API requests?" if command.lstrip().startswith("koji:")
                else "Run as your user and send output to OpenAI?")
    return confirm(question)


def main():
    parser = argparse.ArgumentParser(prog="koji-code", description="One coding agent. One Bash tool.")
    parser.add_argument("--verbose", action="store_true", help="show individual command previews and exit statuses")
    parser.add_argument("--no-auto", action="store_true", help="require explicit commands for swarm and cook")
    parser.add_argument("--ask", action="store_true",
                        help="confirm each Bash command (default: run automatically as your user)")

    def turns(target, default):
        target.add_argument("--max-turns", type=int, default=default, choices=range(1, 1001),
                            metavar="1-1000", help="model requests per task or continuation (default unlimited)")

    turns(parser, None)
    sub = parser.add_subparsers(dest="action")
    sub.add_parser("auth", help="save an API key using a hidden prompt")
    resume = sub.add_parser("resume", help="continue the latest session in this directory")
    turns(resume, argparse.SUPPRESS)
    resume.add_argument("--from-file", type=Path, help="start from trusted handoff notes instead of a saved transcript")
    sub.add_parser("doctor", help="check local settings without an API request")
    for name, help_text in [("run", "work on a single task"), ("cook", "three high-effort passes"),
                            ("swarm", "plan, delegate and verify a project task")]:
        run = sub.add_parser(name, help=help_text)
        run.add_argument("task")
        turns(run, argparse.SUPPRESS)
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
            print(f"Delegation +{len(DELEGATION.encode())} bytes per main request unless --no-auto")
            load_key()
            print("API key    configured locally, access untested")
            return 0
        key = load_key()
        api = Responses(key)
        cwd = Path.cwd()

        def approve(command):
            return authorize(command, args.ask, compact=agent.activity.compact)

        def emit(text):
            agent.activity.flush()
            answer(text)

        with tempfile.TemporaryDirectory(prefix="koji-") as tmp:
            shell = Shell(cwd, Path(tmp))
            agent = Agent(api, shell, approve, emit, args.max_turns)
            resuming = args.action == "resume"
            handoff = resuming and args.from_file
            session = Session(cwd, key, resuming and not handoff)
            agent.checkpoint = lambda status: session.save(agent, status, ask=args.ask)
            initial = None
            if resuming:
                args.action = None
                if handoff:
                    initial = handoff.read_text(encoding="utf-8").strip()
                    if not initial:
                        raise AgentError("Empty handoff file.")
                    info("Starting from handoff notes. The original transcript is unavailable.")
                else:
                    status = session.restore(agent)
                    args.ask = args.ask or session.ask
                    info(f"Restored {len(agent.history)} items · {status}")
                    if status == "executing":
                        args.ask = True
                        info("Last command outcome unknown. Verify changes before proceeding. --ask enabled.")
                    if status != "complete":
                        initial = "/continue"
            agent.activity.compact = (not args.ask and not args.verbose and sys.stderr.isatty()
                                      and os.getenv("TERM") != "dumb")
            policy = "ask before Bash" if args.ask else "Bash auto-approved"
            welcome(api.model, policy, cwd, args.max_turns)
            commands = ["/continue", "/image", "/tools", "/paste", "/clear", "/usage", "/exit", "/help"] + ["/" + name for name in MODES]
            editor = Editor(commands) if not args.action else None
            if editor and editor.readline:
                for item in agent.history:
                    if item.get("role") == "user":
                        editor.readline.add_history(prompt_text(item["content"]))
                info("↑↓ history · Tab commands · Alt-V screenshot · /tools commands · /help")
                if sys.stderr.isatty() and os.getenv("TERM") != "dumb":
                    agent.composer = Composer(editor.attachments)
                    info("While working: Enter to steer · Ctrl-G pauses · Ctrl-C stops")
            try:
                while True:
                    content = None
                    if initial is not None:
                        task, initial = initial, None
                    elif args.action:
                        task = args.task.strip()
                    else:
                        try:
                            task = editor.read(agent.composer.take_draft() if agent.composer else "")
                        except EOFError:
                            break
                        content = editor.attachments.submit(task)
                        if task == "/tools":
                            agent.activity.show()
                            continue
                        if task == "/usage":
                            info(f"{agent.usage['input_tokens']:,} input · {agent.usage['output_tokens']:,} output tokens")
                            continue
                        if task == "/help":
                            info("/cook TASK    Measure, refine and verify\n"
                                 "/swarm TASK   Plan, delegate and integrate\n"
                                 "/continue     Resume with a fresh request budget\n"
                                 "/image        Attach clipboard screenshot (Alt-V or Ctrl-V)\n"
                                 "/tools        Show commands and exit statuses from the last task\n"
                                 "/paste        Multiline input; finish with /end\n"
                                 "/usage        Show token totals\n"
                                 "/clear        Remove conversation and checkpoint\n"
                                 "/exit         Leave the session")
                            if agent.composer:
                                info("Enter redirects model requests immediately. Ctrl-G pauses; /continue resumes. "
                                     "Running commands finish; active workflows stop.")
                            continue
                        if task == "/exit":
                            break
                        if task == "/clear":
                            agent.history.clear()
                            agent.workflow = None
                            editor.clear()
                            agent.activity.clear()
                            session.path.unlink(missing_ok=True)
                            info("Conversation and checkpoint cleared. Scratch remains until exit.")
                            continue
                        if not task:
                            continue
                    mode = args.action
                    if not task:
                        raise AgentError("Provide a non-empty task.")
                    if not mode and task == "/continue":
                        if agent.workflow and "call_id" in agent.workflow:
                            task = None
                        elif agent.workflow:
                            mode, task = agent.workflow["mode"], agent.workflow["task"]
                        elif agent.history and agent.history[-1].get("role") == "user":
                            task = None  # Retry unanswered input without a synthetic follow-up.
                        elif agent.history:
                            task = ("Continue the task from the saved conversation. Check changes before repeating "
                                    "actions. Temporary scratch files may have expired.")
                        else:
                            info("No task to continue.")
                            continue
                    elif agent.workflow:
                        info("Mode paused. Use /continue to resume or /clear to discard it.")
                        continue
                    elif not mode and task.split()[0] in ("/cook", "/swarm"):
                        mode, *rest = task[1:].split(maxsplit=1)
                        if not rest:
                            info(f"Usage: /{mode} TASK")
                            continue
                        task = rest[0]
                    if isinstance(content, list):
                        if mode:
                            # Explicit modes take a string goal and inherit prior chat.
                            agent.history.append({"role": "user", "content": content})
                        else:
                            task = content
                    agent.activity.clear()
                    started = time.monotonic()
                    before = sum(agent.usage.values())
                    try:
                        agent.ask(task, modes=None if args.no_auto else MODES, explicit=MODES.get(mode))
                    except Paused as exc:
                        info(f"{exc} Checkpoint saved. Use /continue or ./koji-code resume.")
                        if args.action:
                            return 2
                        continue
                    finally:
                        agent.activity.flush()
                    if args.action:
                        break
                    if agent.composer:
                        elapsed = time.monotonic() - started
                        tokens = sum(agent.usage.values()) - before
                        info(f"\n  Worked for {elapsed:.1f}s · {tokens:,} tokens")
            finally:
                u = agent.usage
                print(f"Session tokens · {u['input_tokens']} in · {u['output_tokens']} out", file=sys.stderr)
        return 0
    except (AgentError, ApiError, ValueError, OSError) as exc:
        print("koji-code · " + display(str(exc)), file=sys.stderr)
        return 1
    except (KeyboardInterrupt, EOFError):
        print("\nStopped. Use ./koji-code resume for saved conversations.", file=sys.stderr)
        return 130
