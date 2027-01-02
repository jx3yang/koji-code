//! Synchronous conversation owner. Construct with `Agent::new(transport, runner, state)`
//! (use Session::restore or Checkpoint::default), set `config` and `state.ask`, then
//! call `ask`, `explicit` or `resume`. Each entry starts a new shared request budget.
//! Save the supplied checkpoint synchronously in AgentIo::checkpoint; on storage,
//! approval or runner errors stop the session and restore from disk before retrying.
//!
//! ```no_run
//! use koji_code::{agent::{Agent, AgentIo}, session::{Session, Checkpoint},
//!     Mode, Result, Runner, Secret, Tier, Transport};
//! use std::sync::Arc;
//!
//! struct Console<'a> { session: &'a Session, key: &'a Secret }
//! impl AgentIo for Console<'_> {
//!     fn checkpoint(&mut self, state: &Checkpoint) -> Result<()> {
//!         self.session.save(state, self.key)
//!     }
//!     // Implement approve for fresh terminal confirmation; otherwise manual
//!     // mode denies everything. Implement emit for sanitized answer display.
//! }
//!
//! fn run(api: Arc<dyn Transport>, shell: Box<dyn Runner>, io: &mut Console,
//!        resume: bool, ask: bool, no_auto: bool, turns: Option<usize>) -> Result<String> {
//!     let state = if resume { io.session.restore()? } else { Checkpoint::default() };
//!     let mut agent = Agent::new(api, shell, state);
//!     agent.state.ask |= ask; // Never downgrade a restored approval requirement.
//!     agent.config.auto = !no_auto;
//!     agent.config.max_turns = turns;
//!     if resume { return agent.resume(io); }
//!     agent.explicit(Mode::Agent, "Inspect the build", Some(Tier::Small), io)?;
//!     agent.ask("Summarize the risks", io)
//! }
//! ```
use crate::{
    Cancellation, Content, Error, History, Mode, Preview, RequestSpec, Response, Result, Runner,
    Status, Tier, ToolResult, Transport,
    api::{REQUEST_DEADLINE, is_compaction, strict_json},
    prompts::request_config,
    session::{Checkpoint, ToolRecord, ToolStatus, Workflow},
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    sync::{Arc, mpsc},
    thread,
    time::{Duration, Instant},
};

/// Native chat preferences shared with the bridge. Worker tiers stay independent.
#[derive(Debug, Clone, serde::Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ChatSettings {
    pub model: String,
    pub effort: Option<crate::Effort>,
    pub verbosity: crate::Verbosity,
    pub stream: bool,
    pub max_output_tokens: Option<u32>,
    pub service_tier: Option<crate::ServiceTier>,
    pub timeout: u32,
}
impl Default for ChatSettings {
    fn default() -> Self {
        Self {
            model: crate::api::DEFAULT_MODEL.into(),
            effort: Some(crate::Effort::Medium),
            verbosity: crate::Verbosity::Low,
            stream: true,
            max_output_tokens: None,
            service_tier: None,
            timeout: REQUEST_DEADLINE.as_secs() as u32,
        }
    }
}

#[derive(Debug, Clone)]
pub struct Config {
    pub chat: Option<ChatSettings>,
    pub auto: bool,
    pub max_turns: Option<usize>,
    pub deadline: Duration,
}
impl Default for Config {
    fn default() -> Self {
        Self {
            auto: true,
            chat: None,
            max_turns: None,
            deadline: REQUEST_DEADLINE,
        }
    }
}

#[derive(Default, Debug)]
pub struct Steering {
    pub messages: Vec<Content>,
    pub pause: bool,
}

/// The only values which may cross the approval boundary.
#[derive(Debug, Deserialize, PartialEq, Eq)]
#[serde(
    tag = "name",
    content = "arguments",
    rename_all = "lowercase",
    deny_unknown_fields
)]
pub enum Proposal {
    Bash { command: String },
    Agent { task: String, tier: Tier },
    Zerg { task: String },
    Cook { task: String },
}
impl Proposal {
    pub fn value(&self) -> &str {
        match self {
            Self::Bash { command } => command,
            Self::Agent { task, .. } | Self::Zerg { task } | Self::Cook { task } => task,
        }
    }
    pub fn mode(&self) -> Option<Mode> {
        match self {
            Self::Bash { .. } => None,
            Self::Agent { .. } => Some(Mode::Agent),
            Self::Zerg { .. } => Some(Mode::Zerg),
            Self::Cook { .. } => Some(Mode::Cook),
        }
    }
}

/// All callbacks run on the caller thread. Display text is untrusted. Emit includes
/// intermediate messages and the final answer (do not print the return value twice).
pub trait AgentIo {
    fn checkpoint(&mut self, state: &Checkpoint) -> Result<()>;
    /// Called separately for every eligible delegation and command. Manual approval
    /// must use a fresh operator response; the default fails closed in manual mode.
    fn approve(&mut self, _proposal: &Proposal, manual: bool) -> Result<bool> {
        Ok(!manual)
    }
    fn emit(&mut self, _text: &str) {}
    fn info(&mut self, _text: &str) {}
    fn context_usage(&mut self, _used: usize, _limit: usize, _compacted: bool) {}
    fn context_compacted(&mut self) {
        self.info("Context compacted. Full transcript retained locally.");
    }
    /// Opt in to sanitized activity metadata, separate from model history.
    fn record_tools(&self) -> bool {
        false
    }
    fn tool_record(&mut self, _record: &ToolRecord) {}
    fn thinking(&mut self, _step: usize, _active: usize, _remaining: Option<usize>) {}
    fn command_finished(&mut self, _command: &str, _result: &ToolResult, _elapsed: Duration) {}
    fn request_finished(&mut self, _elapsed: Duration, _input_tokens: u64, _saved_bytes: usize) {}
    /// Opt in to SSE for main chat only. Clear speculative text in `end_preview`.
    fn streaming(&self) -> bool {
        false
    }
    fn preview(&mut self, _delta: &str) {}
    fn end_preview(&mut self) {}
    /// Ordered transport IDs for the user messages awaiting this checkpoint.
    fn pending_steer_ids(&self) -> &[String] {
        &[]
    }
    /// Non-blocking drain. Polled at most 50 ms apart while awaiting a response,
    /// and at action boundaries. A running command completes before steering.
    fn steer(&mut self) -> Steering {
        Steering::default()
    }
}

pub struct Agent {
    transport: Arc<dyn Transport>,
    pub(crate) runner: Box<dyn Runner>,
    pub state: Checkpoint,
    pub config: Config,
    /// Hard interrupt only. Assign the same token to Shell::with_cancellation.
    /// For a resumable pause, return Steering { pause: true, .. } instead.
    pub cancel: Cancellation,
    pub remaining: Option<usize>,
    // A delegation may contain a shell call, but acceptance is serialized.
    active_tools: Vec<(usize, Instant)>,
    indexed_through: usize,
}

// Distinguish model failures from identically typed errors raised by a callback
// or runner. Only model failures may become node verdicts or delegation results.
pub(crate) enum Stop {
    Restart,
    Model(Error),
    Fatal(Error),
}
impl From<Error> for Stop {
    fn from(error: Error) -> Self {
        Self::Fatal(error)
    }
}
pub(crate) type Run<T> = std::result::Result<T, Stop>;

#[derive(Default)]
pub(crate) struct Job {
    pub key: Option<String>,
    pub tier: Option<Tier>,
    pub runner: Option<Box<dyn Runner>>,
    pub answer: Option<String>,
}

struct Call {
    id: String,
    proposal: Proposal,
}
fn parse_call(item: &Value) -> Result<Call> {
    let id = item["call_id"]
        .as_str()
        .filter(|id| !id.trim().is_empty() && !id.contains('\0'))
        .ok_or_else(|| Error::Protocol("Missing call ID.".into()))?;
    let invalid = || Error::Protocol("Invalid tool or arguments.".into());
    let arguments = strict_json(item["arguments"].as_str().ok_or_else(invalid)?.as_bytes())
        .map_err(|_| invalid())?;
    // Serde also supports positional structs and externally tagged enum objects;
    // neither is valid under the advertised JSON schemas.
    if !item["name"].is_string()
        || !arguments.is_object()
        || arguments.get("tier").is_some_and(|t| !t.is_string())
    {
        return Err(invalid());
    }
    let proposal: Proposal = serde_json::from_value(Value::from_iter([
        ("name", item["name"].clone()),
        ("arguments", arguments),
    ]))
    .map_err(|_| invalid())?;
    if proposal.value().trim().is_empty() || proposal.value().contains('\0') {
        return Err(invalid());
    }
    Ok(Call {
        id: id.to_owned(),
        proposal,
    })
}

fn inspect(items: &History) -> Result<(String, Option<Call>)> {
    let mut call = None;
    let mut spoken = vec![];
    for item in items {
        match item["type"].as_str() {
            Some("function_call") if call.is_some() => {
                return Err(Error::Protocol(
                    "Expected one call per step. No commands executed this step.".into(),
                ));
            }
            Some("function_call") => call = Some(parse_call(item)?),
            Some("message") => {
                let invalid = || Error::Protocol("Invalid message content.".into());
                for part in item["content"].as_array().ok_or_else(invalid)? {
                    if !part.is_object() {
                        return Err(invalid());
                    }
                    if let Some(text) = ["text", "refusal"]
                        .iter()
                        .find_map(|key| part[*key].as_str().filter(|s| !s.is_empty()))
                    {
                        spoken.push(text);
                    }
                }
            }
            None | Some("function_call_output") => {
                return Err(Error::Protocol("Unexpected response item.".into()));
            }
            _ => (), // preserve reasoning and phase metadata verbatim
        }
    }
    if call.is_none() && spoken.is_empty() {
        return Err(Error::Protocol("No answer or tool call received.".into()));
    }
    Ok((spoken.join("\n"), call))
}

// json! serializes its arguments into new Values. Move the owned payloads instead,
// especially for image data URLs and already encoded tool output.
fn output(id: &str, text: String) -> Value {
    Value::from_iter([
        ("type", "function_call_output".into()),
        ("call_id", id.into()),
        ("output", Value::String(text)),
    ])
}
fn user(content: Content) -> Value {
    Value::from_iter([("role", "user".into()), ("content", content)])
}

impl Agent {
    pub fn new(transport: Arc<dyn Transport>, runner: Box<dyn Runner>, state: Checkpoint) -> Self {
        Self {
            transport,
            runner,
            state,
            config: Config::default(),
            cancel: Cancellation::new(),
            remaining: None,
            active_tools: Vec::new(),
            indexed_through: 0,
        }
    }

    /// Start a chat turn. Content can be a string or Responses input parts.
    pub fn ask(&mut self, prompt: impl Into<Content>, io: &mut dyn AgentIo) -> Result<String> {
        self.ensure_idle()?;
        self.indexed_through = self.state.history.len();
        self.state.history.push(user(prompt.into()));
        self.drive(io)
    }
    /// Explicit modes work even when automatic delegation is disabled.
    pub fn explicit(
        &mut self,
        mode: Mode,
        task: impl Into<Content>,
        tier: Option<Tier>,
        io: &mut dyn AgentIo,
    ) -> Result<String> {
        self.ensure_idle()?;
        self.indexed_through = self.state.history.len();
        self.begin_tool(Some(mode), "", io)?;
        let mut flow = Workflow::new(mode, task.into());
        if mode == Mode::Agent {
            flow.tier = Some(tier.unwrap_or(Tier::Medium));
        }
        self.state.workflow = Some(flow);
        self.drive(io)
    }
    fn ensure_idle(&self) -> Result<()> {
        if self.state.workflow.is_some() {
            return Err(Error::Protocol(
                "Mode paused. Use /continue to resume or /clear to discard it.".into(),
            ));
        }
        Ok(())
    }
    /// Resume pending work before continuing the parent. Never replay the last
    /// command: Session::restore already reconciles proposed/executing checkpoints.
    pub fn resume(&mut self, io: &mut dyn AgentIo) -> Result<String> {
        self.indexed_through = self.state.history.len();
        if self.state.workflow.is_none() {
            let last = self
                .state
                .history
                .last()
                .ok_or_else(|| Error::Protocol("No task to continue.".into()))?;
            if last["role"] != "user" {
                self.state.history.push(user("Continue the task from the saved conversation. Check changes before repeating actions. Temporary scratch files may have expired.".into()));
            }
        }
        self.drive(io)
    }
    fn drive(&mut self, io: &mut dyn AgentIo) -> Result<String> {
        self.remaining = self.config.max_turns;
        loop {
            let result = match self.state.workflow.as_ref() {
                Some(flow) if flow.call_id.is_some() => self.delegate(io).map(|_| None),
                Some(_) => self.workflow(io).map(Some),
                None => self
                    .group(vec![Job::default()], false, io)
                    .map(|mut answers| answers.pop()),
            };
            match result {
                Ok(Some(answer)) => return Ok(answer),
                Ok(None) | Err(Stop::Restart) => continue,
                Err(Stop::Fatal(e) | Stop::Model(e)) => {
                    if !self.active_tools.is_empty() {
                        let status = match e {
                            Error::Interrupted
                            | Error::Paused(_)
                            | Error::TurnLimit
                            | Error::ConnectionLost(_) => ToolStatus::Interrupted,
                            _ => ToolStatus::Failed,
                        };
                        while !self.active_tools.is_empty() {
                            self.end_tool(status, io);
                        }
                        // Preserve Proposed/Executing for conservative recovery.
                        io.checkpoint(&self.state)?;
                    }
                    return Err(e);
                }
            }
        }
    }
    fn delegate(&mut self, io: &mut dyn AgentIo) -> Run<()> {
        if !self.config.auto {
            return Err(Error::Protocol(
                "Pending delegation requires resume without --no-auto.".into(),
            )
            .into());
        }
        let mode = self.flow().mode;
        let result = match self.workflow(io) {
            Ok(report) => {
                let mut value = json!(self.runner.report(&report)?);
                value["mode"] = json!(mode);
                value
            }
            Err(Stop::Model(e)) => json!({"mode":mode,"error":e.to_string()}),
            Err(other) => return Err(other),
        };
        self.end_tool(
            if result.get("error").is_some() {
                ToolStatus::Failed
            } else {
                ToolStatus::Completed
            },
            io,
        );
        let id = self.state.workflow.take().unwrap().call_id.unwrap();
        self.state.history.push(output(&id, result.to_string()));
        self.save(Status::Working, io)?;
        Ok(())
    }

    pub(crate) fn save(&mut self, status: Status, io: &mut dyn AgentIo) -> Result<()> {
        self.state.status = status;
        // A failed checkpoint must never be retried by error cleanup.
        self.state
            .index_history(self.indexed_through, io.pending_steer_ids())
            .and_then(|_| io.checkpoint(&self.state))
            .inspect_err(|_| self.active_tools.clear())?;
        self.indexed_through = self.state.history.len();
        Ok(())
    }
    fn begin_tool(
        &mut self,
        mode: Option<Mode>,
        command: &str,
        io: &mut dyn AgentIo,
    ) -> Result<()> {
        if io.record_tools() {
            let record = ToolRecord::start(mode, command, self.state.history.len())?;
            self.active_tools
                .push((self.state.tool_records.len(), Instant::now()));
            io.tool_record(&record);
            self.state.tool_records.push(record);
        }
        Ok(())
    }
    pub(crate) fn end_tool(&mut self, status: ToolStatus, io: &mut dyn AgentIo) {
        if let Some((index, start)) = self.active_tools.pop() {
            let record = &mut self.state.tool_records[index];
            record.status = status;
            record.duration_ms = start.elapsed().as_millis() as u64;
            io.tool_record(record);
        }
    }
    pub(crate) fn flow(&self) -> &Workflow {
        self.state.workflow.as_ref().expect("active workflow")
    }
    pub(crate) fn flow_mut(&mut self) -> &mut Workflow {
        self.state.workflow.as_mut().expect("active workflow")
    }
    pub(crate) fn history(&mut self, key: Option<&str>) -> &mut History {
        if let Some(key) = key {
            let flow = self.state.workflow.as_mut().unwrap();
            let step = flow.steps.get_mut(key).unwrap();
            if let Some(history) = step.history.as_mut().or(flow.history.as_mut()) {
                return history;
            }
        }
        &mut self.state.history
    }
    fn check_cancel(&self) -> Result<()> {
        if self.cancel.is_cancelled() {
            return Err(Error::Interrupted);
        }
        Ok(())
    }
    /// Resolve a pending delegation before accepting a replacement instruction.
    pub fn redirect_workflow(&mut self, io: &mut dyn AgentIo) {
        if let Some(flow) = self.state.workflow.take() {
            self.end_tool(ToolStatus::Interrupted, io);
            let note = format!(
                "Stopped {} for new instructions. Prior commands may have changed the workspace. Inspect before proceeding; do not repeat denied actions.",
                flow.mode
            );
            let item = match flow.call_id {
                Some(id) => output(&id, json!({"interrupted":note}).to_string()),
                None => user(format!("Original task: {}\n{note}", prompt_text(&flow.task)).into()),
            };
            self.state.history.push(item);
            io.info(&format!(
                "{} stopped · returning to main conversation",
                flow.mode
            ));
        }
    }
    fn steer(&mut self, io: &mut dyn AgentIo) -> Run<()> {
        self.check_cancel()?;
        let Steering { messages, pause } = io.steer();
        let redirect = !messages.is_empty();
        if redirect {
            self.redirect_workflow(io);
            self.state.history.extend(messages.into_iter().map(user));
            self.save(Status::Working, io)?;
        }
        if pause {
            self.save(Status::Paused, io)?;
            return Err(Error::Paused("Paused by operator.".into()).into());
        }
        if redirect {
            return Err(Stop::Restart);
        }
        Ok(())
    }
}

pub(crate) fn prompt_text(content: &Content) -> String {
    if let Some(text) = content.as_str() {
        return text.to_owned();
    }
    content
        .as_array()
        .into_iter()
        .flatten()
        .filter(|part| part["type"] == "input_text")
        .filter_map(|part| part["text"].as_str())
        .collect::<Vec<_>>()
        .join("\n")
}

// Only compact the outgoing snapshot. An accepted encrypted compaction item
// replaces the earlier prefix. Keep its suffix in order, including configuration
// updates, and apply the existing shell-output limits within that window.
fn replay(history: &History) -> (History, usize) {
    let mut recent = 0;
    let mut bytes = 0;
    let mut saved = 0;
    let mut items = Vec::with_capacity(history.len());
    let mut unmatched_result = false;
    for item in history.iter().rev() {
        // There is at most one pending call in each Koji history. If a
        // marker splits a pair, replay past it rather than orphan the result.
        let kind = item["type"].as_str();
        match kind {
            Some("function_call_output") => unmatched_result = true,
            Some("function_call") => unmatched_result = false,
            Some("compaction") if !unmatched_result && is_compaction(item) => {
                items.push(item.clone());
                break;
            }
            _ => (),
        }
        if kind == Some("function_call_output")
            && let Some(raw) = item["output"].as_str()
        {
            recent += 1;
            bytes += raw.len();
            if recent > 8
                && bytes > 128 * 1024
                && raw.len() > 1024
                && let Ok(mut result) = serde_json::from_str::<Value>(raw)
                && result["exit_code"].is_i64()
                && let Some(text) = result["output"].as_str()
                && text.len() > 1024
            {
                let head = &text[..text.floor_char_boundary(384)];
                let tail = &text[text.ceil_char_boundary(text.len() - 384)..];
                result["output"] = format!("{head}\n[older output compacted]\n{tail}").into();
                let short = result.to_string();
                if short.len() < raw.len() {
                    saved += raw.len() - short.len();
                    let mut entry = item.clone();
                    entry["output"] = short.into();
                    items.push(entry);
                    continue;
                }
            }
        }
        items.push(item.clone());
    }
    items.reverse();
    (items, saved)
}

enum Event {
    Context(usize, usize, bool),
    Text(String),
    Done(usize, Result<Response>, Duration, usize),
}

impl Agent {
    // Detached requests own only snapshots, the transport, cancellation and a
    // disposable sender. Never join DNS/TLS; a late result cannot reach another round.
    fn batch(
        &mut self,
        jobs: &[&mut Job],
        stream: bool,
        io: &mut dyn AgentIo,
    ) -> Run<Vec<Result<Response>>> {
        let start = Instant::now();
        self.check_cancel()?;
        let cancel = self.cancel.child_token();
        let _guard = cancel.clone().drop_guard();
        let (tx, rx) = mpsc::channel();
        let mut responses: Vec<_> = (0..jobs.len()).map(|_| None).collect();
        let chat = self.config.chat.as_ref().filter(|_| jobs[0].tier.is_none());
        let deadline = chat.map_or(self.config.deadline, |s| {
            Duration::from_secs(s.timeout.into())
        });
        for (index, job) in jobs.iter().enumerate() {
            let (instructions, tools) = request_config(job.key.is_none() && self.config.auto);
            let local = self.transport.local();
            let full = self.history(job.key.as_deref());
            let (history, saved) = if local {
                (full.clone(), 0)
            } else {
                replay(full)
            };
            let mut spec = RequestSpec {
                instructions,
                tools,
                stream,
                history,
                ..Default::default()
            };
            if let Some(tier) = job.tier {
                let (model, effort) = tier.route();
                spec.model = model.map(str::to_owned);
                spec.effort = Some(effort);
            } else if let Some(s) = &self.config.chat {
                spec.model = Some(s.model.clone());
                spec.effort = s.effort;
                spec.max_output_tokens = s.max_output_tokens;
                spec.service_tier = s.service_tier;
                spec.verbosity = Some(s.verbosity);
                spec.deadline = Some(deadline);
            }
            let preview: Preview = if stream {
                let sender = tx.clone();
                Some(Arc::new(move |text| {
                    let _ = sender.send(Event::Text(text.to_owned()));
                }))
            } else {
                None
            };
            let token = cancel.child_token();
            let transport = self.transport.clone();
            let sender = tx.clone();
            thread::Builder::new()
                .spawn(move || {
                    if token.is_cancelled() {
                        return;
                    }
                    let started = Instant::now();
                    let response = if local {
                        crate::local_request::send(
                            transport.as_ref(),
                            spec,
                            token,
                            preview,
                            |used, limit, changed| {
                                let _ = sender.send(Event::Context(used, limit, changed));
                            },
                        )
                    } else {
                        transport.create(spec, token, preview)
                    };
                    let _ = sender.send(Event::Done(index, response, started.elapsed(), saved));
                })
                .map_err(Error::from)?;
        }
        drop(tx);
        if let Some(left) = &mut self.remaining {
            *left -= jobs.len();
        }
        let mut pending = jobs.len();
        let mut failure = None;
        while pending > 0 {
            let wait = deadline.saturating_sub(start.elapsed());
            if wait.is_zero() {
                failure = Some(format!(
                    "Model request exceeded {}s.",
                    deadline.as_secs_f64()
                ));
                break;
            }
            let event = match rx.recv_timeout(wait.min(Duration::from_millis(50))) {
                Ok(event) => Some(event),
                Err(mpsc::RecvTimeoutError::Timeout) => None,
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    failure = Some("Model request interrupted.".into());
                    break;
                }
            };
            // Count all returned usage before acting on any proposal or steering.
            for event in event.into_iter().chain(rx.try_iter().take(64)) {
                match event {
                    Event::Context(used, limit, changed) => io.context_usage(used, limit, changed),
                    Event::Text(text) => io.preview(&text),
                    Event::Done(index, response, elapsed, saved) => {
                        io.request_finished(
                            elapsed,
                            response.as_ref().map_or(0, |r| r.usage.input_tokens),
                            saved,
                        );
                        match &response {
                            Ok(r) => self.state.usage += r.usage,
                            Err(e @ (Error::ConnectionLost(_) | Error::Interrupted)) => {
                                failure = Some(e.to_string())
                            }
                            _ => (),
                        }
                        responses[index] = Some(response);
                        pending -= 1;
                    }
                }
            }
            self.steer(io)?;
        }
        self.check_cancel()?;
        if let Some(reason) = failure {
            cancel.cancel();
            self.save(Status::Paused, io)?;
            return Err(
                Error::Paused(format!("{reason} No proposals from this round ran.")).into(),
            );
        }
        Ok(responses.into_iter().map(Option::unwrap).collect())
    }

    /// Jobs are in deterministic acceptance order, regardless of network order.
    pub(crate) fn group(
        &mut self,
        mut jobs: Vec<Job>,
        isolate: bool,
        io: &mut dyn AgentIo,
    ) -> Run<Vec<String>> {
        let mut step = 0;
        loop {
            let mut pending: Vec<_> = jobs.iter_mut().filter(|job| job.answer.is_none()).collect();
            if pending.is_empty() {
                break;
            }
            if step == 0 {
                self.save(Status::Working, io)?;
            }
            // The local server has one inference slot. Give each worker its own deadline.
            let width = if self.transport.local() { 1 } else { 3 };
            pending.truncate(self.remaining.unwrap_or(width).min(width));
            if pending.is_empty() {
                self.save(Status::Paused, io)?;
                return Err(Error::TurnLimit.into());
            }
            step += 1;
            let count = pending.len();
            io.thinking(step, count, self.remaining);
            let stream = pending[0].key.is_none()
                && io.streaming()
                && self.config.chat.as_ref().is_none_or(|s| s.stream);
            let batch = self.batch(&pending, stream, io);
            if stream {
                io.end_preview();
            }
            let responses = batch?;
            for (index, (job, response)) in pending.into_iter().zip(responses).enumerate() {
                let last = self.remaining == Some(0) && index + 1 == count;
                let result = match response {
                    Ok(r) => self.accept(job, r, last, io),
                    Err(e @ (Error::Api(_) | Error::Rejected(..) | Error::Protocol(_))) => {
                        Err(Stop::Model(e))
                    }
                    Err(e) => Err(Stop::Fatal(e)),
                };
                match result {
                    Err(Stop::Model(e)) if isolate => {
                        self.complete(job, format!("FAIL\n{e}"), io)?
                    }
                    other => other?,
                }
                self.steer(io)?;
                if job.key.is_none() && self.state.workflow.is_some() {
                    return Err(Stop::Restart);
                }
            }
        }
        Ok(jobs.into_iter().map(|job| job.answer.unwrap()).collect())
    }
    fn complete(&mut self, job: &mut Job, answer: String, io: &mut dyn AgentIo) -> Result<()> {
        job.answer = Some(answer);
        if let Some(key) = &job.key {
            self.flow_mut().active = Some(key.clone());
            self.flow_mut().steps.get_mut(key).unwrap().answer = job.answer.clone();
            self.save(Status::Working, io)
        } else {
            self.save(Status::Complete, io)
        }
    }

    fn accept(
        &mut self,
        job: &mut Job,
        response: Response,
        last: bool,
        io: &mut dyn AgentIo,
    ) -> Run<()> {
        let (spoken, call) = inspect(&response.output).map_err(Stop::Model)?;
        if response.output.iter().any(is_compaction) {
            io.context_compacted();
        }
        let key = job.key.as_deref();
        if let Some(key) = key {
            self.flow_mut().active = Some(key.to_owned());
        }
        let history = self.history(key);
        let before = history.len();
        history.extend(response.output);
        let visible = key.is_none() || (job.runner.is_none() && self.flow().call_id.is_none());
        if visible && !spoken.is_empty() {
            io.emit(&spoken);
        }
        let Some(Call { id, proposal }) = call else {
            self.complete(job, spoken, io)?;
            return Ok(());
        };
        if last {
            self.history(key).push(output(
                &id,
                "Paused before execution. Propose this tool call again if still needed.".into(),
            ));
            self.save(Status::Paused, io)?;
            return Err(Error::TurnLimit.into());
        }
        self.begin_tool(proposal.mode(), proposal.value(), io)?;
        self.save(Status::Proposed, io)?;
        self.check_cancel()?;
        let mode = proposal.mode();
        let value = proposal.value();
        let error = |message: &str| json!({"error":message}).to_string();
        let mut status = ToolStatus::Denied;
        let result = if mode.is_some() && (key.is_some() || !self.config.auto) {
            error("Delegation disabled. Do not retry.")
        } else if mode.is_none() && value.trim_start().starts_with("koji:") {
            error("Legacy koji: commands are disabled. Use only available native tools.")
        } else if !io.approve(&proposal, self.state.ask)? {
            if let Some(key) = key {
                self.flow_mut().steps.get_mut(key).unwrap().denied = true;
            }
            if mode.is_some() {
                error("User denied this delegation. Do not retry it.")
            } else {
                error("User denied this command. Do not retry it.")
            }
        } else if let Some(mode) = mode {
            self.check_cancel()?;
            let mut flow = Workflow::new(mode, value.into());
            flow.call_id = Some(id);
            if let Proposal::Agent { tier, .. } = proposal {
                flow.tier = Some(tier);
            } else {
                // Fork *before* the outer response, never replay an open call.
                flow.history = Some(self.state.history[..before].to_vec());
            }
            self.state.workflow = Some(flow);
            self.save(Status::Working, io)?;
            return Ok(());
        } else {
            self.check_cancel()?;
            self.save(Status::Executing, io)?;
            let start = Instant::now();
            let runner = job.runner.as_deref().unwrap_or(self.runner.as_ref());
            let result = runner.run(value).inspect_err(|e| {
                if let Error::Io(err) = e {
                    crate::diagnostics::io_failure("shell.run", err);
                }
            })?;
            status = if result.exit_code == 0 && !result.timed_out {
                ToolStatus::Completed
            } else {
                ToolStatus::Failed
            };
            io.command_finished(value, &result, start.elapsed());
            serde_json::to_string(&result).expect("ToolResult is JSON")
        };
        self.end_tool(status, io);
        self.history(key).push(output(&id, result));
        self.save(Status::Working, io)?;
        Ok(())
    }
}

#[cfg(test)]
#[path = "agent_tests.rs"]
mod tests;
