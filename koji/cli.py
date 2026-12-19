"""koji-code terminal interface."""
import argparse
from functools import partial
import json
import os
from pathlib import Path
import sys
import tempfile
import time

from .agent import Agent, AgentError, Paused, TIERS, request_config
from .api import ApiError, Responses
from .composer import Composer, confirm
from .credentials import load_key, save_key
from .images import prompt_text
from .session import Session
from .shell import Shell
from .terminal import Editor, answer, command_line, display, info, welcome
from .modes import cook, focused, swarm

MODES = {"agent": focused, "swarm": swarm, "cook": cook}


def authorize(command, ask, *, compact=False, mode=None):
    if ask or not compact:
        command_line(command, ask, mode=mode)
    if not ask:
        return True
    if not sys.stdin.isatty() or not sys.stderr.isatty():
        raise AgentError("Approval requires an interactive terminal. No tool executed.")
    question = ("Delegate using additional API requests?" if mode
                else "Run as your user and send output to OpenAI?")
    return confirm(question)


def main():
    parser = argparse.ArgumentParser(prog="koji-code", description="Coding agent with Bash, Agent, Swarm and Cook.")
    parser.add_argument("--verbose", action="store_true", help="show individual command previews and exit statuses")
    parser.add_argument("--no-auto", action="store_true", help="disable model delegation; explicit modes still work")
    parser.add_argument("--ask", action="store_true",
                        help="confirm delegations and Bash commands (default: automatic)")

    def turns(target, default):
        target.add_argument("--max-turns", type=int, default=default, choices=range(1, 1001),
                            metavar="1-1000", help="model requests per task or continuation (default unlimited)")

    turns(parser, None)
    sub = parser.add_subparsers(dest="action")
    sub.add_parser("auth", help="save an API key using a hidden prompt")
    sub.add_parser("sessions", help="list saved session IDs in this directory, newest first")
    resume = sub.add_parser("resume", help="continue a saved session by ID (default: latest)")
    turns(resume, argparse.SUPPRESS)
    source = resume.add_mutually_exclusive_group()
    source.add_argument("session_id", nargs="?", help="ID from ./koji-code sessions")
    source.add_argument("--from-file", type=Path, help="start from trusted handoff notes instead of a saved transcript")
    sub.add_parser("doctor", help="check local settings without an API request")
    for name, help_text in [("run", "work on a single task"),
                            ("agent", "give one fresh worker a self-contained task"),
                            ("cook", "three high-effort passes"),
                            ("swarm", "plan, delegate and verify a project task")]:
        run = sub.add_parser(name, help=help_text)
        if name == "agent":
            run.add_argument("--tier", choices=TIERS, default="medium", help="worker tier (default: medium)")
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
            for label, modes in [("Tools", None if args.no_auto else MODES), ("Workers", None)]:
                instructions, tools = request_config(modes)
                size = len(instructions.encode()) + len(json.dumps(tools).encode())
                names = ", ".join(t["name"] for t in tools)
                print(f"{label:<11}{len(tools)} ({names}) · instructions and schemas {size} bytes")
            load_key()
            print("API key    configured locally, access untested")
            return 0
        if args.action == "sessions":
            saved = Session.saved(Path.cwd())
            if not saved:
                info("No saved sessions in this working directory.")
            for modified, path in saved:
                stamp = time.strftime("%Y-%m-%d %H:%M:%S", time.localtime(modified / 1e9))
                print(f"{path.stem}  {stamp}")
            return 0
        key = load_key()
        api = Responses(key)
        cwd = Path.cwd()

        def approve(command, *, mode=None):
            return authorize(command, args.ask, compact=agent.activity.compact, mode=mode)

        def emit(text):
            agent.activity.flush()
            answer(text)

        with tempfile.TemporaryDirectory(prefix="koji-") as tmp:
            shell = Shell(cwd, Path(tmp))
            agent = Agent(api, shell, approve, emit, args.max_turns)
            resuming = args.action == "resume"
            handoff = resuming and args.from_file
            session = Session(cwd, key, resume=resuming and not handoff,
                              session_id=args.session_id if resuming else None)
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
            info(f"Session ID: {session.id}")
            agent.activity.compact = (not args.ask and not args.verbose and sys.stderr.isatty()
                                      and os.getenv("TERM") != "dumb")
            actions = "Bash" if args.no_auto else "Bash and delegation"
            policy = f"ask before {actions}" if args.ask else f"{actions} auto-approved"
            welcome(api.model, policy, cwd, args.max_turns)
            commands = ["/continue", "/image", "/tools", "/paste", "/clear", "/session", "/usage", "/exit", "/help"]
            commands.extend("/" + name for name in MODES)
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
                        if task == "/session":
                            info(f"Session ID: {session.id}")
                            continue
                        if task == "/usage":
                            info(f"{agent.usage['input_tokens']:,} input · {agent.usage['output_tokens']:,} output tokens")
                            continue
                        if task == "/help":
                            info("/agent [--tier tiny|small|medium|large] TASK   Run a fresh worker\n"
                                 "/cook TASK    Measure, refine and verify\n"
                                 "/swarm TASK   Plan, delegate and integrate\n"
                                 "/continue     Resume with a fresh request budget\n"
                                 "/image        Attach clipboard screenshot (Alt-V or Ctrl-V)\n"
                                 "/tools        Show commands and exit statuses from the last task\n"
                                 "/paste        Multiline input; finish with /end\n"
                                 "/session      Show the current session ID\n"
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
                            session = Session(cwd, key)
                            info("Conversation and checkpoint cleared. Scratch remains until exit.")
                            info(f"Session ID: {session.id}")
                            continue
                        if not task:
                            continue
                    mode = args.action
                    tier = getattr(args, "tier", "medium")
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
                    elif not mode and task.split()[0] in ("/agent", "/cook", "/swarm"):
                        mode, *rest = task[1:].split(maxsplit=1)
                        if not rest:
                            info(f"Usage: /{mode} TASK")
                            continue
                        task = rest[0]
                        if mode == "agent" and task.split(maxsplit=1)[0] == "--tier":
                            parts = task.split(maxsplit=2)
                            if len(parts) != 3 or parts[1] not in TIERS:
                                info("Usage: /agent --tier " + "|".join(TIERS) + " TASK")
                                continue
                            _, tier, task = parts
                    if isinstance(content, list):
                        if mode == "agent":
                            task = [{"type": "input_text", "text": task}, *content[1:]]
                        elif mode:
                            # Swarm planning and Cook inherit prior chat.
                            agent.history.append({"role": "user", "content": content})
                        else:
                            task = content
                    agent.activity.clear()
                    started = time.monotonic()
                    before = sum(agent.usage.values())
                    try:
                        explicit = partial(focused, tier=tier) if mode == "agent" else MODES.get(mode)
                        agent.ask(task, modes=None if args.no_auto else MODES, explicit=explicit)
                    except Paused as exc:
                        info(f"{exc} Checkpoint saved. Use /continue or ./koji-code resume {session.id}.")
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
            except (KeyboardInterrupt, EOFError):
                print("\nStopped.", file=sys.stderr)
                return 130
            finally:
                u = agent.usage
                print(f"Session tokens · {u['input_tokens']} in · {u['output_tokens']} out", file=sys.stderr)
                if session.path.is_file():
                    info(f"Resume: ./koji-code resume {session.id}")
        return 0
    except (AgentError, ApiError, ValueError, OSError) as exc:
        print("koji-code · " + display(str(exc)), file=sys.stderr)
        return 1
    except (KeyboardInterrupt, EOFError):
        print("\nStopped. Use ./koji-code resume for saved conversations.", file=sys.stderr)
        return 130
