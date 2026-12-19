"""Operation: Second Hatchery. Real Koji scheduling, scripted offline responses."""
import argparse
import json
from pathlib import Path
import tempfile

from koji.agent import Agent
from koji.modes import PLAN as PLAN_PROMPT, zerg
from koji.shell import Shell


PLAN = [
    dict(task="Scout the natural expansion", kind="read", needs=[], tier="tiny"),
    dict(task="Check the mineral reserve", kind="read", needs=[], tier="small"),
    dict(task="Morph a Drone into a Hatchery", kind="edit", needs=[0, 1], tier="medium"),
    dict(task="Confirm the Hatchery is producing larvae", kind="verify", needs=[2], tier="large"),
]
COST = 300


class Mission:
    model = "simulation"

    def __init__(self, minerals):
        self.minerals = minerals
        self.hatcheries = 1

    def create(self, instructions, history, tools, **options):
        # Route by assignment, not request order: the two scouts run concurrently.
        prompt = history[0]["content"]
        if prompt.startswith(PLAN_PROMPT):
            text = json.dumps(PLAN)
        elif "Independently verify the integrated project" in prompt:
            _, reports = json.loads(prompt.splitlines()[-1])
            if self.hatcheries == 2 and reports["3"].startswith("PASS"):
                text = f"Expansion secured. Two Hatcheries online. {self.minerals} minerals left."
            else:
                text = (f"Expansion on hold. {reports['1'].splitlines()[-1]}\n"
                        f"Drone: {reports['2']}\nOverseer: {reports['3']}")
        elif PLAN[0]["task"] in prompt:
            text = "PASS\nNo Terran patrols in sight. The mineral line is clear."
        elif PLAN[1]["task"] in prompt:
            if self.minerals < COST:
                text = f"FAIL\nNot enough minerals. Mine {COST - self.minerals} more."
            else:
                text = f"PASS\n{self.minerals} minerals available."
        elif PLAN[2]["task"] in prompt:
            self.minerals -= COST
            self.hatcheries += 1
            text = "PASS\nHatchery complete. Creep spreading."
        elif PLAN[3]["task"] in prompt:
            text = "PASS\nLarvae spotted at both bases." if self.hatcheries == 2 else "FAIL\nNo expansion."
        else:
            raise ValueError("Unexpected mission request")
        return {"status": "completed", "output": [
            {"type": "message", "content": [{"type": "output_text", "text": text}]}]}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--minerals", type=int, default=350, help="starting reserve (Hatchery costs 300)")
    args = parser.parse_args()
    if args.minerals < 0:
        parser.error("minerals cannot be negative")
    print(f"OPERATION: SECOND HATCHERY  /  offline simulation  /  {args.minerals} minerals", flush=True)
    with tempfile.TemporaryDirectory() as tmp:
        shell = Shell(Path(tmp), Path(tmp) / "scratch")
        agent = Agent(Mission(args.minerals), shell, lambda command: False, print)
        zerg(agent, "Establish a second Hatchery before the Terran patrol returns.")


if __name__ == "__main__":
    main()
