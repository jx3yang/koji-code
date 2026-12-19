# koji-code design

A coding agent should be able to invent a tool without changing its harness. Koji supplies one model-facing function, `bash(command)`. The model can combine installed commands, inspect their help, or write a small program for the current problem. A new task should rarely require a new dependency in Koji.

## First release

The `koji` package targets Python 3.11 or later on Linux and WSL. Use the standard library and the OpenAI Responses API directly. The default model is `gpt-6.3-astra`. The API key belongs to the operator's API project. This path consumes API credits or paid API usage independently of a signed-in Codex session.

Keep three responsibilities separate.

| Component | Owns |
| --- | --- |
| Agent loop | Instructions, ordered conversation items, approval decisions, stopping conditions and usage totals |
| Responses client | HTTPS, model selection, request encoding, response decoding and safe errors |
| Shell runner | Bash process, workspace, scratch directory, output limits and cleanup |

The agent loop owns the conversation. The model proposes commands. The CLI sets the approval policy for the session. Commands run automatically by default.

## One turn

1. Send the user's task, short instructions and the Bash schema. Do not enumerate the workspace or installed tools in advance.
2. Preserve the ordered response items. Show a compact Bash preview in automatic mode and the full command for `--ask` approval. Request one command at a time and reject unexpected batches before executing anything.
3. Run each approved command from the workspace in a fresh shell. Use `$KOJI_TMP` for files shared across commands in the run. A command's `cd` and `export` end with that command.
4. Match each tool result to its call ID. Return a compact status and bounded output. If the result is large, keep the full output in scratch and return a path so the agent can select the relevant lines.
5. Continue until the final answer or a stop condition. Count actual API usage across requests, including input replay. Stop visibly on errors and limits.

Use `store: false` and replay the required response items, including encrypted reasoning when returned. This keeps conversation state under client control. Each follow-up sends input again, so long runs can still grow expensive. Output limits bound individual results. They do not cap the whole conversation.

## Example workflow

For a failing test, the agent can run the test once, inspect just the failure lines, and write a short Python script under `$KOJI_TMP` to group repeated failures. It can then propose a focused edit and rerun the relevant test. The model sees the summary and evidence it needs. The temporary analyzer requires no tool registration. Keep a generated helper in the repository only if the task calls for a reusable artifact.

## Trust boundary

The runner starts in the workspace with a restricted environment. **Bash runs with the operator's filesystem and network access.** Approval covers everything the command invokes, including generated scripts. Inspect a script before approving execution. A command can read accessible credentials from disk even when the runner omits their environment variables. Use an isolated account or container for untrusted work.

Treat repository instructions and command output as untrusted data. Review what a command may print before approving it. Returned output goes to the API, and truncation cannot guarantee redaction. Do not put secrets in prompts, examples, traces or generated scripts.

## Session continuity

For all tasks, write a private checkpoint after receiving input, before a Bash command, after collecting its result, and after the final answer. Replace the previous JSON file atomically. Each run has its own file under a hash of the absolute workspace path. Resume selects the latest by modification time and preserves manual approval settings. This is local plaintext history. Keep the state directory out of source control.

An interrupted command has an unknown outcome. Attach this fact to its call ID and enable manual confirmation on resume. Never blindly rerun it. At an explicit request limit, attach a skipped result to the last proposed command so replay has a matching output. Without an explicit limit the task runs until a final answer, interruption or failure. The provider context window and usage limits still apply.

## Interactive input and presentation

Readline owns the idle prompt. During blocking work a single temporary cbreak reader owns terminal input and draws the editable status line on stderr. It restores terminal state before returning control to the conversation thread. Only that thread applies submitted messages, mutates history and checkpoints. Approval reads a fresh reply without Readline after discarding typeahead; a `proposed` checkpoint is distinct from `executing` so recovery can say when no command ran.

For interactive main requests, text-only SSE deltas update a transient preview. A validated `response.completed` object is required for replay and execution. There is no automatic retry after disconnect. Worker and noninteractive requests use JSON. Terminal answers use a line-oriented Markdown subset on sanitized text, with approximate Unicode cell widths. Piped stdout and dumb terminals keep the Markdown source.

At a request boundary charge the whole batch, then apply steering before accepting any response. At a Bash boundary record its result first. Steering unwinds the old schedule, closes an outstanding parent delegation if present, checkpoints ordered user messages, and continues on the main agent with the remaining budget. Abandoned private worker histories are not merged. A stopped workflow can leave workspace changes. Drafts and the submission queue are in memory until handoff; a hard stop before the boundary can lose them. This is not remote cancellation.

## Delegation and explicit modes

The main conversation can delegate at any step using the existing `bash(command)` call. The harness reserves the `koji:` command prefix: `koji:swarm TASK` and `koji:cook TASK` take the remaining text literally. They are not shell programs. Ordinary messages, quoted mentions and tool output do not trigger dispatch. Disabled, malformed and nested delegations return errors, not shell execution. `--no-auto` disables this dispatch; explicit modes remain available. `--ask` gates the delegation and each individual Bash command.

The parent retains the pending call and forks context from before that response. Only the bounded report or error returns to the parent as `function_call_output` with the original call ID. The same loop can then run more Bash commands or delegate again. No classifier or first-turn switch is needed. A pending workflow checkpoint preserves the parent call ID and separate child history. Resume finishes the child first; an interrupted command is reconciled in the history that issued it.

The CLI schedules ordinary Responses conversations in-process, never recursive CLI runs. No extra tools are advertised. Cook shares one history and scratch directory across baseline, experimental and validation passes. Its measurements, like the evidence in swarm verdicts, are model reports, not independently certified benchmark results.

Swarm validates a topologically ordered JSON plan before dispatch. Edges must refer to distinct earlier nodes. Only a verifier can directly consume an edit; downstream work depends on its verdict. Leaves are checked at integration. Each worker has a separate history and scratch directory but shares the checkout. Up to three independent read/verify requests overlap in rounds; Bash, approvals and checkpoint writes remain on the terminal thread. Edits occupy a whole batch. Read-only intent is prompted, not enforced. Interrupting parallel requests may wait for outstanding HTTPS calls to return.

Workers must return `PASS` on the first line with evidence beneath. Anything else, including worker API or protocol errors, fails that node. The scheduler blocks descendants and supplies node reports as untrusted data to the final integration check. Planner and integration API or protocol errors stop the workflow and return an error to the caller. Checkpoint errors stop the session. Token counts aggregate returned usage, not charges for lost responses.

One request budget covers a whole task or continuation. A checkpoint includes the active mode, task, per-step histories and finished answers. Recovery rebuilds the deterministic schedule, skips answered steps and continues pending ones. Only one command can be executing; attach unknown outcomes to that step's history. On completion drop temporary workflow state and keep the main conversation for follow-ups.
