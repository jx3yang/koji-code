# koji-code

Koji is a terminal coding agent for Linux, WSL and native Windows. It can run commands, send a focused task to a fresh worker, coordinate a team, or test competing solutions against a baseline. Koji is a native Rust executable. Python is not required.

[Quick start](#start) · [Architecture](#how-koji-works) · [Agent](#agent) · [Zerg](#zerg) · [Offline demo](#operation-second-hatchery) · [Cook](#cook) · [Model routing](#worker-models-and-effort) · [Screenshots and steering](#terminal-and-recovery) · [Resume](#resume)

## Start

**Koji runs Bash commands as your user without asking by default.** Use `--ask` to review commands and delegations before they run, as in this first task. A request like “do not edit files” is not a permission boundary.

### Install

Download a Windows x86-64, Linux x86-64 or Linux ARM64 package from a successful [Native Koji build](https://github.com/jx3yang/koji-code/actions/workflows/native.yml). Extract the artifact, verify the inner archive against its `.sha256` file and unpack it. Run the extracted `koji-code.exe` or `koji-code` directly. Windows uses the built-in Windows PowerShell 5.1. Linux requires Bash and OpenSSL 3.

For source builds, install current stable Rust and Cargo. Run `cargo build --locked --release` after updating the checkout. The launchers below use `target/release` and preserve your working directory. Alternatively, `cargo install --locked --path .` puts the executable on your Cargo path.

### Failure diagnostics

Koji writes local metadata to `~/.koji-logs/errors.jsonl` and rotates at 2 MiB. Correlate rows by PID and Unix milliseconds. I/O diagnostics include the source location, error kind and OS code when available. Bridge failures include the reason category. Turn failures include session ID, status and active worker. Logging is best effort and never resubmits commands.

On Windows use `Get-Content "$HOME\.koji-logs\errors.jsonl" -Tail 20 -Wait` after the first failure.

### Windows PowerShell

For a source build, install Git for Windows, Rust (MSVC) and Visual Studio C++ Build Tools with the Windows SDK. From the repository root:

```powershell
cargo build --release --locked
.\koji-code.cmd auth
.\koji-code.cmd doctor
.\koji-code.cmd --ask
```

Use `.\koji-code.cmd` wherever the examples show `./koji-code`. Commands run through Windows PowerShell with profiles disabled. The protocol retains the tool name `bash` for compatibility. Use `$env:KOJI_TMP` for scratch files. Use `/paste` for multiline input and `/image` for a screenshot, then type your question or submit an empty line to discard it. While Koji works, type a correction and press Enter to steer, or press Ctrl-G to pause. At an approval prompt only a fresh F8 approves.

Run `auth` after moving from WSL unless you set `OPENAI_API_KEY`. Windows encrypts saved credentials and checkpoints with your account's DPAPI key. WSL history does not migrate automatically. Keep your profile, state and temporary folders private.

### Linux and WSL

For a source build install a C compiler, `pkg-config` and OpenSSL development headers (`libssl-dev` on Ubuntu), then run:

```bash
git clone https://github.com/jx3yang/koji-code.git
cd koji-code
cargo build --release --locked
./koji-code auth
./koji-code doctor
./koji-code --ask run "Check the test suite and explain one gap. Do not edit files."
```

Paste your OpenAI **API** key at the hidden prompt. The CLI stores it in a plaintext file at `~/.config/koji-code/api_key` with permissions 0600 inside a 0700 directory. Running `auth` again replaces it. An exported `OPENAI_API_KEY` takes precedence. Keep credentials out of the checkout, chat, and command arguments. The CLI does not load .env files.

`auth` and `doctor` are offline. The doctor checks local setup without validating the key with OpenAI. By default tasks use the [Responses API](https://developers.openai.com/api/docs/quickstart) and consume the API project's credits or paid balance. Model access is required. Koji does not use your signed-in Codex quota.

To use any checkout as your workspace, start the executable from that directory.

```bash
cd ~/Projects/llama.cpp
~/Projects/koji-code/koji-code
```

### Local Qwen4 with Basalt

Start Basalt with the model alias `qwen4`, host `127.0.0.1` and port `18212`. Wait for weights to load. From your project folder, run the Windows launcher with the local flag.

```powershell
C:\Projects\koji-code\koji-code.cmd --basalt
C:\Projects\koji-code\koji-code.cmd --basalt sessions
C:\Projects\koji-code\koji-code.cmd --basalt resume
```

Use your checkout path. On Linux use `./koji-code --basalt`. Local chat and workers use the same Qwen4 model. Chat settings and sessions are separate from OpenAI. Always pass `--basalt` for local use. The flag needs no API key and has no cloud fallback. Only use a trusted local server because Koji runs commands automatically by default. Add `--ask` to review commands or `--no-auto` for Bash alone. The offline `--basalt doctor` check does not test inference. Nightwire can select the local Qwen4 bridge.

### Long tasks on Basalt

Local chat and workers automatically budget their own context. Watch the estimated input in the terminal or use `/usage`. A compacted request keeps your instructions and recent results while the local checkpoint retains the recorded history. For large projects use `/zerg` to split distinct assignments into fresh worker contexts. Local inference runs one worker at a time.

From the same workspace, inspect saved sessions without contacting a model. Replace the example reference with one printed by history or task.

```powershell
C:\Projects\koji-code\koji-code.cmd --basalt task
C:\Projects\koji-code\koji-code.cmd --basalt history "parser"
C:\Projects\koji-code\koji-code.cmd --basalt evidence latest@3
```

For workers use `ID@STEP@N` while the step history is available. Search scans private checkpoints and shows up to ten matches. Recorded text may include sensitive output. Scratch paths can expire. Use a short trusted handoff with `--basalt resume --from-file HANDOFF.md` if your user messages alone outgrow the window. Compaction can lose details. Verify prior work against the repository before repeating an edit.

## How Koji works

Koji runs in the directory where you launch it. The main model can answer directly or call one of four native tools at a time: `bash(command)`, `agent(task, tier)`, `zerg(task)` or `cook(task)`. After each result, it can check the evidence, take another step or answer you.

![Astra can answer directly or propose a tool. Approved calls return bounded output or a report to the conversation.](docs/diagrams/architecture.svg)

**The shell** is the only tool that runs shell commands. Each call starts a fresh shell. If no installed command fits, Koji can write a focused script in `$KOJI_TMP` and reuse it across calls. The three delegation tools take task descriptions, not shell syntax.

Child agents can use Bash but cannot delegate through the tool interface. The main conversation waits for a delegated report. `--ask` lets you review each proposed delegation and each Bash command separately. `--no-auto` removes delegation tools from main chat without changing Bash approvals. Explicit modes still work.

## Project modes

In chat or `./koji-code run`, ask for a mode by name or let Koji choose. To guarantee a mode, use its CLI or slash command. Here are three ways to approach the same slow parser:

| Your question | Mode | What carries forward` |
| --- | --- | --- |
| Where does the parser spend time` | [Agent](#agent) | One worker's report |
| Can we change the parser without breaking callers` | [Zerg](#zerg) | Direct prerequisite reports, then an integration review |
| How much faster can we make it` | [Cook](#cook) | The baseline, trials and findings in one conversation |

### Agent

Use `/agent TASK` for a focused investigation. State the goal and constraints in the assignment because the worker **does not inherit the parent chat**.

```bash
./koji-code agent --tier small "Trace the parser entry point and identify repeated work. Cite file locations. Do not edit."
```

![The main conversation sends a task and tier to a fresh worker. The worker uses Bash and returns only its final report.](docs/diagrams/agent.svg)

The worker gets a separate conversation and scratch directory, but **shares the checkout**. Its file edits are visible to the parent. An explicit Agent command goes straight to the worker without a planning request.

### Zerg

Use `/zerg TASK` when work can be split into independently verifiable parts. The **Overmind** (planner) sees prior chat and assigns each task a [worker tier](#worker-models-and-effort), a role and any prerequisites. For example, a parser change could follow this plan:

```bash
./koji-code zerg "Remove repeated parsing, preserve the public API, and verify backward compatibility."
```

![The Overmind splits a parser change into parallel reads, an exclusive edit and verification. Failure blocks the dependent edit but not independent work. The Cerebrate checks the result.](docs/diagrams/zerg.svg)

Zerg uses StarCraft names for the roles you see in the terminal. The number after a worker’s name is its task ID, not its model tier.

| Role | Responsibility |
| --- | --- |
| Overmind | Plans the work and assigns dependencies and model tiers. |
| Overlord (`read`) | Scouts the codebase and reports findings without editing. |
| Drone (`edit`) | Makes changes while other workers wait. |
| Overseer (`verify`) | Independently checks prerequisite work and reports `PASS` or `FAIL`. |
| Cerebrate | Reviews the integrated checkout against the original goal and delivers the final report. |

- **Concurrency:** A plan contains up to eight tasks. Up to three independent read or verification **model requests** can overlap. Bash commands and approvals stay serial. Edits run exclusively.
- **Context:** Each worker starts fresh with the goal, its assignment and reports from direct prerequisites. Workers do not inherit one another's transcripts. The Cerebrate starts fresh with the goal, plan and reports.
- **Failure:** Failed checks block dependent work, not unrelated branches. Read the report for failed or blocked tasks even if the CLI exits normally.

#### Operation: Second Hatchery

![A Zerg Overlord drifts across a copper moon above a spined Hatchery and a field of blue mineral crystals.](docs/diagrams/second-hatchery.svg)

**StarCraft-inspired offline demo.** Establish a second base before the Terran patrol returns. From the repository root, run either mission without an API key:

```bash
./koji-code demo                 # 350 minerals: expand
./koji-code demo --minerals 250  # 50 minerals short: hold position
```

The Overmind dispatches two Overlords in parallel: one scouts the expansion site, the other checks the mineral reserve. With at least 300 minerals, a Drone morphs into a Hatchery and an Overseer checks for larvae. Otherwise, Koji blocks both tasks and the Cerebrate reports how much more to mine.

The demo uses Koji’s real Zerg scheduler with scripted model responses. It makes no API requests, runs no Bash commands and keeps the mission state in memory.

### Cook

Use `/cook TASK` when you need to compare alternatives against a measurable baseline. Unlike Zerg, Cook keeps **one conversation and scratch directory** across three high-effort passes.

```bash
./koji-code --ask cook --max-turns 30 "Reduce parser startup time by 5x without changing its output."
```

![Measure a baseline, compare approaches, then test the chosen solution and report measured changes. All passes share one conversation.](docs/diagrams/cook.svg)

Each pass can take multiple model requests. The final pass can refine and retest the solution within the remaining budget. The default **100× is a target, not a guarantee**. Specify a different target or give a qualitative goal such as “make setup work from a clean checkout.” For qualitative work, Koji defines acceptance checks and reports the results.

All three modes consume API requests. `--max-turns` covers the whole task, including planning, workers and verification, with a fresh budget on continuation. Read-only roles are instructions, **not a sandbox**. See [what runs](#what-runs) before approving commands.

### Worker models and effort

The Overmind assesses each node separately. For `agent` calls, the main model chooses the tier as part of the call. Both are instructed to pick the smallest capable tier. Koji maps the chosen tier to a model and reasoning effort without an extra classification request.

![The main model, Overmind or explicit Agent command selects a tier. Tiny routes to Nano, small to Mini, medium and large to Astra.](docs/diagrams/routing.svg)

| Tier | Model | Reasoning effort | Typical assignment |
| --- | --- | --- | --- |
| `tiny` | `gpt-5-nano` | low | Locate a definition or list matching files |
| `small` | `gpt-5-mini` | low | Run routine checks or make a localized edit |
| `medium` | `gpt-6.3-astra` | medium | Trace behavior across several files |
| `large` | `gpt-6.3-astra` | high | Diagnose an intermittent failure or review a risky change |

To bypass planning, use `./koji-code agent --tier tiny "Locate the CLI entry point"` or `/agent --tier small Run the parser tests and summarize failures`. Explicit Agent commands default to `medium`. Koji displays the model and effort at dispatch. Your API project needs access to the selected models; Koji does not silently switch models on failure. Zerg planning, final integration and Cook use Astra at high effort.

## Main chat settings

The native CLI sends **medium** reasoning effort and low text verbosity by default. The idle status bar shows the current preferences; progress and notices temporarily replace it. Use these commands at the idle prompt. They apply to the next main chat request without clearing history, including Nightwire turns in the same workspace. Explicit bridge model and effort selections take precedence. Delegated worker tiers retain their own settings.

| Command | Values |
| --- | --- |
| `/model ID` | Model ID, e.g. `gpt-6.3-astra` |
| `/effort LEVEL` | `none`, `minimal`, `low`, `medium`, `high`, `xhigh`, or `default` to omit effort |
| `/verbosity LEVEL` | `low`, `medium`, `high` |
| `/stream STATE` | `on` or `off` (interactive terminal only) |
| `/max-tokens N` | Output cap ≥16, including reasoning tokens; `default` removes it |
| `/service-tier TIER` | `auto`, `default`, `flex`, `priority`, or `unset` to omit the field |
| `/timeout SECONDS` | 1–86400, default 180 |

`/settings` prints all preferences. `/settings save` writes workspace defaults alongside private sessions for future native chat, run and resume invocations. `/settings reset` restores built-in defaults in memory; save again to persist the reset. Model support varies; the API validates combinations. Model and service tier changes can affect cost.

## Terminal and recovery

Start `./koji-code` (or `./koji-code --ask`) for interactive chat. Answers render as terminal Markdown, including tables, lists, quotes, links and fenced code with colored diffs. Main chat streams a rolling preview above the input line. Only the completed answer stays in the transcript. `NO_COLOR=1` disables styling; redirect stdout for plain Markdown.

**Paste a screenshot.** Copy a screenshot, then press **Alt-V** at `koji ›`, including while Koji is working. Ctrl-V also works if your terminal forwards it. On WSL2, Windows Terminal may reserve Ctrl-V for text paste. If your terminal intercepts both shortcuts, type `/image` and press Enter at the idle prompt instead. Add your question beside `[Image #1]` and press Enter to send. Delete the marker before submitting to omit the image. Use your terminal's usual text paste shortcut (often Ctrl-Shift-V) for text.

Screenshot paste supports clipboard PNGs up to 10 MiB each via `wl-paste` (Wayland, package `wl-clipboard`), `xclip` (X11), or Windows PowerShell (Windows or WSL). Only this feature needs a clipboard helper. Submitted images go to the API, count toward usage, and persist in checkpoints for replay. Crop out sensitive information first.

**Steer while Koji works.** Type a correction like `Skip the refactor. Just write a failing test.` and press Enter while the spinner is visible. Koji echoes your correction when it takes effect. You can send multiple corrections or leave an unfinished draft for the next prompt. Long drafts wrap across rows without inserting newlines. If the draft exceeds the terminal height, the visible rows follow the cursor. In the default compact view, your draft stays visible as Koji switches between thinking and running commands.

- During thinking, Enter interrupts the local wait immediately. Koji discards the entire superseded round, checkpoints your messages in order and starts a new request with the updated conversation. It cannot edit a request already sent to the API. Interrupted requests count toward the turn limit and may still be billed even if usage totals are unavailable.
- During Bash, corrections queue until the command finishes or hits its timeout. Koji records the result first; changes are not rolled back.
- Steering during Agent, Zerg or Cook stops the remaining plan and returns control to the main conversation. Use a new mode command at idle to start a fresh plan. While busy, input is conversation text, not slash commands.
- Steering needs an interactive terminal on Windows, Linux or WSL. Single-task commands, pipes and `TERM=dumb` do not use the live composer. Input is only persistent after handoff to the conversation thread.
- On Linux and WSL, at an approval prompt, type a fresh `y` or `yes` and Enter to approve. The prompt does not use history, queued text or bracketed paste.

**Recover without restarting.** Press **Ctrl-G** during thinking to stop waiting and return to the prompt with your draft intact. During Bash, the pause takes effect after the result is saved. A lost connection or a model round exceeding the configured deadline (default **180 seconds total**), including streaming time, also pauses the task. Koji saves a checkpoint and discards all proposals from that round. Type `/continue` to retry with a fresh request budget, or give new instructions in main chat. A paused delegation requires `/continue` or `/clear`. There are no automatic retries. Single-task commands exit with code 2 on pause; use `./koji-code resume`.

Edit your prompt with the arrow keys and recall prompts with ↑ and ↓. Tab completes slash commands. Bracketed paste keeps multiple lines together in compatible terminals. Use `/paste` followed by text and a final `/end` line for explicit multiline input. `/usage` displays token totals. `/exit` leaves a checkpoint and `/clear` removes the current conversation and its checkpoint.

**There is no request limit by default.** Each step can consume more API credits. Ctrl-C stops the process. Set an optional limit with `./koji-code --max-turns 20` or `./koji-code run --max-turns 20 "your task"`. Reaching that limit leaves the last command unexecuted. Interactive mode accepts `/continue` and single-task mode exits with code 2. A request limit is not a dollar cap.

## Automatic context compaction

GPT-6.3 Astra requests ask OpenAI to [compact the active context](https://developers.openai.com/api/docs/guides/compaction/) at **250,000 tokens**. This is not the cumulative `/usage` count, an output limit or a hard ceiling. The server measures the rendered context. Koji reports a compaction when a completed response returns an encrypted summary. Future requests replay that summary and subsequent items instead of the full earlier conversation. Keep exact details you rely on in project files; a summary can omit details.

The full local session transcript stays intact across compaction and resume. Older, large Bash results are still shortened separately during replay. Basalt and other model families keep their existing behavior; Koji does not send them the Astra compaction setting.

## Resume

Koji prints a **session ID** at startup and a ready-to-copy resume command when you exit a saved session. Type `/session` at the idle prompt to see the ID again. From the **same working directory**, run:

```bash
./koji-code sessions           # List IDs and local save times, newest first
./koji-code resume             # Continue the latest saved conversation
./koji-code resume SESSION_ID  # Replace SESSION_ID with the full 32-character ID
```

`sessions` works offline without an API key and does not display conversation contents. Existing checkpoints already have IDs. Resuming keeps the same ID; `/clear` deletes the current checkpoint and assigns a new ID. A new session appears in the list after its first checkpoint.

Interrupted tasks continue immediately and may incur API charges. Completed sessions open for a follow-up. To import trusted task notes from before checkpointing was available, use `./koji-code resume --from-file ./notes.md`. This sends the notes as a new prompt. Check the notes before running them with automatic Bash execution.

All conversations, including active mode steps, are saved as private JSON (encrypted on Windows) under `~/.local/state/koji-code/` or `$XDG_STATE_HOME/koji-code/`. They include prompts, tool results and usage totals. Checkpoints persist until removed. Use `/continue` after a pause or `resume` after exiting to finish pending steps without rerunning completed ones. Scratch files can expire between continuations. Verify the workspace when resuming a task interrupted during a command. Koji enables `--ask` for uncertain outcomes.

## What runs

- Bash commands **run automatically** by default. In a terminal, Koji shows the running command on one temporary status line, then groups completed commands into a muted count, elapsed time and any failures between answers. Type `/tools` at idle to inspect the last task’s commands and exit statuses locally without rerunning them. This list resets on a new task, continuation, `/clear` or exit. Use `./koji-code --verbose` to see individual previews as they run. Redirected stderr and dumb terminals retain individual previews.
- `--ask` always displays the full command before approval. Use `./koji-code --ask` or `./koji-code --ask run "your task"` to require confirmation for each command. Approve with F8 on Windows or `y` or `yes` and Enter on Linux and WSL. Ctrl-C stops the session.
- Bash runs as your user with filesystem and network access. **There is no OS sandbox.** Check scripts, file paths and output before approving. A command can still read secrets from disk. Use an isolated account or container for untrusted code.
- Each command starts in your launch directory with a small environment, closed stdin and a 120-second timeout. Koji passes through `GODEBUG` if set. For example, `GODEBUG=netedns0=0 ./koji-code` disables EDNS0 for Go tools such as `gh` in that session. Scripts in `$KOJI_TMP` persist between commands until session exit. Workspace edits persist after exit.
- Command output goes to the API. Koji sends up to 8 KiB of merged output per call and keeps larger logs in scratch for selective reads. Disk use is not capped. The exact API key is checked before sending, but other secrets are not automatically filtered.
- The conversation is replayed with `store: false`. This does not guarantee zero provider retention. Usage totals include replayed tokens reported by completed responses.

## Develop

```bash
cargo fmt --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
cargo test --locked --test parity -- --ignored
cargo test --locked --release --lib replay_cost -- --ignored --nocapture
```

The regular tests use scripted responses and the native shell. Only the optional parity test needs Python 3.11+ and Git history (`git fetch origin tag python-reference` for a shallow clone). It imports the frozen reference from a temporary Git archive, compares request payloads across tiers and round-trips an isolated session. The last command measures local serialization on synthetic histories, not model latency.

See [design](docs/design.md), [acceptance checks](docs/plan.md), [Nightwire and rollback](rust/README.md) and [agent guide](AGENTS.md).
