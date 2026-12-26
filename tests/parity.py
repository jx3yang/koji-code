"""Offline reference side of parity.rs; stdout is one JSON document."""
import json
from pathlib import Path
import sys
from types import SimpleNamespace
from unittest.mock import patch

# Import directly from the pinned git archive; never use a global installation.
sys.path.insert(0, str(Path.cwd() / "reference.zip"))
from koji import agent, api
from koji.session import Session

KEY = "offline-parity-placeholder"


class Captured(Exception):
    pass


def request(history, modes=None, **options):
    instructions, tools = agent.request_config(modes)
    with patch.object(api, "HTTPSConnection") as connection:
        send = connection.return_value.request
        send.side_effect = Captured
        try:
            api.Responses(KEY).create(instructions, history, tools, **options)
        except Captured:
            return json.loads(send.call_args.args[2])
    raise AssertionError("No Responses request captured")


def main(session_id):
    session = Session(Path.cwd(), KEY, session_id=session_id)
    state = SimpleNamespace()
    status = session.restore(state)
    restored = dict(vars(state), status=status, ask=session.ask)
    requests = {
        "main": request(state.history, agent.DELEGATES, on_text=lambda _: None),
        "no-auto": request(state.history),
    }
    for tier, (model, effort) in agent.TIERS.items():
        requests[tier] = request(state.history, model=model, effort=effort)

    state.history = [*state.history, {"role": "assistant", "content": "Python ✓"}]
    state.workflow = None
    session.save(state, "complete", ask=session.ask)
    print(json.dumps(dict(restored=restored, requests=requests)))


if __name__ == "__main__":
    main(sys.argv[1])
