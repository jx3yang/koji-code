# koji-code

Koji is a terminal coding agent for Linux and WSL. It can run commands, send a focused task to a fresh worker, coordinate a team, or test competing solutions against a baseline. It needs only Python 3.11+ and Bash to run.

[Quick start](#start) · [Architecture](#how-koji-works) · [Agent](#agent) · [Swarm](#swarm) · [Cook](#cook) · [Model routing](#worker-models-and-effort) · [Screenshots and steering](#terminal-and-recovery) · [Resume](#resume)

## Start

**Koji runs Bash commands as your user without asking by default.** Use `--ask` to review commands and delegations before they run, as in this first task. A request like “do not edit files” is not a permission boundary.

From a fresh terminal:

```bash
git clone https://github.com/jx3yang/koji-code.git
cd koji-code
./koji-code auth
./koji-code doctor
./koji-code --ask run "Check the test suite and explain one gap. Do not edit files."
```

Paste your OpenAI **API** key at the hidden prompt. The CLI stores it in a plaintext file at `~/.config/koji-code/api_key` with permissions 0600 inside a 0700 directory. Running `auth` again replaces it. An exported `OPENAI_API_KEY` takes precedence. Keep credentials out of the checkout, chat, and command arguments. The CLI does not load .env files.

`auth` and `doctor` are offline. The doctor checks local setup without validating the key with OpenAI. Real tasks use the [Responses API](https://developers.openai.com/api/docs/quickstart) and consume the API project's credits or paid balance. Model access is required. Koji does not use your signed-in Codex quota.

To use any checkout as your workspace, start the executable from that directory.

```bash
cd ~/Projects/llama.cpp
~/Projects/koji-code/koji-code
```

## How Koji works

Koji runs in the directory where you launch it. The main model can answer directly or call one of four native tools at a time: `bash(command)`, `agent(task, tier)`, `swarm(task)` or `cook(task)`. After each result, it can check the evidence, take another step or answer you.

```mermaid
flowchart TD
    User["Your task or correction"] --> Main["Main conversation · Astra"]
    Main -->|Ready| Answer["Answer in the terminal"]
    Main -->|Tool call| Gate{"Approval policy"}
    Gate -->|Denied| Main
    Gate -->|Allowed| Dispatch{"Which tool?"}
    Dispatch --> Bash["Bash · run a command"]
    Dispatch --> Agent["Agent · one worker"]
    Dispatch --> Swarm["Swarm · coordinated tasks"]
    Dispatch --> Cook["Cook · three passes"]
    Bash --> Result["Bounded output or report"]
    Agent --> Result
    Swarm --> Result
    Cook --> Result
    Result --> Main
```

**Bash** is the only tool that runs shell commands. Each call starts a fresh shell. If no installed command fits, Koji can write a focused script in `$KOJI_TMP` and reuse it across calls. The three delegation tools take task descriptions, not shell syntax.

Child agents can use Bash but cannot delegate through the tool interface. The main conversation waits for a delegated report. `--ask` lets you review each proposed delegation and each Bash command separately. `--no-auto` removes delegation tools from main chat without changing Bash approvals. Explicit modes still work.

## Project modes

In chat or `./koji-code run`, ask for a mode by name or let Koji choose. To guarantee a mode, use its CLI or slash command. Here are three ways to approach the same slow parser:

| Your question | Mode | What carries forward? |
| --- | --- | --- |
| Where does the parser spend time? | [Agent](#agent) | One worker's report |
| Can we change the parser without breaking callers? | [Swarm](#swarm) | Direct prerequisite reports, then an integration review |
| How much faster can we make it? | [Cook](#cook) | The baseline, trials and findings in one conversation |

### Agent

Use `/agent TASK` for a focused investigation. State the goal and constraints in the assignment because the worker **does not inherit the parent chat**.

```bash
./koji-code agent --tier small "Trace the parser entry point and identify repeated work. Cite file locations. Do not edit."
```

```mermaid
sequenceDiagram
    participant M as Main conversation
    participant W as Fresh worker
    participant B as Bash
    M->>W: Self-contained task and tier
    loop Until the worker has evidence
        W->>B: Inspect files or run checks
        B-->>W: Command result
    end
    W-->>M: Final report, not the tool transcript
```

The worker gets a separate conversation and scratch directory, but **shares the checkout**. Its file edits are visible to the parent. An explicit Agent command goes straight to the worker without a planning request.

### Swarm

Use `/swarm TASK` when work can be split into independently verifiable parts. The planner sees prior chat and assigns each task a [worker tier](#worker-models-and-effort), a role and any prerequisites. For example, a parser change could follow this plan:

```bash
./koji-code swarm "Remove repeated parsing, preserve the public API, and verify backward compatibility."
```

```mermaid
flowchart TD
    Plan["Planner · goal and prior chat"] --> A["Read · trace callers"]
    Plan --> B["Read · find compatibility tests"]
    Plan --> C["Read · review documented behavior"]
    A --> Edit["Edit · remove repeated parsing"]
    B --> Edit
    Edit --> Check{"Verify · run compatibility tests"}
    Check -->|PASS| Follow["Edit · update the example"]
    Check -->|FAIL| Block["Block dependent edit"]
    Follow --> Review["Fresh integration reviewer"]
    Block --> Review
    C --> Review
    Review --> Report["One report with evidence and unresolved issues"]
```

- **Concurrency:** A plan contains up to eight tasks. Up to three independent read or verification **model requests** can overlap. Bash commands and approvals stay serial. Edits run exclusively.
- **Context:** Each worker starts fresh with the goal, its assignment and reports from direct prerequisites. Workers do not inherit one another's transcripts. The final reviewer starts fresh with the goal, plan and reports.
- **Failure:** Failed checks block dependent work, not unrelated branches. The reviewer checks the integrated checkout. Read the report for failed or blocked tasks even if the CLI exits normally.

### Cook

Use `/cook TASK` when you need to compare alternatives against a measurable baseline. Unlike Swarm, Cook keeps **one conversation and scratch directory** across three high-effort passes.

```bash
./koji-code --ask cook --max-turns 30 "Reduce parser startup time by 5x without changing its output."
```

```mermaid
flowchart TD
    Goal["Goal and constraints"] --> Baseline["1. Measure · establish a baseline before editing"]
    Baseline --> Trials["2. Experiment · compare approaches and implement"]
    Trials --> Verify["3. Challenge · check regressions and remeasure"]
    Verify --> Report["Before and after, tradeoffs and unmet goals"]
```

Each pass can take multiple model requests. The final pass can refine and retest the solution within the remaining budget. The default **100× is a target, not a guarantee**. Specify a different target or give a qualitative goal such as “make setup work from a clean checkout.” For qualitative work, Koji defines acceptance checks and reports the results.

All three modes consume API requests. `--max-turns` covers the whole task, including planning, workers and verification, with a fresh budget on continuation. Read-only roles are instructions, **not a sandbox**. See [what runs](#what-runs) before approving commands.

### Worker models and effort

The Swarm planner assesses each node separately. For `agent` calls, the main model chooses the tier as part of the call. Both are instructed to pick the smallest capable tier. Koji maps the chosen tier to a model and reasoning effort without an extra classification request.

```mermaid
flowchart LR
    Main["Main model · one assignment"] --> Tier{"Worker tier"}
    Plan["Swarm planner · each node"] --> Tier
    CLI["Explicit Agent · --tier"] --> Tier
    Tier -->|tiny| Nano["GPT-5 Nano · low"]
    Tier -->|small| Mini["GPT-5 Mini · low"]
    Tier -->|medium| Standard["GPT-6.3 Astra · medium"]
    Tier -->|large| Hard["GPT-6.3 Astra · high"]
```

| Tier | Model | Reasoning effort | Typical assignment |
| --- | --- | --- | --- |
| `tiny` | `gpt-5-nano` | low | Locate a definition or list matching files |
| `small` | `gpt-5-mini` | low | Run routine checks or make a localized edit |
| `medium` | `gpt-6.3-astra` | medium | Trace behavior across several files |
| `large` | `gpt-6.3-astra` | high | Diagnose an intermittent failure or review a risky change |

To bypass planning, use `./koji-code agent --tier tiny "Locate the CLI entry point"` or `/agent --tier small Run the parser tests and summarize failures`. Explicit Agent commands default to `medium`. Koji displays the model and effort at dispatch. Your API project needs access to the selected models; Koji does not silently switch models on failure. Swarm planning, final integration and Cook use Astra at high effort.

## Terminal and recovery

Start `./koji-code` (or `./koji-code --ask`) for interactive chat. Answers render as terminal Markdown, including tables, lists, quotes, links and fenced code with colored diffs. Main chat streams a rolling preview above the input line. Only the completed answer stays in the transcript. `NO_COLOR=1` disables styling; redirect stdout for plain Markdown.

**Paste a screenshot.** Copy a screenshot, then press **Alt-V** at `koji ›`, even while Koji is working. Ctrl-V also works if your terminal forwards it. On WSL2, Windows Terminal may reserve Ctrl-V for text paste. If your terminal intercepts both shortcuts, type `/image` and press Enter at the idle prompt instead. Add your question beside `[Image #1]` and press Enter to send. Delete the marker before submitting to omit the image. Use your terminal's usual text paste shortcut (often Ctrl-Shift-V) for text.

Screenshot paste supports clipboard PNGs up to 10 MiB each via `wl-paste` (Wayland, package `wl-clipboard`), `xclip` (X11), or Windows PowerShell (WSL). Only this feature needs a clipboard helper. Submitted images go to the API, count toward usage, and persist in plaintext checkpoints for replay. Crop out sensitive information first.

**Steer while Koji works.** Type a correction like `Skip the refactor. Just write a failing test.` and press Enter while the spinner is visible. Koji echoes your correction when it takes effect. You can send multiple corrections or leave an unfinished draft for the next prompt. In the default compact view, your draft stays visible as Koji switches between thinking and running commands.

- During thinking, Enter interrupts the local wait immediately. Koji discards the entire superseded round, checkpoints your messages in order and starts a new request with the updated conversation. It cannot edit a request already sent to the API. Interrupted requests count toward the turn limit and may still be billed even if usage totals are unavailable.
- During Bash, corrections queue until the command finishes or hits its timeout. Koji records the result first; changes are not rolled back.
- Steering during Agent, Swarm or Cook stops the remaining plan and returns control to the main conversation. Use a new mode command at idle to start a fresh plan. While busy, input is conversation text, not slash commands.
- Steering needs an interactive terminal with Readline. Single-task commands, pipes and `TERM=dumb` do not use the live composer. Input is only persistent after handoff to the conversation thread.
- At an approval prompt, type a fresh `y` or `yes` and Enter to approve. The prompt does not use history, queued text or bracketed paste.

**Recover without restarting.** Press **Ctrl-G** during thinking to stop waiting and return to the prompt with your draft intact. During Bash, the pause takes effect after the result is saved. A lost connection or a model round exceeding **180 seconds total**, including streaming time, also pauses the task. Koji saves a checkpoint and discards all proposals from that round. Type `/continue` to retry with a fresh request budget, or give new instructions in main chat. A paused delegation requires `/continue` or `/clear`. There are no automatic retries. Single-task commands exit with code 2 on pause; use `./koji-code resume`.

Edit your prompt with the arrow keys and recall prompts with ↑ and ↓. Tab completes slash commands. Bracketed paste keeps multiple lines together in compatible terminals. Use `/paste` followed by text and a final `/end` line for explicit multiline input. `/usage` displays token totals. `/exit` leaves a checkpoint and `/clear` removes the current conversation and its checkpoint.

**There is no request limit by default.** Each step can consume more API credits. Ctrl-C stops the process. Set an optional limit with `./koji-code --max-turns 20` or `./koji-code run --max-turns 20 "your task"`. Reaching that limit leaves the last command unexecuted. Interactive mode accepts `/continue` and single-task mode exits with code 2. A request limit is not a dollar cap.

## Resume

Run the following from the same working directory to resume the most recently saved conversation.

```bash
./koji-code resume
```

Interrupted tasks continue immediately and may incur API charges. Completed sessions open for a follow-up. To import trusted task notes from before checkpointing was available, use `./koji-code resume --from-file ./notes.md`. This sends the notes as a new prompt. Check the notes before running them with automatic Bash execution.

All conversations, including active mode steps, are saved as private plaintext JSON under `~/.local/state/koji-code/` or `$XDG_STATE_HOME/koji-code/`. They include prompts, tool results and usage totals. Checkpoints persist until removed. Use `/continue` after a pause or `resume` after exiting to finish pending steps without rerunning completed ones. Scratch files can expire between continuations. Verify the workspace when resuming a task interrupted during a command. Koji enables `--ask` for uncertain outcomes.

## What runs

- Bash commands **run automatically** by default. In a terminal, Koji shows the running command on one temporary status line, then groups completed commands into a muted count, elapsed time and any failures between answers. Type `/tools` at idle to inspect the last task’s commands and exit statuses locally without rerunning them. This list resets on a new task, continuation, `/clear` or exit. Use `./koji-code --verbose` to see individual previews as they run. Redirected stderr and dumb terminals retain individual previews.
- `--ask` always displays the full command before approval. Use `./koji-code --ask` or `./koji-code --ask run "your task"` to require confirmation for each command. In that mode only `y` or `yes` approves execution. Ctrl-C stops the session.
- Bash runs as your user with filesystem and network access. **There is no OS sandbox.** Check scripts, file paths and output before approving. A command can still read secrets from disk. Use an isolated account or container for untrusted code.
- Each command starts in your launch directory with a small environment, closed stdin and a 120-second timeout. Koji passes through `GODEBUG` if set. For example, `GODEBUG=netedns0=0 ./koji-code` disables EDNS0 for Go tools such as `gh` in that session. Scripts in `$KOJI_TMP` persist between commands until session exit. Workspace edits persist after exit.
- Command output goes to the API. Koji sends up to 8 KiB of merged output per call and keeps larger logs in scratch for selective reads. Disk use is not capped. The exact API key is checked before sending, but other secrets are not automatically filtered.
- The conversation is replayed with `store: false`. This does not guarantee zero provider retention. Usage totals include replayed tokens reported by completed responses.

## Develop

```bash
python3 -B -m unittest discover -s tests -v
```

Tests run offline with simulated model responses and real Bash. See the [design](docs/design.md), [delivery plan](docs/plan.md) and [agent guide](AGENTS.md).
