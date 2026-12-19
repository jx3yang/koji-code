# koji-code

A small coding agent for Linux and WSL. It gives GPT-6.3 Astra one function, `bash(command)`. When a CLI falls short, the model can propose a short program, run it and discard it at session end. Python 3.11+ and Bash are the only runtime dependencies.

## Start

From this checkout, run the following in a terminal.

```bash
./koji-code auth
./koji-code doctor
./koji-code run "Check the test suite and explain one gap. Do not edit files."
```

Paste your OpenAI **API** key at the hidden prompt. The CLI stores it in a plaintext file at `~/.config/koji-code/api_key` with permissions 0600 inside a 0700 directory. Running `auth` again replaces it. An exported `OPENAI_API_KEY` takes precedence. Keep credentials out of the checkout, chat, and command arguments. The CLI does not load .env files.

`auth` and `doctor` are offline. The doctor checks local setup without validating the key with OpenAI. Real tasks use the [Responses API](https://developers.openai.com/api/docs/quickstart) and consume the API project's credits or paid balance. Model access is required. Koji does not use your signed-in Codex quota.

To use any checkout as your workspace, start the executable from that directory.

```bash
cd ~/Projects/llama.cpp
~/Projects/koji-code/koji-code
```

## Project modes

Just ask in the normal conversation, e.g. “Swarm that review. Have separate agents check tests and compatibility” or “Cook the startup path and measure the improvement.” The main agent can call Swarm or Cook at any step, including after running Bash, and can choose them on its own when worthwhile. It gets each report back and can investigate further, combine both capabilities, or answer you. The planner sees prior chat and chooses how to split the work. This also works with `./koji-code run "..."`.

Delegation uses additional API requests and is model-driven, not guaranteed. `./koji-code --ask` asks before each delegation and each shell command. Use `./koji-code --no-auto` to disable delegation by the main agent (this does not disable automatic Bash approvals). To force a mode, use an explicit command:

```bash
./koji-code swarm "Fix the parser and update its tests and docs. Verify backward compatibility."
./koji-code --ask cook --max-turns 30 "Reduce import latency by 5x without changing the output."
```

In the interactive terminal, use `/swarm TASK` or `/cook TASK`.

- **Swarm** inspects the project, plans a dependency graph of up to eight tasks, and overlaps up to three independent read or verification agents' model requests. Routine tasks use `gpt-5-mini` at low effort; standard and hard tasks use the default model at medium and high effort respectively. Your API project needs access to the selected models. Edits run exclusively. Failed checks block dependent work, not independent branches. A final agent checks the integrated result and produces one report. In conversation this goes back to the main agent; an explicit mode prints it directly. Check that report for failures even if the CLI exits normally.
- **Cook** uses three high-effort passes in one conversation: measure a baseline and design competing experiments, test and refine a solution, then challenge and remeasure it. The default **100× is a target, not a guarantee**. Specify a different target or a qualitative goal such as “make the setup guide usable from a clean checkout.” For qualitative work the agent defines acceptance criteria and reports each result.

Both modes can use many requests. `--max-turns` applies across the entire task, including planning, workers and verification, with a fresh budget on continuation. Bash and approvals stay serial. Read-only roles are instructions, **not a sandbox**. Use `--ask` to review commands.

## Terminal and recovery

Start `./koji-code` (or `./koji-code --ask`) for interactive chat. Answers render as terminal Markdown, including tables, lists, quotes, links and fenced code with colored diffs. Main chat streams a rolling preview above the input line. Only the completed answer stays in the transcript. `NO_COLOR=1` disables styling; redirect stdout for plain Markdown.

**Steer while Koji works.** Type a correction like `Skip the refactor. Just write a failing test.` and press Enter while the spinner is visible. The queued count confirms receipt. You can send multiple corrections or leave an unfinished draft for the next prompt.

- Koji waits for the current request round to return, discards superseded proposals **before execution**, and sends your messages in order. Those requests still count. A running Bash command finishes first; changes are not rolled back.
- Steering during Swarm or Cook stops the remaining plan and returns control to the main conversation. Use a new mode command at idle to start a fresh plan. While busy, input is conversation text, not slash commands.
- Steering needs an interactive terminal with Readline. Single-task commands, pipes and `TERM=dumb` do not use the live composer. Queued messages become persistent at the next action boundary, not at the moment you type them.
- At an approval prompt, type a fresh `y` or `yes` and Enter to approve. The prompt does not use history, queued text or bracketed paste.

Edit your prompt with the arrow keys and recall prompts with ↑ and ↓. Tab completes slash commands. Bracketed paste keeps multiple lines together in compatible terminals. Use `/paste` followed by text and a final `/end` line for explicit multiline input. `/usage` displays token totals. `/exit` leaves a checkpoint and `/clear` removes the current conversation and its checkpoint.

**There is no request limit by default.** Each step can consume more API credits. Ctrl-C stops the process. Set an optional limit with `./koji-code --max-turns 20` or `./koji-code run --max-turns 20 "your task"`. Reaching that limit leaves the last command unexecuted. Interactive mode accepts `/continue` and single-task mode exits with code 2. A request limit is not a dollar cap.

Run the following from the same working directory to resume the most recently saved conversation.

```bash
./koji-code resume
```

Interrupted tasks continue immediately and may incur API charges. Completed sessions open for a follow-up. To import trusted task notes from before checkpointing was available, use `./koji-code resume --from-file ./notes.md`. This sends the notes as a new prompt. Check the notes before running them with automatic Bash execution.

All conversations, including active mode steps, are saved as private plaintext JSON under `~/.local/state/koji-code/` or `$XDG_STATE_HOME/koji-code/`. They include prompts, tool results and usage totals. Checkpoints persist until removed. Use `/continue` after a pause or `resume` after exiting to finish pending steps without rerunning completed ones. Scratch files can expire between continuations. Verify the workspace when resuming a task interrupted during a command. Koji enables `--ask` for uncertain outcomes.

## What runs

- Bash commands are displayed and **run automatically**. Use `./koji-code --ask` or `./koji-code --ask run "your task"` to require confirmation for each command. In that mode only `y` or `yes` approves execution. Ctrl-C stops the session.
- Bash runs as your user with filesystem and network access. **There is no OS sandbox.** Check scripts, file paths and output before approving. A command can still read secrets from disk. Use an isolated account or container for untrusted code.
- Each command starts in your launch directory with a small environment, closed stdin and a 120-second timeout. Scripts in `$KOJI_TMP` persist between commands until session exit. Workspace edits persist after exit.
- Command output goes to the API. Koji sends up to 8 KiB of merged output per call and keeps larger logs in scratch for selective reads. Disk use is not capped. The exact API key is checked before sending, but other secrets are not automatically filtered.
- The conversation is replayed with `store: false`. This does not guarantee zero provider retention. Usage totals include replayed tokens reported by completed responses.

## Develop

```bash
python3 -B -m unittest discover -s tests -v
```

Tests run offline with simulated model responses and real Bash. See the [design](docs/design.md), [delivery plan](docs/plan.md) and [agent guide](AGENTS.md).
