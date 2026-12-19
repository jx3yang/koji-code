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

## Terminal and recovery

Edit your prompt with the arrow keys and recall prompts with ↑ and ↓. Tab completes slash commands. Bracketed paste keeps multiple lines together in compatible terminals. Use `/paste` followed by text and a final `/end` line for explicit multiline input. `/usage` displays token totals. `/exit` leaves a checkpoint and `/clear` removes the current conversation and its checkpoint.

**There is no request limit by default.** Each step can consume more API credits. Ctrl-C stops the process. Set an optional limit with `./koji-code --max-turns 20` or `./koji-code run --max-turns 20 "your task"`. Reaching that limit leaves the last command unexecuted. Interactive mode accepts `/continue` and single-task mode exits with code 2. A request limit is not a dollar cap.

Run the following from the same working directory to resume the most recently saved conversation.

```bash
./koji-code resume
```

Interrupted tasks continue immediately and may incur API charges. Completed sessions open for a follow-up. To import trusted task notes from before checkpointing was available, use `./koji-code resume --from-file ./notes.md`. This sends the notes as a new prompt. Check the notes before running them with automatic Bash execution.

Ordinary interactive and `run` conversations are saved as private plaintext JSON under `~/.local/state/koji-code/` or `$XDG_STATE_HOME/koji-code/`. They include prompts, tool results and usage totals. Checkpoints persist until removed. Scratch files expire on exit. Verify the workspace when resuming a task interrupted during a command. Koji enables `--ask` for uncertain outcomes.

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
