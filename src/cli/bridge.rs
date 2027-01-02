//! One Nightwire turn. One reader frames stdin; only the conversation owner
//! interprets messages, writes stdout, accepts proposals and saves checkpoints.
use super::*;
use base64::{Engine, engine::general_purpose::STANDARD};
use koji_code::{
    Preview, Report, RequestSpec, Response, Runner, Transport,
    session::{ToolRecord, ToolStatus, valid_id},
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    cell::RefCell, collections::HashSet, ffi::OsStr, io::BufRead, path::Path, rc::Rc, sync::mpsc,
    thread,
};

// Only fixed reason codes cross the wire, never paths, provider errors or input.
type Turn<T> = std::result::Result<T, &'static str>;

trait Wire {
    fn send(&self, event: Value) -> io::Result<()>;
    fn line(&self) -> io::Result<String>;
    fn poll(&self) -> io::Result<Option<String>>;
}

struct Pipe<W> {
    input: mpsc::Receiver<io::Result<String>>,
    output: RefCell<W>,
}

impl<W: Write> Wire for Pipe<W> {
    fn send(&self, event: Value) -> io::Result<()> {
        let mut out = self.output.borrow_mut();
        writeln!(out, "{event}")
            .and_then(|_| out.flush())
            .inspect_err(|e| koji_code::diagnostics::io_failure("bridge.write", e))
    }

    fn line(&self) -> io::Result<String> {
        self.input
            .recv()
            .map_err(|_| io::ErrorKind::UnexpectedEof)?
    }

    fn poll(&self) -> io::Result<Option<String>> {
        // EOF is valid after a complete request, but never an approval.
        self.input.try_recv().ok().transpose()
    }
}

fn read_lines(mut reader: impl BufRead, sender: mpsc::SyncSender<io::Result<String>>) {
    loop {
        let mut line = String::new();
        match reader.read_line(&mut line) {
            Ok(0) => return,
            Ok(_) if line.ends_with('\n') => {
                line.pop();
                if line.ends_with('\r') {
                    line.pop();
                }
                if sender.send(Ok(line)).is_err() {
                    return;
                }
            }
            other => {
                let _ = sender.send(Err(other
                    .err()
                    .unwrap_or_else(|| io::ErrorKind::UnexpectedEof.into())));
                return;
            }
        }
    }
}

#[derive(Deserialize)]
#[serde(tag = "type", deny_unknown_fields)]
enum Control {
    #[serde(rename = "steer")]
    Steer { id: String, text: String },
}

#[derive(Default)]
struct Corrections {
    seen: HashSet<String>,
    queued: Vec<(String, String)>,
    awaiting_save: Vec<String>,
}

impl Corrections {
    fn receive(&mut self, line: &str) -> io::Result<()> {
        let Control::Steer { id, text } =
            serde_json::from_str(line).map_err(|_| io::ErrorKind::InvalidData)?;
        if id.trim().is_empty() || id.len() > 128 || text.trim().is_empty() {
            return Err(io::ErrorKind::InvalidData.into());
        }
        if self.seen.insert(id.clone()) {
            self.queued.push((id, text));
        }
        Ok(())
    }
}

// Nullable fields must still be present. In particular, a missing session is
// not permission to start a new, automatically approved conversation.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    prompt: String,
    #[serde(deserialize_with = "Option::deserialize")]
    session: Option<String>,
    #[serde(deserialize_with = "Option::deserialize")]
    model: Option<String>,
    #[serde(deserialize_with = "Option::deserialize")]
    effort: Option<String>,
    images: Vec<PathBuf>,
    writable: bool,
    network: bool,
    windows_access: bool,
    full_host: bool,
    #[serde(deserialize_with = "Option::deserialize")]
    sandbox: Option<Vec<String>>,
}

impl Request {
    fn parse(line: &str) -> Turn<Self> {
        // Serde structs also accept positional arrays. Require named fields.
        let line = line.trim_start_matches('\u{feff}');
        if !line.trim_start().starts_with('{') {
            return Err("request");
        }
        let req: Self = serde_json::from_str(line).map_err(|_| "request")?;
        if req.session.as_deref().is_some_and(|s| !valid_id(s)) {
            return Err("session");
        }
        if req.prompt.trim().is_empty() && req.images.is_empty() {
            return Err("request");
        }
        Ok(req)
    }

    fn content(&self) -> Turn<(Option<Mode>, Value)> {
        if self.images.is_empty() {
            if let Some((name, task)) = self.prompt.split_once(' ')
                && let Some(mode) = match name {
                    "!agent" => Some(Mode::Agent),
                    "!swarm" | "!zerg" => Some(Mode::Zerg),
                    "!cook" => Some(Mode::Cook),
                    _ => None,
                }
                && !task.trim().is_empty()
            {
                return Ok((Some(mode), task.trim().into()));
            }
            return Ok((None, self.prompt.as_str().into()));
        }
        let mut parts = vec![json!({"type":"input_text", "text":self.prompt})];
        for path in &self.images {
            let ext = path
                .extension()
                .and_then(|s| s.to_str())
                .ok_or("image")?
                .to_ascii_lowercase();
            let mime = match ext.as_str() {
                "jpg" | "jpeg" => "jpeg",
                "png" | "gif" | "webp" => &ext,
                _ => return Err("image"),
            };
            let data = STANDARD.encode(fs::read(path).map_err(|_| "image")?);
            parts.push(json!({"type":"input_image", "image_url":format!("data:image/{mime};base64,{data}")}));
        }
        Ok((None, Value::Array(parts)))
    }
}

// Match Nightwire's absolute PATH lookup, including packaged Windows builds.
// A sandbox argv is not an arbitrary host command or a place for extra flags.
fn codex(dir: PathBuf) -> Option<PathBuf> {
    let manifest = dir.join("codex-package.json");
    let exe = if cfg!(windows) && manifest.is_file() {
        let text = fs::read_to_string(manifest).ok()?;
        let package: Value = serde_json::from_str(text.trim_start_matches('\u{feff}')).ok()?;
        let name = package["entrypoint"].as_str()?;
        if !name.to_ascii_lowercase().ends_with(".exe") || name.contains(['/', '\\', ':']) {
            return None;
        }
        dir.join(name)
    } else {
        dir.join(if cfg!(windows) { "codex.exe" } else { "codex" })
    };
    exe.is_file().then_some(exe)
}

struct Sandbox {
    prefix: Vec<String>,
    bash: String,
    mode: &'static str,
    network: bool,
    windows_access: bool,
}

enum Access {
    FullHost,
    Sandboxed(Sandbox),
}

impl Access {
    fn policy(req: &Request, bash: &Path, path: &OsStr) -> Turn<Self> {
        if req.full_host {
            if !req.writable || !req.network || req.windows_access || req.sandbox.is_some() {
                return Err("sandbox");
            }
            return Ok(Self::FullHost);
        }
        let mut prefix = req.sandbox.clone().ok_or("sandbox")?;
        match prefix.as_slice() {
            [_, sub] if sub == "sandbox" => {}
            [_, sub, flag, backend]
                if sub == "sandbox"
                    && flag == "-c"
                    && matches!(
                        backend.as_str(),
                        "windows.sandbox=\"elevated\"" | "windows.sandbox=\"unelevated\""
                    ) => {}
            _ => return Err("sandbox"),
        }
        let exe = env::split_paths(path)
            .filter(|dir| dir.is_absolute())
            .find_map(codex)
            .ok_or("sandbox")?;
        if prefix[0] != "codex" && Path::new(&prefix[0]) != exe {
            return Err("sandbox");
        }
        prefix[0] = exe.to_str().ok_or("sandbox")?.to_owned();
        Ok(Self::Sandboxed(Sandbox {
            prefix,
            bash: bash.to_str().ok_or("bash")?.to_owned(),
            mode: if req.writable {
                "workspace-write"
            } else {
                "read-only"
            },
            network: req.network,
            windows_access: req.windows_access,
        }))
    }
}

#[cfg(windows)]
fn quote_windows(s: &str) -> String {
    let mut out = String::from("\"");
    let mut slashes = 0;
    for ch in s.chars() {
        if ch == '\\' {
            slashes += 1;
            continue;
        }
        out.push_str(&"\\".repeat(if ch == '"' { slashes * 2 + 1 } else { slashes }));
        slashes = 0;
        out.push(ch);
    }
    out.push_str(&"\\".repeat(slashes * 2));
    out.push('"');
    out
}

impl Sandbox {
    fn notice(&self) -> String {
        let mut text = format!(
            "\nBash runs in a {} sandbox. Network access is {}.",
            self.mode, self.network
        );
        if self.windows_access {
            text.push_str(" For Windows, start a Bash tool call with powershell.exe -Command followed by raw PowerShell script without outer quotes. It runs as the Windows user outside the sandbox.");
        }
        if cfg!(windows) {
            text = text.replace("Bash runs", "PowerShell runs");
        }
        text
    }

    fn command(&self, scratch: &Path, command: &str) -> Result<String> {
        let root = scratch
            .to_str()
            .ok_or_else(|| Error::Protocol("Invalid scratch path.".into()))?;
        let root = if cfg!(windows) {
            root.replace('\\', "/")
        } else {
            root.into()
        };
        let mode = format!("sandbox_mode=\"{}\"", self.mode);
        let policy = format!(
            "sandbox_workspace_write={{network_access={}, writable_roots=[{}], exclude_tmpdir_env_var=true, exclude_slash_tmp=true}}",
            self.network,
            json!(root)
        );
        #[cfg(windows)]
        {
            // Never interpolate model text, paths or policy into the outer shell.
            // Pass a single encoded inner script to the validated sandbox executable.
            let inner = format!(
                "$ErrorActionPreference='Stop'\n[Console]::OutputEncoding=$OutputEncoding=[Text.UTF8Encoding]::new($false)\n{command}\nif (!$?) {{ if ($LASTEXITCODE) {{ exit $LASTEXITCODE }}; exit 1 }}"
            );
            let encoded = STANDARD.encode(
                inner
                    .encode_utf16()
                    .flat_map(u16::to_le_bytes)
                    .collect::<Vec<_>>(),
            );
            let args = self
                .prefix
                .iter()
                .skip(1)
                .map(String::as_str)
                .chain([
                    "-c",
                    &mode,
                    "-c",
                    &policy,
                    "--",
                    &self.bash,
                    "-NoLogo",
                    "-NoProfile",
                    "-NonInteractive",
                    "-EncodedCommand",
                    &encoded,
                ])
                .map(quote_windows)
                .collect::<Vec<_>>()
                .join(" ");
            let exe = STANDARD.encode(&self.prefix[0]);
            let args = STANDARD.encode(args);
            Ok(format!(
                r#"$p=[Diagnostics.ProcessStartInfo]::new()
$p.UseShellExecute=$false
$p.FileName=[Text.Encoding]::UTF8.GetString([Convert]::FromBase64String('{exe}'))
$p.Arguments=[Text.Encoding]::UTF8.GetString([Convert]::FromBase64String('{args}'))
$child=[Diagnostics.Process]::Start($p)
$child.WaitForExit()
exit $child.ExitCode"#
            ))
        }
        #[cfg(unix)]
        {
            let mut script = String::from("exec");
            // Each word, including the entire model command, is a single literal
            // argument. Only Bash *inside* the sandbox may interpret that command.
            for word in self.prefix.iter().map(String::as_str).chain([
                "-c",
                &mode,
                "-c",
                &policy,
                "--",
                &self.bash,
                "--noprofile",
                "--norc",
                "-c",
                command,
            ]) {
                script.push_str(" '");
                script.push_str(&word.replace('\'', "'\\''"));
                script.push('\'');
            }
            Ok(script)
        }
    }
}

struct Restricted {
    shell: Shell,
    sandbox: Rc<Sandbox>,
    pipe: Rc<dyn Wire>,
}

impl Runner for Restricted {
    fn run(&self, command: &str) -> Result<ToolResult> {
        // Legacy bridge clients can explicitly broker a PowerShell result.
        // Never execute that script locally, even on a broken pipe or bad reply.
        if self.sandbox.windows_access
            && let Some(script) = command.strip_prefix("powershell.exe -Command ")
        {
            self.pipe
                .send(json!({"type":"powershell", "script":script}))?;
            let reply = self.pipe.line()?;
            let invalid = || Error::Protocol("Invalid tool result.".into());
            if !reply.trim_start().starts_with('{') {
                return Err(invalid());
            }
            return serde_json::from_str(&reply).map_err(|_| invalid());
        }
        self.shell
            .run(&self.sandbox.command(self.shell.scratch(), command)?)
    }

    fn child(&self) -> Result<Box<dyn Runner>> {
        Ok(Box::new(Self {
            shell: self.shell.isolated()?,
            sandbox: self.sandbox.clone(),
            pipe: self.pipe.clone(),
        }))
    }

    fn report(&self, text: &str) -> Result<Report> {
        self.shell.report(text)
    }
}

struct Client {
    api: Arc<dyn Transport>,
    notice: String,
    model: String,
}

impl Transport for Client {
    fn local(&self) -> bool {
        self.api.local()
    }
    fn local_window(&self) -> Option<usize> {
        self.api.local_window()
    }
    fn local_tokens(&self, req: &RequestSpec) -> Option<usize> {
        if self.notice.is_empty() {
            return self.api.local_tokens(req);
        }
        let mut spec = req.clone();
        spec.instructions.push_str(&self.notice);
        self.api.local_tokens(&spec)
    }
    fn create(
        &self,
        mut req: RequestSpec,
        cancel: Cancellation,
        preview: Preview,
    ) -> Result<Response> {
        req.instructions.push_str(&self.notice);
        req.model.get_or_insert_with(|| self.model.clone());
        self.api.create(req, cancel, preview)
    }
}

struct Conversation<'a> {
    pipe: &'a dyn Wire,
    session: &'a Session,
    key: Option<&'a Secret>,
    model: &'a str,
    pending: Option<String>,
    events: bool,
    // Only emit lifecycle records after their checkpoint is durable.
    activity: Option<Vec<Value>>,
    corrections: Option<Corrections>,
    draft: String,
    last: Option<Instant>,
}

impl Conversation<'_> {
    fn progress(&self, text: &'static str) {
        if self.activity.is_some() {
            let _ = self.pipe.send(json!({"type":"progress", "text":text}));
        }
    }
}

impl AgentIo for Conversation<'_> {
    fn context_compacted(&mut self) {
        self.progress("Context compacted");
    }
    fn record_tools(&self) -> bool {
        self.activity.is_some()
    }
    fn tool_record(&mut self, record: &ToolRecord) {
        if let Some(events) = &mut self.activity {
            let mut frame = json!(record);
            frame["type"] = if record.status == ToolStatus::Running {
                "tool_start"
            } else {
                "tool_end"
            }
            .into();
            events.push(frame);
        }
    }
    fn thinking(&mut self, _: usize, active: usize, _: Option<usize>) {
        self.progress(if active > 1 {
            "Waiting for parallel workers"
        } else {
            "Thinking"
        });
    }
    fn streaming(&self) -> bool {
        self.events
    }
    fn preview(&mut self, delta: &str) {
        self.draft.push_str(delta);
        if self.draft.len() > 800 {
            self.draft
                .drain(..self.draft.ceil_char_boundary(self.draft.len() - 800));
        }
        if self
            .last
            .is_none_or(|t| t.elapsed() >= Duration::from_millis(400))
        {
            let _ = self.pipe.send(json!({"type":"preview","text":self.draft}));
            self.last = Some(Instant::now());
        }
    }
    fn end_preview(&mut self) {
        self.draft.clear();
        self.last = None;
    }
    fn request_finished(&mut self, elapsed: Duration, input: u64, saved: usize) {
        if self.events {
            let _=self.pipe.send(json!({"type":"timing","kind":"api","ms":elapsed.as_millis(),"input_tokens":input,"saved_bytes":saved}));
        }
    }
    fn command_finished(&mut self, _: &str, _: &ToolResult, elapsed: Duration) {
        if self.events {
            let _ = self
                .pipe
                .send(json!({"type":"timing","kind":"shell","ms":elapsed.as_millis()}));
        }
    }
    fn checkpoint(&mut self, state: &Checkpoint) -> Result<()> {
        self.session.save_checked(state, self.key)?;
        if let Some(events) = &mut self.activity {
            for frame in events.drain(..) {
                self.pipe.send(frame)?;
            }
        }
        // Agent::steer saves the updated history before restarting. Never
        // acknowledge at receipt or on the pre-steering command checkpoint.
        if let Some(corrections) = &mut self.corrections {
            for id in corrections.awaiting_save.drain(..) {
                self.pipe.send(json!({"type":"steered", "id":id}))?;
            }
        }
        Ok(())
    }
    fn pending_steer_ids(&self) -> &[String] {
        self.corrections
            .as_ref()
            .map_or(&[], |c| c.awaiting_save.as_slice())
    }
    fn steer(&mut self) -> Steering {
        let Some(corrections) = &mut self.corrections else {
            return Steering::default();
        };
        let mut steering = Steering::default();
        // Bound each drain so a continuous input stream cannot starve a turn.
        for _ in 0..32 {
            match self.pipe.poll() {
                Ok(None) => break,
                Ok(Some(line)) if corrections.receive(&line).is_ok() => (),
                _ => {
                    // Unexpected control data must not let a proposal execute.
                    steering.pause = true;
                    return steering;
                }
            }
        }
        for (id, text) in corrections.queued.drain(..) {
            corrections.awaiting_save.push(id);
            steering.messages.push(Value::String(text));
        }
        if !steering.messages.is_empty() {
            self.pending = None;
        }
        steering
    }
    fn emit(&mut self, text: &str) {
        self.pending = Some(text.to_owned());
    }
    fn approve(&mut self, proposal: &Proposal, manual: bool) -> Result<bool> {
        if let Some(text) = self.pending.take() {
            self.pipe.send(json!({"type":"commentary", "text":text}))?;
        }
        let mode = match proposal {
            Proposal::Agent { tier, .. } => {
                let (model, effort) = tier.route();
                Some(format!("agent · {}/{effort}", model.unwrap_or(self.model)))
            }
            _ => proposal.mode().map(|m| m.to_string()),
        };
        if manual {
            self.progress("Waiting for approval");
        }
        self.pipe.send(
            json!({"type":"approval", "command":proposal.value(), "mode":mode, "strict":manual}),
        )?;
        loop {
            let line = self.pipe.line()?;
            let Some(corrections) = &mut self.corrections else {
                return Ok(line == "yes");
            };
            if matches!(line.as_str(), "yes" | "no") {
                // A correction crossed this approval. Consume its reply so
                // it cannot authorize a future command, but skip the stale one.
                let allowed = line == "yes" && corrections.queued.is_empty();
                if manual && allowed && mode.is_none() {
                    self.progress("Running shell command");
                }
                return Ok(allowed);
            }
            corrections.receive(&line)?;
        }
    }
}

fn serve(
    pipe: Rc<dyn Wire>,
    opts: Options,
    path: &OsStr,
    events: bool,
    activity: bool,
    setup: impl FnOnce(Selection) -> Turn<(Session, Option<Secret>, Arc<dyn Transport>)>,
) -> Turn<()> {
    let req = Request::parse(&pipe.line().map_err(|_| "request")?)?;
    if opts.basalt {
        if req.model.as_deref().is_some_and(|m| m != "qwen4") {
            return Err("request");
        }
        if !req.images.is_empty() {
            return Err("image");
        }
    } else if req
        .model
        .as_deref()
        .is_some_and(|m| m.eq_ignore_ascii_case("qwen4"))
    {
        return Err("request");
    }
    let effort = req
        .effort
        .as_deref()
        .map(str::parse)
        .transpose()
        .map_err(|_| "request")?;
    let bash = bash_path().ok_or("bash")?;
    let access = Access::policy(&req, &bash, path)?;
    let selection = req.session.clone().map_or(Selection::New, Selection::Id);
    let (session, key, api) = setup(selection)?;
    let mut state = if req.session.is_some() {
        session.restore().map_err(|_| "session")?
    } else {
        Checkpoint::default()
    };
    let pending = state.workflow.is_some();
    let resume = pending && req.images.is_empty() && req.prompt.trim() == "/continue";
    // Session::restore also sets ask on interrupted execution.
    state.ask |= opts.ask;
    let (mode, prompt) = req.content()?;
    let shell = Shell::temporary(session.cwd()).map_err(|_| "bash")?;
    let (runner, notice): (Box<dyn Runner>, String) = match access {
        Access::FullHost => (Box::new(shell), String::new()),
        Access::Sandboxed(sandbox) => {
            let notice = sandbox.notice();
            let runner = Restricted {
                shell,
                sandbox: Rc::new(sandbox),
                pipe: pipe.clone(),
            };
            (Box::new(runner), notice)
        }
    };
    let mut chat = settings::load(&session).unwrap_or_default();
    if opts.basalt {
        chat.model = "qwen4".into();
    } else if let Some(model) = req.model.filter(|m| !m.is_empty()) {
        chat.model = model;
    }
    if effort.is_some() {
        chat.effort = effort;
    }
    let client = Arc::new(Client {
        api,
        notice,
        model: chat.model.clone(),
    });
    let mut agent = Agent::new(client.clone(), runner, state);
    agent.config.auto = !opts.no_auto;
    agent.config.max_turns = opts.max_turns;
    let mut started = json!({"type":"started", "session":session.id()});
    // Legacy PowerShell brokers exchange untagged JSON tool replies.
    let activity = events && activity;
    if activity {
        started["activity"] = true.into();
    }
    let steering = events && !req.windows_access;
    if steering {
        started["steering"] = true.into();
    }
    if events {
        if let Some(window) = client.local_window() {
            started["context_window"] = window.into();
        } else if let Some(limits) = koji_code::api::context_limits(&chat.model) {
            started["context_window"] = limits.context_window.into();
            started["compact_at"] = limits.compact_at.into();
        }
        started["model"] = json!(chat.model);
        started["effort"] = json!(chat.effort.map(|e| e.as_str()));
    }
    agent.config.chat = Some(chat);
    let mut conversation = Conversation {
        pipe: pipe.as_ref(),
        session: &session,
        key: key.as_ref(),
        model: &client.model,
        pending: None,
        events,
        activity: activity.then(Vec::new),
        corrections: steering.then(Corrections::default),
        draft: String::new(),
        last: None,
    };
    pipe.send(started).map_err(|_| "io")?;
    if pending && !resume {
        agent.redirect_workflow(&mut conversation);
    }
    let answer = match mode {
        None if resume => agent.resume(&mut conversation),
        Some(mode) => agent.explicit(mode, prompt, None, &mut conversation),
        None => agent.ask(prompt, &mut conversation),
    }
    .inspect_err(|error| koji_code::diagnostics::turn(session.id(), &agent.state, error))
    .map_err(|error| match error {
        Error::Storage(_) => "session",
        Error::Io(_) => "io",
        Error::Rejected("context_length_exceeded", _) => "context_length_exceeded",
        Error::Paused(reason) if opts.basalt && reason.starts_with("Cannot reach Basalt on ") => {
            "basalt_offline"
        }
        Error::ConnectionLost(_) if opts.basalt => "basalt_offline",
        Error::Paused(_) | Error::Interrupted if opts.basalt => "basalt_error",
        Error::Api(_) | Error::Protocol(_) | Error::Rejected(..) if opts.basalt => "basalt_error",
        Error::Rejected(code, _) => code,
        Error::ConnectionLost(_) => "connection",
        Error::TurnLimit => "turn_limit",
        _ if opts.basalt => "basalt_error",
        _ => "api",
    })?;
    if answer.trim().is_empty() {
        return Err(if opts.basalt { "basalt_error" } else { "api" });
    }
    pipe.send(json!({"type":"result", "session":session.id(), "answer":answer}))
        .map_err(|_| "io")
}

pub(super) fn run(opts: Options) -> u8 {
    // The client waits for exit before closing stdin. A blocked reader must
    // not delay the final result, so its lifetime is the one-turn process.
    let (sender, input) = mpsc::sync_channel(32);
    if thread::Builder::new()
        .name("bridge-input".into())
        .spawn(move || read_lines(io::stdin().lock(), sender))
        .is_err()
    {
        return 1;
    }
    let pipe = Rc::new(Pipe {
        input,
        output: RefCell::new(io::stdout()),
    });
    let local = opts.basalt;
    let result = serve(
        pipe.clone(),
        opts,
        &env::var_os("PATH").unwrap_or_default(),
        env::var("KOJI_NIGHTWIRE_EVENTS").as_deref() == Ok("1"),
        env::var("KOJI_NIGHTWIRE_ACTIVITY").as_deref() == Ok("1"),
        |selection| {
            if local {
                let cwd = env::current_dir().map_err(|_| "session")?;
                let root = Session::basalt_root().map_err(|_| "session")?;
                let session = Session::open_in(&root, &cwd, selection).map_err(|_| "session")?;
                return Ok((session, None, Arc::new(Responses::basalt())));
            }
            let key = credentials::load_key().map_err(|_| "auth")?;
            let cwd = env::current_dir().map_err(|_| "session")?;
            let session = Session::open(&cwd, selection).map_err(|_| "session")?;
            let api = Arc::new(Responses::new(key.clone()));
            Ok((session, Some(key), api))
        },
    );
    if let Err(reason) = &result {
        koji_code::diagnostics::failure("bridge", reason);
    }
    finish(pipe.as_ref(), result)
}

fn finish(pipe: &dyn Wire, result: Turn<()>) -> u8 {
    if let Err(reason) = result {
        let _ = pipe.send(json!({"type":"error", "reason":reason}));
        return 1;
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;
    use koji_code::{Effort, session::Workflow};
    use std::{collections::VecDeque, io::Cursor, sync::Mutex};

    fn payload() -> Value {
        json!({"prompt":"question", "session":null, "model":null, "effort":null, "images":[],
            "writable":true, "network":true, "windows_access":false, "full_host":true, "sandbox":null})
    }

    #[test]
    fn negotiated_steering_supersedes_proposals_and_persists_in_order() {
        let root = tempfile::tempdir().unwrap();
        let api = Arc::new(Fake::default());
        api.reply(vec![bash("echo stale > marker")]);
        api.reply(vec![message("revised")]);
        let input = r#"{"type":"steer","id":"a","text":"focus on tests"}
{"type":"steer","id":"b","text":"yes"}
"#;
        let events = api.exchange_with(root.path(), &payload(), input, true);
        assert_eq!(events[0]["steering"], true);
        assert!(!events.iter().any(|e| e["type"] == "approval"));
        assert!(!root.path().join("marker").exists());
        let acks: Vec<_> = events.iter().filter(|e| e["type"] == "steered").collect();
        assert_eq!(
            acks,
            [
                &json!({"type":"steered","id":"a"}),
                &json!({"type":"steered","id":"b"})
            ]
        );
        assert_eq!(events.last().unwrap()["answer"], "revised");
        let calls = api.requests.lock().unwrap();
        assert_eq!(calls.len(), 2);
        let history = &calls[1].history;
        assert_eq!(history.len(), 3);
        assert_eq!(
            history[1],
            json!({"role":"user","content":"focus on tests"})
        );
        assert_eq!(history[2], json!({"role":"user","content":"yes"}));
        let session = Session::open_in(root.path(), root.path(), Selection::Latest).unwrap();
        let saved = session.restore().unwrap();
        assert!(saved.history.starts_with(history));
        let meta = &json!(saved)["history_meta"];
        assert_eq!(meta[1]["input_id"], "a");
        assert_eq!(meta[2]["input_id"], "b");
        assert_eq!(meta[3]["history_index"], 3);
        assert!(meta[3].get("input_id").is_none());
    }

    #[test]
    fn correction_crossing_approval_never_authorizes_and_ack_waits_for_save() {
        let root = tempfile::tempdir().unwrap();
        let session = Session::open_in(root.path(), root.path(), Selection::New).unwrap();
        let key = Some(key());
        let (sender, input) = mpsc::sync_channel(8);
        let pipe = Pipe {
            input,
            output: RefCell::new(Vec::new()),
        };
        let mut chat = Conversation {
            pipe: &pipe,
            session: &session,
            key: key.as_ref(),
            model: DEFAULT_MODEL,
            pending: None,
            events: true,
            activity: None,
            corrections: Some(Corrections::default()),
            draft: String::new(),
            last: None,
        };
        let correction = json!({"type":"steer","id":"one","text":"yes"}).to_string();
        sender.send(Ok(correction.clone())).unwrap();
        sender.send(Ok("yes".into())).unwrap();
        let proposal = Proposal::Bash {
            command: "echo stale".into(),
        };
        assert!(!chat.approve(&proposal, true).unwrap());
        let mut state = Checkpoint::default();
        chat.checkpoint(&state).unwrap();
        let sent = || String::from_utf8(pipe.output.borrow().clone()).unwrap();
        assert!(!sent().contains("steered"));
        sender.send(Ok(correction)).unwrap();
        let steering = chat.steer();
        assert!(!steering.pause);
        assert_eq!(steering.messages, ["yes"]);
        state
            .history
            .push(json!({"role":"user", "content":"synthetic-bridge-test-credential"}));
        assert!(chat.checkpoint(&state).is_err());
        assert!(!sent().contains("steered"));
        state.history[0]["content"] = steering.messages[0].clone();
        chat.checkpoint(&state).unwrap();
        assert_eq!(sent().matches("steered").count(), 1);
        sender.send(Ok("no".into())).unwrap();
        assert!(!chat.approve(&proposal, true).unwrap());
        sender.send(Ok("yes".into())).unwrap();
        assert!(
            chat.steer().pause,
            "stray approvals must not reach a later command"
        );
    }

    #[test]
    fn steer_interrupts_an_inflight_request_without_waiting_for_completion() {
        struct Gated(mpsc::SyncSender<io::Result<String>>, mpsc::Sender<bool>);
        impl Transport for Gated {
            fn create(
                &self,
                req: RequestSpec,
                cancel: Cancellation,
                _: Preview,
            ) -> Result<Response> {
                if req.history.len() == 1 {
                    self.0
                        .send(Ok(
                            json!({"type":"steer","id":"a","text":"redirect"}).to_string()
                        ))
                        .unwrap();
                    let start = Instant::now();
                    while !cancel.is_cancelled() && start.elapsed() < Duration::from_secs(3) {
                        thread::sleep(Duration::from_millis(5));
                    }
                    self.1.send(cancel.is_cancelled()).unwrap();
                    return Err(Error::Interrupted);
                }
                assert_eq!(req.history[1]["content"], "redirect");
                Ok(Response {
                    output: vec![message("revised")],
                    ..Default::default()
                })
            }
        }
        for explicit in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let (sender, input) = mpsc::sync_channel(2);
            let mut request = payload();
            if explicit {
                request["prompt"] = "!agent inspect".into();
            }
            sender.send(Ok(request.to_string())).unwrap();
            let pipe = Rc::new(Pipe {
                input,
                output: RefCell::new(Vec::new()),
            });
            let (tx, rx) = mpsc::channel();
            serve(
                pipe.clone(),
                Options::default(),
                dir.path().as_os_str(),
                true,
                explicit,
                |selection| {
                    let session = Session::open_in(dir.path(), dir.path(), selection).unwrap();
                    Ok((session, Some(key()), Arc::new(Gated(sender, tx))))
                },
            )
            .unwrap();
            assert!(rx.recv_timeout(Duration::from_secs(1)).unwrap());
            let events = String::from_utf8(pipe.output.take()).unwrap();
            assert!(events.find("steered").unwrap() < events.find("revised").unwrap());
            if explicit {
                let frames: Vec<Value> = events
                    .lines()
                    .map(|line| serde_json::from_str(line).unwrap())
                    .collect();
                let end = frames.iter().find(|v| v["type"] == "tool_end").unwrap();
                assert_eq!(end["name"], "agent");
                assert_eq!(end["status"], "interrupted");
                let session = Session::open_in(dir.path(), dir.path(), Selection::Latest).unwrap();
                assert_eq!(
                    session.restore().unwrap().tool_records[0].status,
                    ToolStatus::Interrupted
                );
            }
        }
    }

    #[test]
    fn activity_is_opt_in_and_does_not_echo_commands_or_output() {
        let root = tempfile::tempdir().unwrap();
        let api = Arc::new(Fake::default());
        for enabled in [false, true] {
            api.reply(vec![bash("echo private_marker; exit 3")]);
            api.reply(vec![message("done")]);
            let events = api.exchange_activity(root.path(), &payload(), enabled, true);
            assert_eq!(events[0].get("activity").is_some(), enabled);
            let activity: Vec<_> = events
                .iter()
                .filter(|e| {
                    matches!(
                        e["type"].as_str(),
                        Some("progress" | "tool_start" | "tool_end")
                    )
                })
                .collect();
            if !enabled {
                assert!(activity.is_empty());
                continue;
            }
            assert!(!json!(activity).to_string().contains("private_marker"));
            assert!(activity.iter().any(|e| e["type"] == "progress"));
            let tools: Vec<_> = activity
                .into_iter()
                .filter(|e| e["type"] != "progress")
                .collect();
            assert_eq!(tools.len(), 2);
            assert_eq!(tools[0]["type"], "tool_start");
            assert_eq!(tools[0]["status"], "running");
            assert_eq!(tools[1]["type"], "tool_end");
            assert_eq!(tools[1]["status"], "failed");
            assert_eq!(tools[0]["id"], tools[1]["id"]);
            assert_eq!(tools[0]["history_index"], 2);
            assert!(tools[0]["unix_ms"].as_u64().unwrap() > 0);
            assert_eq!(tools[0]["unix_ms"], tools[1]["unix_ms"]);
            let session = Session::open_in(
                root.path(),
                root.path(),
                Selection::Id(events[0]["session"].as_str().unwrap().to_owned()),
            )
            .unwrap();
            let mut expected = tools[1].clone();
            expected.as_object_mut().unwrap().remove("type");
            assert_eq!(
                json!(session.restore().unwrap())["tool_records"],
                json!([expected])
            );
        }
    }

    #[test]
    fn nested_activity_pairs_ids_and_retains_prior_turns_without_replaying_metadata() {
        let root = tempfile::tempdir().unwrap();
        let api = Arc::new(Fake::default());
        api.reply(vec![call(
            "agent",
            json!({"task":"private task", "tier":"tiny"}),
        )]);
        api.reply(vec![bash("pwd")]);
        api.reply(vec![message("worker report")]);
        api.reply(vec![message("done")]);
        let mut req = payload();
        let events = api.exchange_activity(root.path(), &req, true, true);
        let tools: Vec<_> = events
            .iter()
            .filter(|e| e["type"] == "tool_start" || e["type"] == "tool_end")
            .collect();
        assert_eq!(tools.len(), 4);
        assert_eq!(tools[0]["name"], "agent");
        assert_eq!(tools[1]["summary"], "Inspecting workspace");
        assert_ne!(tools[0]["id"], tools[1]["id"]);
        for (start, end) in [(0, 3), (1, 2)] {
            assert_eq!(tools[start]["id"], tools[end]["id"]);
            assert_eq!(tools[end]["status"], "completed");
            assert!(tools[end]["duration_ms"].is_u64());
        }
        req["session"] = events[0]["session"].clone();
        api.reply(vec![bash("cat private-path")]);
        api.reply(vec![message("denied")]);
        let second = api.exchange_activity(root.path(), &req, true, false);
        let end = second.iter().find(|e| e["type"] == "tool_end").unwrap();
        assert_eq!(end["status"], "denied");
        assert_eq!(end["summary"], "Reading files");
        let session = Session::open_in(root.path(), root.path(), Selection::Latest).unwrap();
        let records = session.restore().unwrap().tool_records;
        assert_eq!(records.len(), 3);
        assert_eq!(records[2].status, ToolStatus::Denied);
        assert!(!json!(records).to_string().contains("private"));
        assert!(
            !json!(api.requests.lock().unwrap().last().unwrap().history)
                .to_string()
                .contains(&records[0].id)
        );
    }

    #[test]
    fn explicit_mode_failure_closes_activity_without_revealing_model_errors() {
        let root = tempfile::tempdir().unwrap();
        let api = Arc::new(Fake::default());
        let mut req = payload();
        req["prompt"] = "!cook private task".into();
        let events = api.exchange_activity(root.path(), &req, true, true);
        let end = events.iter().find(|e| e["type"] == "tool_end").unwrap();
        assert_eq!(end["name"], "cook");
        assert_eq!(end["status"], "failed");
        assert_eq!(events.last().unwrap()["type"], "error");
        assert!(!json!(events).to_string().contains("private"));
    }

    #[test]
    fn compaction_replay_and_metadata_survive_bridge_resume() {
        let root = tempfile::tempdir().unwrap();
        let api = Arc::new(Fake::default());
        let marker = json!({"type":"compaction","encrypted_content":"opaque"});
        api.reply(vec![marker.clone(), message("answer")]);
        let mut req = payload();
        let events = api.exchange_activity(root.path(), &req, true, true);
        assert!(
            events
                .iter()
                .any(|e| e["type"] == "progress" && e["text"] == "Context compacted")
        );
        assert!(!json!(events).to_string().contains("opaque"));
        let session = Session::open_in(root.path(), root.path(), Selection::Latest).unwrap();
        let first = json!(session.restore().unwrap());
        let meta = first["history_meta"].as_array().unwrap();
        assert_eq!(meta.len(), 3);
        for (index, row) in meta.iter().enumerate() {
            assert_eq!(row["history_index"], index);
            assert!(valid_id(row["id"].as_str().unwrap()));
            assert!(row["unix_ms"].as_u64().unwrap() > 0);
        }
        assert_ne!(meta[0]["id"], meta[1]["id"]);
        req["session"] = session.id().into();
        req["prompt"] = "again".into();
        api.reply(vec![message("done")]);
        api.exchange_activity(root.path(), &req, true, true);
        let saved = json!(session.restore().unwrap());
        assert_eq!(saved["history_meta"].as_array().unwrap().len(), 5);
        assert!(saved["history_meta"].as_array().unwrap().starts_with(meta));
        let requests = api.requests.lock().unwrap();
        assert_eq!(
            requests[1].history,
            [
                marker,
                message("answer"),
                json!({"role":"user","content":"again"})
            ]
        );
    }

    #[test]
    fn negotiated_chat_defaults_streaming_and_timings() {
        let root = tempfile::tempdir().unwrap();
        let api = Arc::new(Fake::default());
        api.reply(vec![message("final")]);
        let events = api.exchange_with(root.path(), &payload(), "", true);
        assert_eq!(events[0]["effort"], "medium");
        assert_eq!(events[0]["context_window"], 1_050_000);
        assert_eq!(events[0]["compact_at"], 250_000);
        assert_eq!(events[1], json!({"type":"preview","text":"draft"}));
        assert_eq!(events[2]["kind"], "api");
        assert!(events[2]["ms"].is_u64());
        assert_eq!(events[3]["answer"], "final");
        let session = Session::open_in(root.path(), root.path(), Selection::New).unwrap();
        koji_code::storage::write_private(
            &session.path().with_file_name("chat-settings.json"),
            r#"{"model":"workspace-model","effort":"low","stream":false}"#,
        )
        .unwrap();
        api.reply(vec![message("done")]);
        let mut req = payload();
        req["effort"] = json!("high");
        let events = api.exchange_with(root.path(), &req, "", true);
        assert_eq!(events[0]["model"], "workspace-model");
        assert!(events[0].get("compact_at").is_none());
        assert!(events[0].get("context_window").is_none());
        assert_eq!(events[0]["effort"], "high");
        assert!(!api.requests.lock().unwrap()[1].stream);
        assert!(!events.iter().any(|e| e["type"] == "preview"));
    }

    #[test]
    fn forwards_nightwire_effort_overrides() {
        let root = tempfile::tempdir().unwrap();
        for effort in ["none", "minimal", "low", "medium", "high", "xhigh"] {
            let api = Arc::new(Fake::default());
            let mut req = payload();
            req["effort"] = effort.into();
            api.reply(vec![message("ok")]);
            let events = api.exchange(root.path(), &req, "");
            assert_eq!(events.last().unwrap()["answer"], "ok");
            assert_eq!(
                api.requests.lock().unwrap()[0].effort.unwrap().as_str(),
                effort
            );
        }
    }

    #[test]
    fn requires_every_field_even_nullable_ones() {
        assert_eq!(parse(["bridge".into()]).unwrap().action, Action::Bridge);
        assert!(parse(["bridge".into(), "extra".into()]).is_err());
        for field in payload().as_object().unwrap().keys() {
            let mut req = payload();
            req.as_object_mut().unwrap().remove(field);
            assert!(Request::parse(&req.to_string()).is_err(), "{field}");
        }
        let duplicate = format!("{{\"network\":false,{}", &payload().to_string()[1..]);
        assert!(Request::parse(&duplicate).is_err());
        let mut req = payload();
        for field in ["network", "windows_access", "full_host", "writable"] {
            req[field] = json!(1);
            assert!(Request::parse(&req.to_string()).is_err());
            req = payload();
        }
        for (name, expected) in [
            ("!agent", Mode::Agent),
            ("!swarm", Mode::Zerg),
            ("!zerg", Mode::Zerg),
            ("!cook", Mode::Cook),
        ] {
            req["prompt"] = format!("{name}    task ").into();
            assert_eq!(
                Request::parse(&req.to_string()).unwrap().content().unwrap(),
                (Some(expected), json!("task"))
            );
        }
    }

    #[derive(Default)]
    struct Fake {
        replies: Mutex<VecDeque<Vec<Value>>>,
        requests: Mutex<Vec<RequestSpec>>,
    }
    impl Transport for Fake {
        fn create(&self, req: RequestSpec, _: Cancellation, preview: Preview) -> Result<Response> {
            assert_eq!(req.stream, preview.is_some());
            if let Some(send) = preview {
                send("draft");
            }
            self.requests.lock().unwrap().push(req);
            let output = self
                .replies
                .lock()
                .unwrap()
                .pop_front()
                .ok_or_else(|| Error::Api("private diagnostic".into()))?;
            Ok(Response {
                output,
                ..Default::default()
            })
        }
    }
    impl Fake {
        fn reply(&self, output: Vec<Value>) {
            self.replies.lock().unwrap().push_back(output);
        }
        // Supply a reply only when the bridge actually asks for approval.
        fn exchange_activity(
            self: &Arc<Self>,
            dir: &Path,
            req: &Value,
            activity: bool,
            allow: bool,
        ) -> Vec<Value> {
            struct Host {
                allow: bool,
                replies: RefCell<VecDeque<String>>,
                events: RefCell<Vec<Value>>,
            }
            impl Wire for Host {
                fn send(&self, event: Value) -> io::Result<()> {
                    if event["type"] == "approval" {
                        self.replies
                            .borrow_mut()
                            .push_back(if self.allow { "yes" } else { "no" }.to_owned());
                    }
                    self.events.borrow_mut().push(event);
                    Ok(())
                }
                fn line(&self) -> io::Result<String> {
                    Ok(self.replies.borrow_mut().pop_front().unwrap())
                }
                fn poll(&self) -> io::Result<Option<String>> {
                    Ok(None)
                }
            }
            let host = Rc::new(Host {
                allow,
                replies: RefCell::new(VecDeque::from([req.to_string()])),
                events: RefCell::default(),
            });
            let result = serve(
                host.clone(),
                Options::default(),
                dir.as_os_str(),
                true,
                activity,
                |selection| {
                    let session = Session::open_in(dir, dir, selection).map_err(|_| "session")?;
                    Ok((session, Some(key()), self.clone()))
                },
            );
            finish(host.as_ref(), result);
            host.events.take()
        }
        fn exchange(self: &Arc<Self>, dir: &Path, req: &Value, replies: &str) -> Vec<Value> {
            self.exchange_with(dir, req, replies, false)
        }
        fn exchange_with(
            self: &Arc<Self>,
            dir: &Path,
            req: &Value,
            replies: &str,
            enhanced: bool,
        ) -> Vec<Value> {
            let (sender, input) = mpsc::sync_channel(replies.lines().count() + 1);
            read_lines(Cursor::new(format!("{req}\r\n{replies}")), sender);
            let pipe = Rc::new(Pipe {
                input,
                output: RefCell::new(Vec::new()),
            });
            let result = serve(
                pipe.clone(),
                Options::default(),
                dir.as_os_str(),
                enhanced,
                false,
                |selection| {
                    let session = Session::open_in(dir, dir, selection).map_err(|_| "session")?;
                    Ok((session, Some(key()), self.clone()))
                },
            );
            let code = finish(pipe.as_ref(), result);
            let output = String::from_utf8(pipe.output.take()).unwrap();
            assert!(output.ends_with('\n'));
            let events: Vec<Value> = output
                .lines()
                .map(|s| serde_json::from_str(s).unwrap())
                .collect();
            assert_eq!(
                events.last().unwrap()["type"],
                if code == 0 { "result" } else { "error" }
            );
            events
        }
    }

    #[test]
    fn local_mode_is_explicit_and_never_loads_cloud_for_qwen() {
        let opts = parse(["--basalt".into(), "bridge".into()]).unwrap();
        assert!(opts.basalt);
        let mut req = payload();
        req["model"] = json!("qwen4");
        let dir = tempfile::tempdir().unwrap();
        let events = Arc::new(Fake::default()).exchange(dir.path(), &req, "");
        assert_eq!(events[0]["reason"], "request");
        let api = Responses::basalt();
        assert!(api.local());
    }
    fn key() -> Secret {
        Secret::new("synthetic-bridge-test-credential").unwrap()
    }
    fn message(text: &str) -> Value {
        json!({"type":"message", "content":[{"type":"output_text", "text":text}]})
    }
    fn call(name: &str, args: Value) -> Value {
        json!({"type":"function_call", "name":name, "arguments":args.to_string(), "call_id":name})
    }
    fn bash(command: &str) -> Value {
        call("bash", json!({"command":command}))
    }
    fn tool_output(spec: &RequestSpec) -> Value {
        serde_json::from_str(spec.history.last().unwrap()["output"].as_str().unwrap()).unwrap()
    }

    fn decode_script(s: &str) -> String {
        let bytes = STANDARD.decode(s).unwrap();
        String::from_utf16(
            &bytes
                .as_chunks::<2>()
                .0
                .iter()
                .map(|b| u16::from_le_bytes([b[0], b[1]]))
                .collect::<Vec<_>>(),
        )
        .unwrap()
    }
    fn sandboxed(dir: &Path) -> Value {
        let bin = dir.join(if cfg!(windows) { "codex.exe" } else { "codex" });
        // A literal argv recorder, never a real sandbox or inner command.
        #[cfg(windows)]
        {
            let source = dir.join("spy.rs");
            fs::write(&source,r#"fn main(){print!("{}\0_\0",std::env::var("KOJI_TMP").unwrap());for arg in std::env::args().skip(1){print!("{arg}\0");}}"#).unwrap();
            assert!(
                std::process::Command::new("rustc")
                    .arg(&source)
                    .arg("-o")
                    .arg(&bin)
                    .status()
                    .unwrap()
                    .success()
            );
        }
        #[cfg(unix)]
        fs::write(
            &bin,
            r#"#!/bin/bash
printf '%s\0' "$KOJI_TMP" "$MSYS2_ARG_CONV_EXCL" "$@"
"#,
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&bin, fs::Permissions::from_mode(0o700)).unwrap();
        }
        let mut req = payload();
        req["full_host"] = false.into();
        req["sandbox"] = json!([bin, "sandbox", "-c", "windows.sandbox=\"unelevated\""]);
        req
    }

    #[test]
    fn main_and_delegated_commands_are_literal_and_use_their_own_scratch() {
        let temp = tempfile::Builder::new()
            .prefix("bridge ' spy ")
            .tempdir()
            .unwrap();
        let dir = temp.path();
        let mut req = sandboxed(dir);
        req["model"] = "override".into();
        req["effort"] = "high".into();
        let command = "echo 'quote'; echo $(touch escaped) `touch escaped` /tmp/thing\n> escaped";
        let api = Arc::new(Fake::default());
        api.reply(vec![message("checking\nnow"), bash(command)]);
        api.reply(vec![call(
            "agent",
            json!({"task":"inspect", "tier":"tiny"}),
        )]);
        api.reply(vec![bash(command)]);
        api.reply(vec![message("child report")]);
        api.reply(vec![message("done\n✓")]);
        let events = api.exchange(dir, &req, "yes\nyes\r\nyes\n");
        let id = &events[0]["session"];
        assert!(valid_id(id.as_str().unwrap()));
        assert_eq!(
            events,
            vec![
                json!({"type":"started","session":id}),
                json!({"type":"commentary","text":"checking\nnow"}),
                json!({"type":"approval","command":command,"mode":null,"strict":false}),
                json!({"type":"approval","command":"inspect","mode":"agent · gpt-5-nano/low","strict":false}),
                json!({"type":"approval","command":command,"mode":null,"strict":false}),
                json!({"type":"result","answer":"done\n✓","session":id}),
            ]
        );
        assert!(!dir.join("escaped").exists());
        let specs = api.requests.lock().unwrap();
        assert_eq!(specs.len(), 5);
        assert!(specs.iter().all(|s| {
            s.instructions
                .ends_with(" runs in a workspace-write sandbox. Network access is true.")
        }));
        assert_eq!(specs[0].model.as_deref(), Some("override"));
        assert_eq!(specs[0].effort, Some(Effort::High));
        assert_eq!(specs[2].model.as_deref(), Some("gpt-5-nano"));
        assert_eq!(specs[2].effort, Some(Effort::Low));
        let mut roots = vec![];
        for spec in [&specs[1], &specs[3]] {
            let result = tool_output(spec);
            assert_eq!(result["exit_code"], 0, "{result}");
            let args: Vec<_> = result["output"]
                .as_str()
                .unwrap()
                .split_terminator('\0')
                .collect();
            assert_eq!(args.len(), if cfg!(windows) { 16 } else { 15 }, "{result}");
            roots.push(args[0].to_owned());

            assert_eq!(
                &args[2..8],
                &[
                    "sandbox",
                    "-c",
                    "windows.sandbox=\"unelevated\"",
                    "-c",
                    "sandbox_mode=\"workspace-write\"",
                    "-c"
                ]
            );
            assert_eq!(
                args[8],
                format!(
                    "sandbox_workspace_write={{network_access=true, writable_roots=[{}], exclude_tmpdir_env_var=true, exclude_slash_tmp=true}}",
                    json!(args[0])
                )
            );
            assert_eq!(args[9], "--");
            assert_eq!(Path::new(args[10]), bash_path().unwrap());
            if cfg!(windows) {
                assert_eq!(
                    &args[11..15],
                    &[
                        "-NoLogo",
                        "-NoProfile",
                        "-NonInteractive",
                        "-EncodedCommand"
                    ]
                );
                assert!(decode_script(args[15]).contains(command));
            } else {
                assert_eq!(&args[11..], &["--noprofile", "--norc", "-c", command]);
            }
        }
        assert_ne!(roots[0], roots[1]);
    }

    #[test]
    fn read_only_covers_zerg_planner_node_integration_and_cook() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        let mut req = sandboxed(dir);
        req["writable"] = false.into();
        req["network"] = false.into();
        let plan = r#"[{"kind":"read","task":"inspect","tier":"small","needs":[]}]"#;
        for (prompt, first) in [("!swarm inspect", plan), ("!cook inspect", "baseline")] {
            let api = Arc::new(Fake::default());
            req["prompt"] = prompt.into();
            for answer in [first, "PASS\nchecked", "done"] {
                api.reply(vec![bash("powershell.exe -Command Write-Output test")]);
                api.reply(vec![message(answer)]);
            }
            let events = api.exchange(dir, &req, "yes\nyes\nyes\n");
            assert_eq!(events.last().unwrap()["answer"], "done");
            assert_eq!(events.iter().filter(|v| v["type"] == "approval").count(), 3);
            let specs = api.requests.lock().unwrap();
            assert_eq!(specs.len(), 6);
            for spec in specs.iter().skip(1).step_by(2) {
                assert!(
                    spec.instructions
                        .ends_with(" runs in a read-only sandbox. Network access is false.")
                );
                let result = tool_output(spec);
                let output = result["output"].as_str().unwrap();
                assert!(output.contains("sandbox_mode=\"read-only\""));
                assert!(output.contains("network_access=false"));
                let inner = if cfg!(windows) {
                    decode_script(output.split_terminator('\0').next_back().unwrap())
                } else {
                    output.to_owned()
                };
                assert!(inner.contains("powershell.exe -Command Write-Output test"));
            }
        }
    }

    #[test]
    fn strict_resume_denies_without_exact_yes_and_redirects_workflows() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        let session = Session::open_in(dir, dir, Selection::New).unwrap();
        let mut req = payload();
        req["session"] = session.id().into();
        let api = Arc::new(Fake::default());
        assert_eq!(api.exchange(dir, &req, "")[0]["reason"], "session");
        session
            .save(
                &Checkpoint {
                    status: Status::Executing,
                    history: vec![bash("touch interrupted")],
                    ..Default::default()
                },
                &key(),
            )
            .unwrap();
        for denial in ["no\n", "YES\n", "yes \n"] {
            api.reply(vec![bash("touch denied")]);
            api.reply(vec![message("stopped")]);
            let events = api.exchange(dir, &req, denial);
            assert_eq!(events[0]["session"], session.id());
            assert_eq!(events[1]["strict"], true);
            assert_eq!(events[2]["answer"], "stopped");
            assert!(session.restore().unwrap().ask);
            assert!(!dir.join("denied").exists());
        }
        assert!(!dir.join("interrupted").exists());
        assert!(
            api.requests.lock().unwrap()[0].history[1]["output"]
                .as_str()
                .unwrap()
                .contains("unknown")
        );
        api.reply(vec![bash("touch denied")]);
        let events = api.exchange(dir, &req, "yes"); // incomplete frame at EOF
        assert_eq!(events[2]["type"], "error");
        assert!(!dir.join("denied").exists());
        session
            .save(
                &Checkpoint {
                    ask: true,
                    workflow: Some(Workflow::new(Mode::Agent, "task".into())),
                    ..Default::default()
                },
                &key(),
            )
            .unwrap();
        api.reply(vec![message("redirected")]);
        let events = api.exchange(dir, &req, "");
        assert_eq!(events.last().unwrap()["answer"], "redirected");
        let restored = session.restore().unwrap();
        assert!(restored.ask && restored.workflow.is_none());
        assert!(
            restored.history[0]["content"]
                .as_str()
                .unwrap()
                .contains("Original task")
        );
        assert_eq!(restored.history[1]["content"], "question");
    }
    #[test]
    fn bridge_continues_saved_workflow_on_explicit_request() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let session = Session::open_in(dir, dir, Selection::New).unwrap();
        session
            .save(
                &Checkpoint {
                    workflow: Some(Workflow::new(Mode::Agent, "task".into())),
                    ..Default::default()
                },
                &key(),
            )
            .unwrap();
        let mut req = payload();
        req["session"] = session.id().into();
        req["prompt"] = "/continue".into();
        let api = Arc::new(Fake::default());
        api.reply(vec![message("resumed")]);
        let events = api.exchange(dir, &req, "");
        assert_eq!(events.last().unwrap()["answer"], "resumed");
        let checkpoint = session.restore().unwrap();
        assert!(checkpoint.workflow.is_none());
        assert_eq!(checkpoint.history[0]["content"], "task");
    }

    #[test]
    fn images_disable_explicit_mode_and_survive_checkpoint() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        let path = dir.join("sample.png");
        fs::write(&path, [0, 1, 2]).unwrap();
        let mut req = payload();
        req["prompt"] = "!agent inspect".into();
        req["images"] = json!([path]);
        let api = Arc::new(Fake::default());
        api.reply(vec![message("ok")]);
        let events = api.exchange(dir, &req, "");
        assert_eq!(events.len(), 2);
        let session = Session::open_in(dir, dir, Selection::Latest).unwrap();
        let parts = json!([{"type":"input_text","text":"!agent inspect"},{"type":"input_image","image_url":"data:image/png;base64,AAEC"}]);
        assert_eq!(session.restore().unwrap().history[0]["content"], parts);
        let specs = api.requests.lock().unwrap();
        assert_eq!(specs[0].tools.len(), 4);
        assert_eq!(specs[0].history[0]["content"], parts);
        assert!(!specs[0].instructions.contains("Bash runs in a "));
        drop(specs);
        fs::remove_file(path).unwrap();
        assert_eq!(
            api.exchange(dir, &req, ""),
            vec![json!({"type":"error","reason":"image"})]
        );
    }

    #[test]
    fn legacy_powershell_only_proxies_after_approval() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        let mut req = sandboxed(dir);
        req["windows_access"] = true.into();
        req["prompt"] = "!agent check".into();
        let api = Arc::new(Fake::default());
        let command = "powershell.exe -Command Write-Output test";
        api.reply(vec![bash(command)]);
        api.reply(vec![bash(command)]);
        api.reply(vec![message("ok")]);
        let events = api.exchange(
            dir,
            &req,
            "no\nyes\n{\"output\":\"broker\",\"exit_code\":0,\"timed_out\":false}\n",
        );
        assert_eq!(events[1]["type"], "approval");
        assert_eq!(events[2]["type"], "approval");
        assert_eq!(
            events[3],
            json!({"type":"powershell","script":"Write-Output test"})
        );
        assert_eq!(events[4]["answer"], "ok");
        assert_eq!(
            tool_output(&api.requests.lock().unwrap()[2])["output"],
            "broker"
        );
    }

    #[test]
    fn full_host_still_requires_the_pipe_to_allow_each_command() {
        let temp = tempfile::tempdir().unwrap();
        let api = Arc::new(Fake::default());
        api.reply(vec![bash("printf first")]);
        api.reply(vec![bash(if cfg!(windows) {
            "[Console]::Write('second')"
        } else {
            "printf second"
        })]);
        api.reply(vec![message("done")]);
        let events = api.exchange(temp.path(), &payload(), "no\nyes\n");
        assert_eq!(events[1]["strict"], false);
        assert_eq!(events[2]["strict"], false);
        assert_eq!(events[3]["answer"], "done");
        let specs = api.requests.lock().unwrap();
        assert!(
            tool_output(&specs[1])["error"]
                .as_str()
                .unwrap()
                .contains("denied")
        );
        assert_eq!(tool_output(&specs[2])["output"], "second");
    }

    #[test]
    fn malformed_access_and_api_errors_are_redacted() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        let api = Arc::new(Fake::default());
        let mut req = sandboxed(dir);
        req["full_host"] = true.into();
        assert_eq!(api.exchange(dir, &req, "")[0]["reason"], "sandbox");
        req["full_host"] = false.into();
        for prefix in [
            Value::Null,
            json!([]),
            json!(["bash", "-c"]),
            json!(["other.exe", "sandbox"]),
            json!(["codex", "sandbox", "--"]),
        ] {
            req["sandbox"] = prefix;
            assert_eq!(
                api.exchange(dir, &req, ""),
                vec![json!({"type":"error","reason":"sandbox"})]
            );
        }
        let mut req = payload();
        req["effort"] = "invalid".into();
        assert_eq!(api.exchange(dir, &req, "")[0]["reason"], "request");
        req["session"] = "../invalid".into();
        assert_eq!(api.exchange(dir, &req, "")[0]["reason"], "session");
        assert!(api.requests.lock().unwrap().is_empty());
        let events = api.exchange(dir, &payload(), "");
        assert_eq!(events.len(), 2);
        assert_eq!(events[0]["type"], "started");
        assert_eq!(events[1], json!({"type":"error","reason":"api"}));
    }
}
