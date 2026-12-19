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

For ordinary tasks, write a private checkpoint after receiving input, before a Bash command, after collecting its result, and after the final answer. Replace the previous JSON file atomically. Each run has its own file under a hash of the absolute workspace path. Resume selects the latest by modification time and preserves manual approval settings. This is local plaintext history. Keep the state directory out of source control.

An interrupted command has an unknown outcome. Attach this fact to its call ID and enable manual confirmation on resume. Never blindly rerun it. At an explicit request limit, attach a skipped result to the last proposed command so replay has a matching output. Without an explicit limit the task runs until a final answer, interruption or failure. The provider context window and usage limits still apply.

Terminal editing uses the standard library's Readline binding when available. The live progress indicator runs only on a terminal. Model text is printed on completion of each response. Piped stdout stays plain.
