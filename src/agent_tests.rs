use super::*;
use crate::{Effort, Report, Usage, workflows::parse_plan};
use std::{
    cell::RefCell,
    rc::Rc,
    sync::{
        Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst},
    },
};

#[test]
fn compact_replay_preserves_checkpoints_recent_results_and_ids() {
    let mut history = vec![user("retain instructions".into())];
    history.push(output(
        "worker",
        json!({"mode":"agent","output":"evidence".repeat(2048)}).to_string(),
    ));
    for i in 0..40 {
        history.push(output(
            &i.to_string(),
            json!({"output":"🌏".repeat(4096),"exit_code":1}).to_string(),
        ));
    }
    let (snapshot, saved) = replay(&history);
    assert!(saved > 450_000);
    assert_eq!(snapshot[..2], history[..2]);
    assert_eq!(snapshot[34..], history[34..]);
    assert_eq!(snapshot[2]["call_id"], "0");
    let compact: Value = serde_json::from_str(snapshot[2]["output"].as_str().unwrap()).unwrap();
    assert_eq!(compact["exit_code"], 1);
    assert!(compact["output"].as_str().unwrap().contains("compacted"));
    assert!(history[2]["output"].as_str().unwrap().len() > 16_384);
}

#[test]
fn token_compaction_resumes_from_latest_marker_without_losing_transcript() {
    let first = json!({"type":"compaction","encrypted_content":"old"});
    let current = json!({"type":"compaction","id":"cmp_2","encrypted_content":"opaque"});
    let update = json!({"type":"configuration_update","reasoning":{"effort":"high"}});
    let mut step = bash("inspect");
    step.output.splice(0..0, [current.clone(), update.clone()]);
    let (mut agent, mut ui, requests) = scripted(vec![step, answer("done")]);
    // Usage is cumulative, NOT the active context or a cue to drop history.
    agent.state.usage.input_tokens = 999_999;
    agent.state.history = vec![
        user("original".into()),
        first.clone(),
        message("prior answer"),
    ];
    agent.ask("next", &mut ui).unwrap();
    let sent = requests.lock().unwrap();
    assert_eq!(
        sent[0].history,
        [first, message("prior answer"), user("next".into())]
    );
    let history = &sent[1].history;
    assert_eq!(history.len(), 4);
    assert_eq!(history[0], current);
    assert_eq!(history[1], update);
    assert_eq!(history[2]["type"], "function_call");
    assert_eq!(history[2]["call_id"], history[3]["call_id"]);
    let saved = &ui.checkpoints.last().unwrap().history;
    assert_eq!(saved[0], user("original".into()));
    assert_eq!(saved.len(), 9);
    // Old unindexed rows were restored, not created in this turn.
    assert_eq!(
        agent
            .state
            .history_meta
            .iter()
            .map(|m| m.history_index)
            .collect::<Vec<_>>(),
        [3, 4, 8]
    );
    assert_eq!(saved, &agent.state.history);
    assert_eq!(replay(saved).0, saved[4..]);
}

#[test]
fn token_compaction_does_not_split_a_pending_call_from_its_result() {
    let history = vec![
        user("check".into()),
        bash("inspect").output.remove(0),
        json!({"type":"compaction", "encrypted_content":"opaque"}),
        output("bash-id", "ok".into()),
    ];
    assert_eq!(replay(&history).0, history);
}

fn response(items: Vec<Value>) -> Response {
    Response {
        output: items,
        usage: Usage {
            input_tokens: 10,
            output_tokens: 2,
        },
    }
}
fn message(text: &str) -> Value {
    json!({"type":"message","role":"assistant","content":[{"type":"output_text","text":text}]})
}
fn answer(text: &str) -> Response {
    response(vec![message(text)])
}
fn call(name: &str, args: Value, id: &str) -> Value {
    json!({"type":"function_call","name":name,"arguments":args.to_string(),"call_id":id})
}
fn bash(command: &str) -> Response {
    response(vec![call("bash", json!({"command":command}), "bash-id")])
}
fn delegate(mode: &str) -> Response {
    let mut args = json!({"task":"goal"});
    if mode == "agent" {
        args["tier"] = "tiny".into();
    }
    response(vec![call(mode, args, "outer")])
}
fn result(item: &Value) -> Value {
    serde_json::from_str(item["output"].as_str().unwrap()).unwrap()
}
fn node(task: &str, kind: &str, needs: &[usize]) -> Value {
    json!({"task":task,"kind":kind,"needs":needs,"tier":"small"})
}

type Script = dyn Fn(RequestSpec, Cancellation, Preview) -> Result<Response> + Send + Sync;
struct Mock(Box<Script>);
impl Transport for Mock {
    fn create(
        &self,
        spec: RequestSpec,
        cancel: Cancellation,
        preview: Preview,
    ) -> Result<Response> {
        (self.0)(spec, cancel, preview)
    }
}

// Non-Send by construction: commands and scratch allocation must stay on the owner.
#[derive(Default)]
struct Log {
    children: usize,
    ran: Vec<(usize, String)>,
}
struct FakeRunner(usize, Rc<RefCell<Log>>);
impl Runner for FakeRunner {
    fn child(&self) -> Result<Box<dyn Runner>> {
        let mut log = self.1.borrow_mut();
        log.children += 1;
        Ok(Box::new(Self(log.children, self.1.clone())))
    }
    fn run(&self, command: &str) -> Result<ToolResult> {
        self.1.borrow_mut().ran.push((self.0, command.into()));
        Ok(ToolResult {
            exit_code: 0,
            output: format!("scratch {}", self.0),
            timed_out: false,
            full_output_path: None,
        })
    }
    fn report(&self, text: &str) -> Result<Report> {
        Ok(Report {
            output: text.chars().take(20).collect(),
            full_output_path: (text.len() > 20).then(|| "saved".into()),
        })
    }
}
#[derive(Default)]
struct Ui {
    log: Rc<RefCell<Log>>,
    checkpoints: Vec<Checkpoint>,
    approvals: Vec<(String, bool)>,
    messages: Vec<String>,
    batches: Vec<usize>,
    deny: bool,
    fail_save: Option<Status>,
    stream: bool,
    preview: String,
    cleared: usize,
    steer: Option<Box<dyn FnMut() -> Steering>>,
}
impl AgentIo for Ui {
    fn checkpoint(&mut self, state: &Checkpoint) -> Result<()> {
        if self.fail_save == Some(state.status) {
            return Err(Error::Api("save failed".into()));
        }
        self.checkpoints.push(state.clone());
        Ok(())
    }
    fn approve(&mut self, proposal: &Proposal, manual: bool) -> Result<bool> {
        assert_eq!(self.checkpoints.last().unwrap().status, Status::Proposed);
        self.approvals.push((proposal.value().into(), manual));
        Ok(!self.deny)
    }
    fn thinking(&mut self, _: usize, n: usize, _: Option<usize>) {
        self.batches.push(n);
    }
    fn streaming(&self) -> bool {
        self.stream
    }
    fn preview(&mut self, text: &str) {
        self.preview.push_str(text);
    }
    fn end_preview(&mut self) {
        self.cleared += 1;
    }
    fn emit(&mut self, text: &str) {
        self.messages.push(text.into());
    }
    fn steer(&mut self) -> Steering {
        self.steer.as_mut().map(|f| f()).unwrap_or_default()
    }
}
fn setup(
    f: impl Fn(RequestSpec, Cancellation, Preview) -> Result<Response> + Send + Sync + 'static,
) -> (Agent, Ui) {
    let ui = Ui::default();
    let mut a = Agent::new(
        Arc::new(Mock(Box::new(f))),
        Box::new(FakeRunner(0, ui.log.clone())),
        Checkpoint::default(),
    );
    a.config.deadline = Duration::from_secs(3);
    (a, ui)
}
fn scripted(replies: Vec<Response>) -> (Agent, Ui, Arc<Mutex<Vec<RequestSpec>>>) {
    let requests = Arc::new(Mutex::new(vec![]));
    let seen = requests.clone();
    let (agent, ui) = setup(move |req, _, _| {
        let mut log = seen.lock().unwrap();
        log.push(req);
        Ok(replies[log.len() - 1].clone())
    });
    (agent, ui, requests)
}

#[test]
fn history_wrappers_move_owned_payloads() {
    let parts = json!([
        {"type":"input_text","text":"inspect"},
        {"type":"input_image","image_url":"A".repeat(65536)}
    ]);
    let url = parts[1]["image_url"].as_str().unwrap().as_ptr();
    let message = user(parts);
    assert_eq!(
        message["content"][1]["image_url"]
            .as_str()
            .unwrap()
            .as_ptr(),
        url
    );

    let encoded = json!({"output":"line\n".repeat(1024)}).to_string();
    let ptr = encoded.as_ptr();
    let item = output("call-1", encoded);
    assert_eq!(item["output"].as_str().unwrap().as_ptr(), ptr);
    assert_eq!(result(&item)["output"], "line\n".repeat(1024));
}

#[test]
fn main_replay_status_and_schema() {
    let reasoning = json!({"type":"reasoning","encrypted_content":"opaque"});
    let mut tool = bash("inspect");
    tool.output.insert(0, reasoning.clone());
    tool.output.insert(1, message("checking"));
    let (mut a, mut io, reqs) = scripted(vec![tool, answer("done")]);
    a.state.ask = true;
    assert_eq!(a.ask("go", &mut io).unwrap(), "done");
    assert_eq!(io.messages, ["checking", "done"]);
    assert_eq!(io.approvals, [("inspect".into(), true)]);
    assert_eq!(io.log.borrow().ran, [(0, "inspect".into())]);
    use Status::*;
    assert_eq!(
        io.checkpoints.iter().map(|s| s.status).collect::<Vec<_>>(),
        [Working, Proposed, Executing, Working, Complete]
    );
    let requests = reqs.lock().unwrap();
    let r = &requests[1];
    assert_eq!(r.history[1], reasoning);
    assert_eq!(r.history[4]["call_id"], "bash-id");
    assert_eq!(
        r.history[4]["output"],
        r#"{"exit_code":0,"output":"scratch 0","timed_out":false}"#
    );
    assert_eq!(
        r.tools
            .iter()
            .map(|tool| tool["name"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["bash", "agent", "zerg", "cook"]
    );
    assert!(
        r.tools
            .iter()
            .all(|tool| tool["strict"] == true
                && tool["parameters"]["additionalProperties"] == false)
    );
    assert_eq!(
        r.tools[1]["parameters"]["required"],
        json!(["task", "tier"])
    );
    assert!(r.instructions.ends_with(crate::prompts::DELEGATION));
    assert!(r.effort.is_none() && r.model.is_none());
    assert_eq!(
        a.state.usage,
        Usage {
            input_tokens: 20,
            output_tokens: 4
        }
    );
}

#[test]
fn invalid_proposals_never_cross_approval_boundary() {
    let mut duplicate = bash("bad");
    duplicate.output[0]["arguments"] = r#"{"command":"first","command":"bad"}"#.into();
    let invalid = vec![
        duplicate,
        response(vec![bash("a").output.remove(0), bash("b").output.remove(0)]),
        response(vec![call("unknown", json!({"command":"a"}), "a")]),
        response(vec![call("agent", json!({"task":"hi"}), "a")]),
        response(vec![call(
            "agent",
            json!({"task":"hi","tier":"tiny","extra":false}),
            "a",
        )]),
        response(vec![call(
            "agent",
            json!({"task":"hi","tier":{"small":null}}),
            "a",
        )]),
        response(vec![call(
            "agent",
            json!({"task":"hi","tier":"model-override"}),
            "a",
        )]),
        response(vec![call("cook", json!({"task":"hi","tier":"tiny"}), "a")]),
        response(vec![call("zerg", json!(["abc"]), "a")]),
        response(vec![call("bash", json!({"command":"a"}), " ")]),
        bash("\0"),
        bash(" "),
        response(vec![
            bash("a").output.remove(0),
            json!({"type":"message","content":false}),
        ]),
    ];
    for r in invalid {
        let (mut a, mut io, _) = scripted(vec![r.clone()]);
        assert!(
            matches!(a.ask("test", &mut io), Err(Error::Protocol(_))),
            "{r:?}"
        );
        assert!(io.approvals.is_empty());
        assert_eq!(a.state.history.len(), 1);
    }
}

#[test]
fn no_auto_and_legacy_are_matched_not_dispatched() {
    let (mut a, mut io, reqs) = scripted(vec![
        delegate("cook"),
        bash("  koji:zerg test"),
        answer("done"),
    ]);
    a.config.auto = false;
    a.ask("agent", &mut io).unwrap();
    assert!(io.approvals.is_empty());
    assert!(
        reqs.lock()
            .unwrap()
            .iter()
            .all(|r| r.tools.len() == 1 && r.instructions == crate::prompts::INSTRUCTIONS)
    );
    assert_eq!(a.state.history[2]["call_id"], "outer");
    assert_eq!(a.state.history[4]["call_id"], "bash-id");
}

#[test]
fn delegated_agent_private_history_scratch_tier_and_bounded_report() {
    let (mut a, mut io, reqs) = scripted(vec![
        delegate("agent"),
        delegate("cook"),
        bash("probe"),
        answer("this worker report exceeds twenty"),
        answer("done"),
    ]);
    a.state.ask = true;
    io.stream = true;
    a.ask("prior", &mut io).unwrap();
    let reqs = reqs.lock().unwrap();
    assert_eq!(reqs[1].history, vec![user("goal".into())]);
    for r in &reqs[1..4] {
        assert_eq!(r.tools.len(), 1);
        assert!(!r.stream);
        assert_eq!(r.model.as_deref(), Some("gpt-5-nano"));
        assert_eq!(r.effort, Some(Effort::Low));
    }
    assert!(reqs[0].stream && reqs[4].stream);
    assert_eq!(io.cleared, 2);
    assert_eq!(io.messages, ["done"]);
    assert_eq!(io.log.borrow().ran, [(1, "probe".into())]);
    assert_eq!(
        io.approvals,
        [("goal".into(), true), ("probe".into(), true)]
    );
    let parent = &reqs[4].history;
    assert_eq!(parent.len(), 3);
    assert_eq!(parent[2]["call_id"], "outer");
    assert_eq!(
        result(&parent[2]),
        json!({"mode":"agent","output":"this worker report e","full_output_path":"saved"})
    );
}

#[test]
fn delegated_cook_forks_before_outer_call_and_keeps_measurements() {
    let (mut a, mut io, reqs) = scripted(vec![
        delegate("cook"),
        bash("baseline"),
        answer("one"),
        bash("trial"),
        answer("two"),
        answer("report"),
        answer("done"),
    ]);
    a.ask("prior", &mut io).unwrap();
    let reqs = reqs.lock().unwrap();
    assert_eq!(reqs[1].history[0], user("prior".into()));
    assert_eq!(reqs[1].history.len(), 2);
    assert!(
        reqs[1].history[1]["content"]
            .as_str()
            .unwrap()
            .ends_with("Task: goal")
    );
    assert!(
        reqs[1..6]
            .iter()
            .all(|r| r.effort == Some(Effort::High) && r.model.is_none() && r.tools.len() == 1)
    );
    assert_eq!(
        reqs[5]
            .history
            .iter()
            .filter(|item| item["type"] == "function_call_output")
            .count(),
        2
    );
    assert_eq!(
        io.log.borrow().ran,
        [(0, "baseline".into()), (0, "trial".into())]
    );
    assert_eq!(reqs[6].history.len(), 3);
    assert_eq!(io.messages, ["done"]);
}

#[test]
fn turn_limit_and_delegation_recovery_retains_tier() {
    let (mut a, mut io, _) = scripted(vec![delegate("agent"), bash("never")]);
    a.config.max_turns = Some(2);
    assert!(matches!(a.ask("start", &mut io), Err(Error::TurnLimit)));
    assert_eq!(a.remaining, Some(0));
    assert!(io.log.borrow().ran.is_empty());
    assert_eq!(a.state.status, Status::Paused);
    let (mut resumed, mut io, reqs) = scripted(vec![answer("child"), answer("parent")]);
    resumed.state = serde_json::from_value(json!(a.state)).unwrap();
    resumed.config.auto = false;
    assert!(resumed.resume(&mut io).is_err());
    resumed.config.auto = true;
    assert_eq!(resumed.resume(&mut io).unwrap(), "parent");
    let reqs = reqs.lock().unwrap();
    assert_eq!(reqs[0].model.as_deref(), Some("gpt-5-nano"));
    assert_eq!(reqs[0].history[2]["call_id"], "bash-id");
    assert_eq!(reqs[0].history[3]["role"], "user");
    assert_eq!(reqs[1].history[2]["call_id"], "outer");
    assert_eq!(resumed.state.usage.input_tokens, 40);
    assert!(resumed.state.workflow.is_none());
}

#[test]
fn rejects_bad_dag_before_dispatch() {
    let read = node("a", "read", &[]);
    let mut extra = read.clone();
    extra["model"] = "override".into();
    let mut boolean = node("check", "verify", &[0]);
    boolean["needs"] = json!([false]);
    let mut tier = read.clone();
    tier["tier"] = json!({"small":null});
    for plan in [
        json!([]),
        json!([extra]),
        json!([tier]),
        json!([node(" ", "edit", &[])]),
        json!([read, boolean]),
        json!([node("a", "verify", &[])]),
        json!([node("a", "read", &[1]), read]),
        json!([node("a", "edit", &[]), node("b", "read", &[0])]),
        json!([read, node("b", "verify", &[0, 0])]),
        json!(vec![read.clone(); 9]),
    ] {
        assert!(parse_plan(&plan.to_string()).is_err(), "{plan}");
    }
}

#[test]
fn zerg_three_concurrent_requests_serial_commands_exclusive_edit_and_verdict_gate() {
    let mut plan = json!([
        node("a", "read", &[]),
        node("b", "read", &[]),
        node("c", "read", &[]),
        node("build", "edit", &[0, 1]),
        node("test", "verify", &[3]),
        node("blocked", "edit", &[4])
    ]);
    plan[3]["tier"] = "medium".into();
    plan[4]["tier"] = "large".into();
    let arrived = AtomicUsize::new(0);
    let (mut a, mut io) = setup(move |r, _, _| {
        assert_eq!(r.tools.len(), 1);
        let prompt = r.history[0]["content"].as_str().unwrap();
        if prompt == "prior" {
            assert_eq!(r.history.len(), 2);
            return Ok(answer(&plan.to_string()));
        }
        if prompt.contains("read node:") {
            assert_eq!(r.model.as_deref(), Some("gpt-5-mini"));
            if r.history.len() == 1 {
                arrived.fetch_add(1, SeqCst);
                let start = Instant::now();
                while arrived.load(SeqCst) < 3 {
                    assert!(start.elapsed() < Duration::from_secs(2));
                    thread::sleep(Duration::from_millis(1));
                }
                return Ok(bash(
                    prompt.lines().nth(1).unwrap().split_once(": ").unwrap().1,
                ));
            }
            return Ok(answer(&format!(
                "PASS\n{}",
                result(&r.history[2])["output"]
            )));
        }
        assert_eq!(r.history.len(), 1);
        if prompt.contains("edit node: build") {
            assert_eq!(r.effort, Some(Effort::Medium));
            assert!(
                prompt.contains("scratch 2")
                    && prompt.contains("scratch 3")
                    && !prompt.contains("scratch 4")
            );
            return Ok(answer("PASS\nchanged"));
        }
        if prompt.contains("verify node:") {
            assert!(prompt.contains("changed"));
            assert_eq!(r.effort, Some(Effort::High));
            return Ok(answer("FAIL\nregression"));
        }
        assert!(
            prompt.contains("Independently verify")
                && prompt.contains("BLOCKED")
                && prompt.contains("regression")
        );
        Ok(answer("integrated"))
    });
    a.state.history.push(user("prior".into()));
    a.explicit(Mode::Zerg, "project", None, &mut io).unwrap();
    assert_eq!(io.batches, [1, 3, 3, 1, 1, 1]);
    assert_eq!(
        io.log.borrow().ran,
        [(2, "a".into()), (3, "b".into()), (4, "c".into())]
    );
    assert_eq!(io.messages, ["integrated"]);
    assert_eq!(a.state.history.len(), 3);
    assert_eq!(a.state.usage.input_tokens, 100);
    for state in io
        .checkpoints
        .iter()
        .filter(|s| s.status == Status::Executing)
    {
        let f = state.workflow.as_ref().unwrap();
        let h = f.steps[f.active.as_ref().unwrap()]
            .history
            .as_ref()
            .unwrap();
        assert_eq!(h.last().unwrap()["call_id"], "bash-id");
    }
}

#[test]
fn zerg_worker_failure_denial_and_missing_evidence_override_claims() {
    let plan = json!([
        node("denied", "read", &[]),
        node("error", "read", &[]),
        node("empty", "read", &[]),
        node("blocked", "edit", &[0]),
        node("blocked", "read", &[1]),
        node("blocked", "read", &[2])
    ]);
    let (mut a, mut io) = setup(move |r, _, _| {
        let p = r.history[0]["content"].as_str().unwrap();
        if p.contains("Plan the user's task") {
            return Ok(answer(&plan.to_string()));
        }
        if p.contains("node: denied") {
            return Ok(if r.history.len() == 1 {
                bash("deny")
            } else {
                answer("PASS\nclaimed")
            });
        }
        if p.contains("node: error") {
            return Err(Error::Api("unavailable".into()));
        }
        if p.contains("node: empty") {
            return Ok(answer("PASS"));
        }
        assert_eq!(p.matches("BLOCKED").count(), 3);
        assert!(
            p.contains("Operator denied")
                && p.contains("Missing verdict")
                && p.contains("unavailable")
        );
        Ok(answer("review"))
    });
    io.deny = true;
    a.explicit(Mode::Zerg, "check", None, &mut io).unwrap();
    assert!(io.log.borrow().ran.is_empty());
    assert_eq!(io.approvals.len(), 1);
}

#[test]
fn partial_zerg_restores_completed_nodes_and_unanswered_prompts() {
    let plan = json!([
        node("first", "read", &[]),
        node("second", "read", &[]),
        node("joint", "edit", &[0, 1])
    ]);
    let (mut a, mut io, reqs) = scripted(vec![
        answer(&plan.to_string()),
        answer("PASS\nfirst evidence"),
        answer("PASS\nsecond evidence"),
        answer("PASS\nchanged"),
        answer("review"),
    ]);
    a.config.max_turns = Some(2);
    assert!(matches!(
        a.explicit(Mode::Zerg, "check", None, &mut io),
        Err(Error::TurnLimit)
    ));
    a.config.max_turns = Some(3);
    a.resume(&mut io).unwrap();
    let reqs = reqs.lock().unwrap();
    assert_eq!(reqs.len(), 5);
    assert_eq!(reqs[2].history.len(), 1);
    assert!(
        reqs[2].history[0]["content"]
            .as_str()
            .unwrap()
            .contains("node: second")
    );
    let joint = reqs[3].history[0]["content"].as_str().unwrap();
    assert!(joint.contains("first evidence") && joint.contains("second evidence"));
}

#[test]
fn checkpoint_failure_is_fatal_even_inside_a_worker() {
    let (mut a, mut io, reqs) = scripted(vec![delegate("agent"), bash("must not run")]);
    io.fail_save = Some(Status::Executing);
    assert!(matches!(a.ask("test",&mut io),Err(Error::Api(s)) if s=="save failed"));
    assert!(io.log.borrow().ran.is_empty());
    assert_eq!(io.checkpoints.last().unwrap().status, Status::Proposed);
    assert_eq!(reqs.lock().unwrap().len(), 2);
    assert!(a.state.workflow.is_some());
}

#[test]
fn lost_connection_discards_entire_parallel_round_but_counts_returned_usage() {
    let plan = json!([node("one", "read", &[]), node("two", "read", &[])]);
    let (mut a, mut io) = setup(move |r, _, _| {
        let p = r.history[0]["content"].as_str().unwrap();
        if p.contains("Plan the user's task") {
            return Ok(answer(&plan.to_string()));
        }
        if p.contains("node: one") {
            return Ok(bash("obsolete"));
        }
        Err(Error::ConnectionLost("dropped".into()))
    });
    assert!(matches!(
        a.explicit(Mode::Zerg, "goal", None, &mut io),
        Err(Error::Paused(_))
    ));
    assert_eq!(a.state.status, Status::Paused);
    assert_eq!(a.state.usage.input_tokens, 20);
    assert!(io.approvals.is_empty());
    assert_eq!(a.flow().steps["0"].history.as_ref().unwrap().len(), 1);
}

#[test]
fn deadline_cancels_detached_transport_and_drops_stale_preview() {
    let (send, recv) = mpsc::channel();
    let (mut a, mut io) = setup(move |r, token, preview| {
        assert!(r.stream);
        let preview = preview.unwrap();
        preview("live");
        let start = Instant::now();
        while !token.is_cancelled() && start.elapsed() < Duration::from_secs(3) {
            thread::sleep(Duration::from_millis(1));
        }
        preview("obsolete");
        send.send(token.is_cancelled()).unwrap();
        Ok(bash("late"))
    });
    io.stream = true;
    a.config.deadline = Duration::from_millis(150);
    assert!(matches!(a.ask("first", &mut io), Err(Error::Paused(_))));
    assert!(recv.recv_timeout(Duration::from_secs(1)).unwrap());
    assert_eq!(io.preview, "live");
    assert_eq!(io.cleared, 1);
    assert!(io.approvals.is_empty());
    assert_eq!(a.state.history, vec![user("first".into())]);
}

#[test]
fn redirect_closes_pending_delegation_and_spends_same_budget() {
    let redirect = Arc::new(AtomicBool::new(false));
    let flag = redirect.clone();
    let (mut a, mut io) = setup(move |r, _, _| {
        if r.tools.len() == 1 {
            flag.store(true, SeqCst);
            return Ok(bash("obsolete"));
        }
        if r.history.len() == 1 {
            return Ok(delegate("cook"));
        }
        assert_eq!(r.history[2]["call_id"], "outer");
        assert!(result(&r.history[2])["interrupted"].is_string());
        assert_eq!(r.history[3], user("new task".into()));
        Ok(answer("redirected"))
    });
    io.steer = Some(Box::new(move || {
        if redirect.swap(false, SeqCst) {
            Steering {
                messages: vec!["new task".into()],
                pause: false,
            }
        } else {
            Steering::default()
        }
    }));
    a.config.max_turns = Some(3);
    assert_eq!(a.ask("start", &mut io).unwrap(), "redirected");
    assert!(a.state.workflow.is_none());
    assert_eq!(a.remaining, Some(0));
    assert_eq!(io.approvals.len(), 1);
}

#[test]
fn steering_after_bash_preserves_result_once_and_pause_retries_user_message() {
    let (mut a, mut io, reqs) = scripted(vec![bash("probe"), answer("resumed")]);
    let log = io.log.clone();
    let mut sent = false;
    io.steer = Some(Box::new(move || {
        if !sent && !log.borrow().ran.is_empty() {
            sent = true;
            Steering {
                messages: vec!["follow up".into()],
                pause: true,
            }
        } else {
            Steering::default()
        }
    }));
    assert!(matches!(a.ask("start", &mut io), Err(Error::Paused(_))));
    assert_eq!(a.state.history[2]["call_id"], "bash-id");
    assert_eq!(a.state.history[3], user("follow up".into()));
    assert_eq!(a.resume(&mut io).unwrap(), "resumed");
    assert_eq!(reqs.lock().unwrap()[1].history.len(), 4);
    assert_eq!(io.log.borrow().ran.len(), 1);
}

#[test]
fn explicit_cook_resumes_between_phases_without_replaying_completed_work() {
    let (mut a, mut io, reqs) = scripted(vec![
        answer("baseline"),
        answer("experiment"),
        answer("verified"),
    ]);
    a.config.max_turns = Some(1);
    assert!(matches!(
        a.explicit(Mode::Cook, "measure", None, &mut io),
        Err(Error::TurnLimit)
    ));
    a.config.max_turns = Some(2);
    assert_eq!(a.resume(&mut io).unwrap(), "verified");
    assert_eq!(io.messages, ["baseline", "experiment", "verified"]);
    assert_eq!(reqs.lock().unwrap()[2].history.len(), 5);
    assert_eq!(a.state.history.len(), 6);
}

#[test]
fn bad_plan_is_retryable_and_delegated_error_closes_outer_call() {
    let (mut a, mut io, _) = scripted(vec![answer("bad")]);
    assert!(matches!(
        a.explicit(Mode::Zerg, "check", None, &mut io),
        Err(Error::Protocol(_))
    ));
    assert!(a.flow().steps.is_empty());
    let (mut a, mut io, _) = scripted(vec![delegate("zerg"), answer("bad"), answer("done")]);
    a.ask("check", &mut io).unwrap();
    assert_eq!(a.state.history[2]["call_id"], "outer");
    assert!(result(&a.state.history[2])["error"].is_string());
    assert!(a.state.workflow.is_none());
}

#[test]
fn hard_interrupt_cancels_inflight_transport_without_accepting_its_call() {
    let interrupt = Cancellation::new();
    let handle = interrupt.clone();
    let (mut a, mut io) = setup(move |_, token, _| {
        handle.cancel();
        assert!(token.is_cancelled());
        Ok(bash("stale"))
    });
    a.cancel = interrupt;
    assert!(matches!(a.ask("test", &mut io), Err(Error::Interrupted)));
    assert_eq!(a.state.history.len(), 1);
    assert!(io.approvals.is_empty());
}

#[test]
fn explicit_agent_is_fresh_without_auto_and_retains_only_final_report() {
    let (mut a, mut io, reqs) = scripted(vec![bash("inspect"), answer("found")]);
    a.config.auto = false;
    a.state.history.push(user("prior".into()));
    a.explicit(Mode::Agent, "investigate", None, &mut io)
        .unwrap();
    let reqs = reqs.lock().unwrap();
    assert_eq!(reqs[0].history, vec![user("investigate".into())]);
    assert_eq!(reqs[1].effort, Some(Effort::Medium));
    assert_eq!(
        a.state.history,
        vec![
            user("prior".into()),
            user("investigate".into()),
            json!({"role":"assistant","content":"found"})
        ]
    );
    assert_eq!(io.messages, ["found"]);
    assert_eq!(a.state.status, Status::Complete);
}

#[test]
fn denied_delegation_never_creates_child() {
    let (mut a, mut io, reqs) = scripted(vec![delegate("agent"), answer("handled")]);
    io.deny = true;
    a.ask("ask", &mut io).unwrap();
    assert_eq!(io.log.borrow().children, 0);
    let reqs = reqs.lock().unwrap();
    assert_eq!(reqs[1].history[2]["call_id"], "outer");
    assert!(
        result(&reqs[1].history[2])["error"]
            .as_str()
            .unwrap()
            .contains("denied")
    );
}

#[test]
fn steering_abandons_both_parallel_workers_and_returns_to_main() {
    let plan = json!([node("one", "read", &[]), node("two", "read", &[])]);
    let arrived = Arc::new(AtomicUsize::new(0));
    let count = arrived.clone();
    let (send, recv) = mpsc::channel();
    let (mut a, mut io) = setup(move |r, token, _| {
        if r.tools.len() == 4 {
            assert_eq!(r.history.len(), 2);
            assert!(
                r.history[0]["content"]
                    .as_str()
                    .unwrap()
                    .contains("Stopped zerg")
            );
            assert_eq!(r.history[1], user("instead".into()));
            return Ok(answer("redirected"));
        }
        if r.history[0]["content"]
            .as_str()
            .unwrap()
            .contains("Plan the user's task")
        {
            return Ok(answer(&plan.to_string()));
        }
        count.fetch_add(1, SeqCst);
        let start = Instant::now();
        while !token.is_cancelled() && start.elapsed() < Duration::from_secs(2) {
            thread::sleep(Duration::from_millis(1));
        }
        send.send(token.is_cancelled()).unwrap();
        Ok(bash("stale"))
    });
    io.steer = Some(Box::new(move || {
        if arrived.compare_exchange(2, 3, SeqCst, SeqCst).is_ok() {
            Steering {
                messages: vec!["instead".into()],
                pause: false,
            }
        } else {
            Steering::default()
        }
    }));
    a.config.max_turns = Some(4);
    assert_eq!(
        a.explicit(Mode::Zerg, "goal", None, &mut io).unwrap(),
        "redirected"
    );
    for _ in 0..2 {
        assert!(recv.recv_timeout(Duration::from_secs(1)).unwrap());
    }
    assert_eq!(a.remaining, Some(0));
    assert!(io.approvals.is_empty());
    assert!(a.state.workflow.is_none());
}

// Offline only. Run with cargo test --release --lib replay_cost -- --ignored --nocapture
#[test]
#[ignore = "synthetic replay timing, not a pass/fail performance threshold"]
fn replay_cost() {
    use crate::{Secret, api::Responses};
    use sha2::{Digest, Sha256};
    use std::hint::black_box;

    fn median<T>(runs: u32, f: impl Fn() -> T) -> Duration {
        black_box(f());
        let mut times = [Duration::ZERO; 11];
        for time in &mut times {
            let start = Instant::now();
            for _ in 0..runs {
                black_box(f());
            }
            *time = start.elapsed() / runs;
        }
        times.sort();
        times[5]
    }

    let api = Responses::new(Secret::new("dummy-test-credential").unwrap());
    let (instructions, tools) = request_config(true);
    let mut req = RequestSpec {
        instructions,
        tools,
        history: vec![user("inspect".into())],
        ..Default::default()
    };
    let measure = |req: &RequestSpec, runs| {
        let body = api.body(req.clone()).unwrap();
        let time = median(runs, || api.body(black_box(req).clone()).unwrap());
        eprintln!(
            "{} bytes, {:x}, median {time:?}",
            body.len(),
            Sha256::digest(&body)
        );
    };
    measure(&req, 2000);
    let text = json!({
        "exit_code":0,"output":"a line of \"tool\" output\n".repeat(320),"timed_out":false
    })
    .to_string();
    for i in 0..128 {
        let id = format!("call-{i}");
        req.history
            .push(json!({"type":"reasoning","encrypted_content":"x".repeat(1024)}));
        req.history
            .push(call("bash", json!({"command":"echo test"}), &id));
        req.history.push(output(&id, text.clone()));
    }
    measure(&req, 16);
    let url = format!("data:image/png;base64,{}", "A".repeat(4 * 1024 * 1024));
    let image = json!([{"type":"input_image","image_url":url}]);
    eprintln!(
        "image clone + wrap, median {:?}",
        median(24, || user(image.clone()))
    );
    req.history.push(user(image));
    measure(&req, 5);
}

#[test]
fn local_long_workflow_preserves_checkpoint_and_executes_each_command_once() {
    struct Worker(AtomicUsize);
    impl Transport for Worker {
        fn local(&self) -> bool {
            true
        }
        fn local_window(&self) -> Option<usize> {
            Some(32768)
        }
        fn create(&self, spec: RequestSpec, _: Cancellation, _: Preview) -> Result<Response> {
            let n = self.0.fetch_add(1, SeqCst);
            assert_eq!(spec.history[0], user("goal".into()));
            assert!(crate::local_context::estimate(&spec.history) < 23552);
            if n > 0 {
                assert_eq!(
                    spec.history.last().unwrap()["call_id"],
                    format!("call{}", n - 1)
                );
            }
            if n == 40 {
                return Ok(answer("done"));
            }
            assert!(n < 40);
            Ok(response(vec![call(
                "bash",
                json!({"command":format!("step{n}")}),
                &format!("call{n}"),
            )]))
        }
    }
    struct Logs(Rc<RefCell<Vec<String>>>);
    impl Runner for Logs {
        fn run(&self, cmd: &str) -> Result<ToolResult> {
            self.0.borrow_mut().push(cmd.into());
            Ok(ToolResult {
                exit_code: 0,
                output: "1234567890".repeat(3000),
                timed_out: false,
                full_output_path: None,
            })
        }
        fn report(&self, _: &str) -> Result<Report> {
            unreachable!()
        }
    }
    #[derive(Default)]
    struct Count(usize);
    impl AgentIo for Count {
        fn checkpoint(&mut self, _: &Checkpoint) -> Result<()> {
            Ok(())
        }
        fn context_usage(&mut self, used: usize, limit: usize, compressed: bool) {
            assert!(used < limit);
            self.0 += usize::from(compressed);
        }
    }
    let log = Rc::new(RefCell::new(Vec::new()));
    let mut agent = Agent::new(
        Arc::new(Worker(AtomicUsize::new(0))),
        Box::new(Logs(log.clone())),
        Checkpoint::default(),
    );
    let mut io = Count::default();
    agent.ask("goal", &mut io).unwrap();
    assert!(io.0 >= 39);
    assert_eq!(
        *log.borrow(),
        (0..40).map(|n| format!("step{n}")).collect::<Vec<_>>()
    );
    assert_eq!(agent.state.history.len(), 82);
    assert!(crate::local_context::estimate(&agent.state.history) > 1_000_000);
}
