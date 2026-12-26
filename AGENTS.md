# Working on koji-code

Preserve four native tools in main chat: `bash`, `agent`, `zerg` and `cook`. Children and `--no-auto` requests get Bash only. Start focused workers, Zerg nodes and integration checks with fresh histories. Prefer task-specific scripts in `$KOJI_TMP` to adding tools, prompt catalogs or runtime dependencies.

- Start at `src/agent.rs`, `src/api.rs`, `src/shell.rs` and `src/cli.rs`. Build the CLI from the root. `rust/` only selects the legacy Nightwire output directory.
- Read `docs/design.md` before changing trust boundaries. Keep command approval outside the model. Never print credentials or commit runtime logs.
- Reproduce bugs with a small offline test. Run `cargo fmt --check`, `cargo clippy --locked --all-targets -- -D warnings`, `cargo test --locked`, `cargo test --locked --test parity -- --ignored` and `git diff --check`. Keep real API usage opt-in.
- For prompt changes, report the instruction and schema byte count from `./koji-code doctor`. Assess task success alongside context cost.
- Update the design and acceptance checks when contracts change. Document known limits and distinguish simulated responses from live observations.
- At the end of each completed work session, once verification passes, automatically commit only the session’s changes and push the current branch to its upstream unless the user says otherwise. Report the commit and push result. If verification fails or the push is blocked, report the blocker; never force-push.
- If GitHub HTTPS authentication fails on Windows, try the installed GitHub CLI before reporting a blocker. Koji's restricted Bash environment can omit `APPDATA`. For the standard GitHub CLI location, retry with `GH_CONFIG_DIR="$(cygpath -w "$HOME/AppData/Roaming/GitHub CLI")" git -c credential.https://github.com.helper= -c 'credential.https://github.com.helper=!gh auth git-credential' push`. Keep overrides command-local; never print credentials. Verify with `git status -sb`.
