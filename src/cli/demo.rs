//! Operation: Second Hatchery. Only the transport is scripted; dependencies,
//! verdicts, worker isolation, scheduling and integration use the real engine.
use super::*;
use koji_code::{Preview, RequestSpec, Response, Transport};
use serde_json::{Value, json};
use std::sync::Mutex;

const COST: u64 = 300;
const SCOUT: &str = "Scout the natural expansion";
const RESERVE: &str = "Check the mineral reserve";
const BUILD: &str = "Morph a Drone into a Hatchery";
const VERIFY: &str = "Confirm the Hatchery is producing larvae";
const GOAL: &str = "Establish a second Hatchery before the Terran patrol returns.";

struct Mission {
    minerals: u64,
    expanded: bool,
}

impl Mission {
    fn answer(&mut self, prompt: &str) -> Result<String> {
        if prompt.ends_with(GOAL) {
            return Ok(json!([
                {"task":SCOUT,"kind":"read","needs":[],"tier":"tiny"},
                {"task":RESERVE,"kind":"read","needs":[],"tier":"small"},
                {"task":BUILD,"kind":"edit","needs":[0,1],"tier":"medium"},
                {"task":VERIFY,"kind":"verify","needs":[2],"tier":"large"}
            ])
            .to_string());
        }
        if prompt.contains("Independently verify the integrated project") {
            let payload: Value = serde_json::from_str(prompt.lines().last().unwrap_or_default())
                .map_err(|_| Error::Protocol("Missing demo reports.".into()))?;
            let reports = &payload[1];
            let report = |id: &str| reports[id].as_str().unwrap_or("missing");
            if self.expanded && report("3").starts_with("PASS\n") {
                return Ok(format!(
                    "Expansion secured. Two Hatcheries online. {} minerals left.",
                    self.minerals
                ));
            }
            return Ok(format!(
                "Expansion on hold. {}\nDrone: {}\nOverseer: {}",
                report("1").lines().last().unwrap_or_default(),
                report("2"),
                report("3")
            ));
        }
        // Route by assignment, never by arrival order: the scouts run concurrently.
        let assignment = prompt
            .lines()
            .nth(1)
            .and_then(|line| line.split_once(" node: "));
        Ok(match assignment.map(|(_, task)| task) {
            Some(SCOUT) => "PASS\nNo Terran patrols in sight. The mineral line is clear.".into(),
            Some(RESERVE) if self.minerals < COST => format!(
                "FAIL\nNot enough minerals. Mine {} more.",
                COST - self.minerals
            ),
            Some(RESERVE) => format!("PASS\n{} minerals available.", self.minerals),
            Some(BUILD) if self.minerals >= COST && !self.expanded => {
                self.minerals -= COST;
                self.expanded = true;
                "PASS\nHatchery complete. Creep spreading.".into()
            }
            Some(VERIFY) if self.expanded => "PASS\nLarvae spotted at both bases.".into(),
            _ => return Err(Error::Protocol("Unexpected mission request.".into())),
        })
    }
}

struct Simulation(Mutex<Mission>);
impl Transport for Simulation {
    fn create(&self, req: RequestSpec, _: Cancellation, _: Preview) -> Result<Response> {
        let prompt = req
            .history
            .first()
            .and_then(|m| m["content"].as_str())
            .unwrap_or_default();
        let text = self.0.lock().unwrap().answer(prompt)?;
        Ok(Response {
            output: vec![json!({"type":"message","content":[{"type":"output_text","text":text}]})],
            ..Default::default()
        })
    }
}

struct Offline;
impl AgentIo for Offline {
    fn checkpoint(&mut self, _: &Checkpoint) -> Result<()> {
        Ok(())
    }
    fn approve(&mut self, _: &Proposal, _: bool) -> Result<bool> {
        Ok(false)
    }
    fn info(&mut self, text: &str) {
        eprintln!("{}", display(text));
    }
    fn emit(&mut self, text: &str) {
        println!("{}", display(text));
    }
}

pub(super) fn run(minerals: u64) -> Result<()> {
    eprintln!("OPERATION: SECOND HATCHERY  /  offline simulation  /  {minerals} minerals");
    let dir = tempfile::tempdir()?;
    let mission = Simulation(Mutex::new(Mission {
        minerals,
        expanded: false,
    }));
    let mut agent = Agent::new(
        Arc::new(mission),
        Box::new(Shell::temporary(dir.path())?),
        Checkpoint::default(),
    );
    agent.explicit(Mode::Zerg, GOAL, None, &mut Offline)?;
    Ok(())
}
