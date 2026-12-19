# Working on koji-code

Preserve four native tools in main chat: `bash`, `agent`, `swarm` and `cook`. Children and `--no-auto` requests get Bash only. Start focused workers, Swarm nodes and integration checks with fresh histories. Prefer task-specific scripts in `$KOJI_TMP` to adding tools, prompt catalogs or runtime dependencies.

- Start in `koji/agent.py` for conversation flow, `koji/api.py` for transport and `koji/shell.py` for execution.
- Read `docs/design.md` before changing trust boundaries. Keep command approval outside the model. Never print credentials or commit runtime logs.
- Reproduce bugs with a small offline test. Run `python3 -B -m unittest discover -s tests -v` and `git diff --check`. Keep real API usage opt-in.
- For prompt changes, report the instruction and schema byte count from `./koji-code doctor`. Assess task success alongside context cost.
- Update the design and acceptance checks when contracts change. Document known limits and distinguish simulated responses from live observations.
