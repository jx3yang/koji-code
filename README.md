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

Type a task and press Enter. Use `/clear` to clear conversation history and `/exit` to quit. For one task with fewer API requests, use `koji-code run --max-turns 4 "your task"` with the executable on your PATH. The default limit is 12 requests per task. A turn limit does not impose a dollar cap.

## What runs

- Bash commands are displayed and **run automatically**. Use `./koji-code --ask` or `./koji-code --ask run "your task"` to require confirmation for each command. In that mode only `y` or `yes` approves execution. Ctrl-C stops the session.
- Bash runs as your user with filesystem and network access. **There is no OS sandbox.** Check scripts, file paths and output before approving. A command can still read secrets from disk. Use an isolated account or container for untrusted code.
- Each command starts in your launch directory with a small environment, closed stdin and a 120-second timeout. Scripts in `$KOJI_TMP` persist between commands until session exit. Workspace edits persist after exit.
- Command output goes to the API. Koji sends up to 8 KiB of merged output per call and keeps larger logs in scratch for selective reads. Disk use is not capped. The exact API key is checked before sending, but other secrets are not automatically filtered.
- The conversation stays in process memory and is replayed with `store: false`. This does not guarantee zero provider retention. Usage totals include replayed tokens reported by completed responses.

## Develop

```bash
python3 -B -m unittest discover -s tests -v
```

Tests run offline with simulated model responses and real Bash. See the [design](docs/design.md), [delivery plan](docs/plan.md) and [agent guide](AGENTS.md).
