//! Native command-line front end. Only the conversation thread handles model
//! output, decisions, and persistent state. Prompts never go to stdout.
mod bridge;
mod composer;
mod demo;
mod editor;
mod images;
mod markdown;
mod memory;
mod settings;
mod terminal;

use koji_code::{
    Cancellation, Error, Mode, Result, Secret, Status, Tier, ToolResult,
    agent::{Agent, AgentIo, Proposal, Steering},
    api::{DEFAULT_MODEL, Responses},
    credentials, prompts,
    session::{Checkpoint, Selection, Session},
    shell::{Shell, bash_path},
};
use std::{
    env, fs,
    io::{self, IsTerminal, Write},
    path::PathBuf,
    sync::Arc,
    time::{Duration, Instant},
};
use terminal::display;

const HELP: &str = "koji-code — Coding agent with a native shell, Agent, Zerg and Cook
Usage: koji-code [OPTIONS] [COMMAND]
  (no command)            Interactive chat; type /help for commands
  run TASK                Work on a single task
  agent [--tier TIER] TASK  Fresh worker (tiny, small, medium [default], large)
  zerg TASK               Plan, delegate and verify a project task
  cook TASK               Three high-effort passes
  auth                    Save an API key using a hidden prompt
  bridge                  Serve one Nightwire turn over JSON lines
  doctor                  Check local settings without an API request
  sessions                List saved session IDs here, newest first
  --basalt history QUERY  Search saved local text in this workspace
  --basalt task [ID]      Inspect local task progress (latest by default)
  --basalt evidence ID@N  Read saved text at item N (or ID@STEP@N for workers)
  resume [ID]             Restore by ID or use the latest session
  resume --from-file PATH Start a new chat with trusted handoff notes
  demo [--minerals N]     Second Hatchery: offline Zerg simulation (default 350)
Options:
  --basalt                Use local Qwen4 at 127.0.0.1:18212 with separate sessions
  --ask                   Confirm model delegations and shell commands (default automatic)
  --no-auto               Disable model delegation; explicit modes still work
  --verbose               Show individual commands and exit statuses
  --max-turns 1-1000      Requests per task or continuation (default unlimited)
  -h, --help              Show help";

const COMMANDS: &str = "/agent [--tier tiny|small|medium|large] TASK   Run a fresh worker
/cook TASK    Measure, refine and verify
/zerg TASK    Plan, delegate and integrate
/continue     Resume with a fresh request budget
/tools        Show full commands and exit statuses from the last task
/image        Add a clipboard PNG to an editable draft (Ctrl-V or Alt-V)
/paste        Multiline input; finish with /end on its own line
/session      Show current session ID
/usage        Show token totals
/settings [save|reset]   Inspect, save for this workspace, or reset current chat
/model ID                Set main chat model
/effort default|none|minimal|low|medium|high|xhigh
/verbosity low|medium|high
/stream on|off
/max-tokens N|default    Output token cap (minimum 16)
/service-tier auto|default|flex|priority|unset
/timeout SECONDS         Request deadline (1–86400)
/clear        Remove conversation and checkpoint
/help         Show this list
/exit         Leave the session";

#[derive(Debug, PartialEq)]
enum Task {
    Chat(String),
    Explicit(Mode, String, Option<Tier>),
    Continue,
}

#[derive(Debug, Default, PartialEq)]
enum Action {
    #[default]
    Interactive,
    Once(Task),
    Resume(Option<String>),
    Handoff(PathBuf),
    Bridge,
    Doctor,
    Auth,
    Sessions,
    Memory(memory::Command),
    Demo(u64),
    Help,
}

#[derive(Debug, Default)]
struct Options {
    action: Action,
    basalt: bool,
    ask: bool,
    no_auto: bool,
    verbose: bool,
    max_turns: Option<usize>,
}

fn parse(args: impl IntoIterator<Item = String>) -> std::result::Result<Options, &'static str> {
    let mut opts = Options::default();
    let mut args = args.into_iter();
    let (mut command, mut operand, mut tier, mut file) = (None, None, None, None);
    let mut minerals = 350;
    let mut literal = false;
    while let Some(arg) = args.next() {
        if !literal && arg.starts_with('-') && arg != "-" {
            let (name, inline) = arg
                .split_once('=')
                .map_or((arg.as_str(), None), |(k, v)| (k, Some(v)));
            let mut value = || {
                inline
                    .map(str::to_owned)
                    .or_else(|| args.next().filter(|v| !v.starts_with('-')))
                    .ok_or("Expected an option value.")
            };
            match name {
                "--" if inline.is_none() => literal = true,
                "--help" | "-h" if inline.is_none() => {
                    return Ok(Options {
                        action: Action::Help,
                        ..opts
                    });
                }
                "--basalt" if inline.is_none() => opts.basalt = true,
                "--ask" if inline.is_none() => opts.ask = true,
                "--no-auto" if inline.is_none() => opts.no_auto = true,
                "--verbose" if inline.is_none() => opts.verbose = true,
                "--max-turns"
                    if !matches!(
                        command.as_deref(),
                        Some("auth" | "sessions" | "doctor" | "demo")
                    ) =>
                {
                    opts.max_turns = Some(
                        value()?
                            .parse()
                            .ok()
                            .filter(|n| (1..=1000).contains(n))
                            .ok_or("--max-turns must be 1-1000.")?,
                    );
                }
                "--tier" if command.as_deref() == Some("agent") => {
                    tier = Some(
                        value()?
                            .parse()
                            .map_err(|_| "--tier must be tiny, small, medium or large.")?,
                    )
                }
                "--from-file" if command.as_deref() == Some("resume") && file.is_none() => {
                    file = Some(PathBuf::from(value()?))
                }
                "--minerals" if command.as_deref() == Some("demo") => {
                    minerals = value()?
                        .parse()
                        .map_err(|_| "Expected a nonnegative mineral count.")?
                }
                _ => return Err("Unknown or misplaced option."),
            }
        } else if command.is_none() {
            command = Some(arg);
        } else if operand.replace(arg).is_some() {
            return Err("Too many arguments. Quote a multi-word task.");
        }
    }
    opts.action = match command.as_deref() {
        None => Action::Interactive,
        Some("bridge") if operand.is_none() => Action::Bridge,
        Some("doctor") if operand.is_none() => Action::Doctor,
        Some("auth") if operand.is_none() => Action::Auth,
        Some(cmd @ ("history" | "task" | "evidence"))
            if opts.basalt && opts.max_turns.is_none() =>
        {
            Action::Memory(memory::parse(cmd, operand)?)
        }
        Some("sessions") if operand.is_none() => Action::Sessions,
        Some("demo") if operand.is_none() && opts.max_turns.is_none() => Action::Demo(minerals),
        Some("resume") => match (file, operand) {
            (Some(_), Some(_)) => return Err("Choose a session ID or --from-file, not both."),
            (Some(file), None) => Action::Handoff(file),
            (None, id) => Action::Resume(id),
        },
        Some(cmd @ ("run" | "agent" | "cook" | "zerg")) => {
            let text = operand.ok_or("Provide a task.")?.trim().to_owned();
            Action::Once(if cmd == "run" {
                Task::Chat(text)
            } else {
                Task::Explicit(cmd.parse().unwrap(), text, tier)
            })
        }
        _ => return Err("Invalid command or arguments."),
    };
    if opts.basalt && matches!(opts.action, Action::Auth) {
        return Err("--basalt is unavailable for auth.");
    }
    Ok(opts)
}

pub fn main() -> u8 {
    let Ok(args) = env::args_os()
        .skip(1)
        .map(|s| s.into_string())
        .collect::<std::result::Result<Vec<_>, _>>()
    else {
        eprintln!("koji-code · Arguments must be valid Unicode.");
        return 2;
    };
    let opts = match parse(args) {
        Ok(opts) => opts,
        Err(msg) => {
            eprintln!("koji-code · {msg} See koji-code --help.");
            return 2;
        }
    };
    match execute(opts) {
        Ok(code) => code,
        Err(Error::Interrupted) => {
            eprintln!("Stopped.");
            130
        }
        Err(err) => {
            koji_code::diagnostics::failure("cli", "failed");
            eprintln!("koji-code · {}", display(&err.to_string()));
            1
        }
    }
}

fn doctor(auto: bool, basalt: bool) -> Result<()> {
    println!(
        "Model      {}",
        if basalt {
            "qwen4 (local Basalt)"
        } else {
            DEFAULT_MODEL
        }
    );
    let path = bash_path()
        .map(|p| display(&p.to_string_lossy()))
        .unwrap_or_else(|| "missing".into());
    println!(
        "{}  {path}",
        if cfg!(windows) { "PowerShell" } else { "Bash" }
    );
    for (label, enabled) in [("Tools", auto), ("Workers", false)] {
        let (policy, tools) = prompts::request_config(enabled);
        let bytes = policy.len() + serde_json::to_vec(&tools).unwrap().len();
        let names = tools
            .iter()
            .filter_map(|t| t["name"].as_str())
            .collect::<Vec<_>>()
            .join(", ");
        println!(
            "{label:<11}{} ({names}) · instructions and schemas {bytes} bytes",
            tools.len()
        );
    }
    if basalt {
        println!("Local      {} (offline check)", koji_code::api::BASALT);
        return Ok(());
    }
    credentials::load_key()?;
    println!("API key    configured locally, access untested");
    Ok(())
}

fn execute(opts: Options) -> Result<u8> {
    match opts.action {
        Action::Help => println!("{HELP}"),
        Action::Bridge => return Ok(bridge::run(opts)),
        Action::Doctor => doctor(!opts.no_auto, opts.basalt)?,
        Action::Auth => {
            credentials::save_key()?;
            eprintln!("API key saved.");
        }
        Action::Memory(cmd) => memory::run(cmd)?,
        Action::Sessions => {
            let saved = if opts.basalt {
                Session::saved_in(&Session::basalt_root()?, &env::current_dir()?)?
            } else {
                Session::saved(&env::current_dir()?)?
            };
            if saved.is_empty() {
                eprintln!("No saved sessions in this working directory.");
            }
            for entry in saved {
                println!("{}  {}", entry.id, terminal::timestamp(entry.modified));
            }
        }
        Action::Demo(minerals) => demo::run(minerals)?,
        _ => return start(opts),
    }
    Ok(0)
}

// Windows PowerShell can prefix piped text and handoff files with a UTF-8
// signature. Strip it before classifying local commands, never after dispatch.
fn input_text(text: &str) -> &str {
    text.trim_start_matches('\u{feff}').trim()
}

fn start(opts: Options) -> Result<u8> {
    let cwd = env::current_dir()?;
    let once = matches!(opts.action, Action::Once(_));
    let restoring = matches!(opts.action, Action::Resume(_));
    let mut selection = Selection::New;
    let mut initial = match opts.action {
        Action::Once(task) => {
            if matches!(&task, Task::Chat(s) | Task::Explicit(_,s,_) if s.is_empty()) {
                return Err(Error::Protocol("Provide a non-empty task.".into()));
            }
            Some(task)
        }
        Action::Handoff(path) => {
            let notes = input_text(&fs::read_to_string(path)?).to_owned();
            if notes.is_empty() {
                return Err(Error::Protocol("Empty handoff file.".into()));
            }
            eprintln!("Starting from handoff notes. The original transcript is unavailable.");
            Some(Task::Chat(notes))
        }
        Action::Resume(id) => {
            selection = id.map_or(Selection::Latest, Selection::Id);
            None
        }
        _ => None,
    };
    let (key, api, session) = if opts.basalt {
        eprintln!(
            "Local Basalt at {} (resume with --basalt)",
            koji_code::api::BASALT
        );
        (
            None,
            Responses::basalt(),
            Session::open_in(&Session::basalt_root()?, &cwd, selection)?,
        )
    } else {
        let key = credentials::load_key()?;
        (
            Some(key.clone()),
            Responses::new(key),
            Session::open(&cwd, selection)?,
        )
    };
    let mut state = if restoring {
        let restored = session.restore()?;
        eprintln!(
            "Restored {} items · {}",
            restored.history.len(),
            restored.status
        );
        if restored.status == Status::Executing {
            eprintln!(
                "Last command outcome unknown. Verify changes before proceeding. --ask enabled."
            );
        }
        if restored.status != Status::Complete {
            initial = Some(Task::Continue);
        }
        restored
    } else {
        Checkpoint::default()
    };
    state.ask |= opts.ask;
    let interrupts = terminal::interrupts()?;
    let cancel = interrupts.token.clone();
    let shell = Shell::temporary(&cwd)?.with_cancellation(cancel.clone());
    let mut agent = Agent::new(Arc::new(api), Box::new(shell), state);
    agent.config.max_turns = opts.max_turns;
    agent.config.auto = !opts.no_auto;
    agent.cancel = cancel.clone();
    let tty = io::stderr().is_terminal() && env::var_os("TERM").as_deref() != Some("dumb".as_ref());
    let answers =
        io::stdout().is_terminal() && env::var_os("TERM").as_deref() != Some("dumb".as_ref());
    #[cfg(windows)]
    let _stderr = tty
        .then(|| terminal::Output::enable(windows_sys::Win32::System::Console::STD_ERROR_HANDLE))
        .transpose()
        .ok()
        .flatten();
    #[cfg(windows)]
    let _stdout = answers
        .then(|| terminal::Output::enable(windows_sys::Win32::System::Console::STD_OUTPUT_HANDLE))
        .transpose()
        .ok()
        .flatten();
    #[cfg(windows)]
    let (tty, answers) = (_stderr.is_some(), _stdout.is_some());
    let mut ui = Console {
        live: composer::Live::default(),
        tty,
        answers,
        session,
        key,
        cancel,
        compact: tty && !opts.verbose && !agent.state.ask,
        interactive: tty && answers && !once && io::stdin().is_terminal(),
        commands: vec![],
        summarized: 0,
    };
    let mut chat = settings::load(&ui.session).unwrap_or_else(|e| {
        eprintln!("Could not load chat settings: {e} Using defaults.");
        Default::default()
    });
    if opts.basalt {
        chat.model = "qwen4".into();
    }
    let model = chat.model.clone();
    settings::apply(agent.config.chat.insert(chat), &mut ui);
    ui.show_id();
    let actions = if cfg!(windows) {
        if opts.no_auto {
            "PowerShell"
        } else {
            "PowerShell and delegation"
        }
    } else if opts.no_auto {
        "Bash"
    } else {
        "Bash and delegation"
    };
    let policy = if agent.state.ask {
        format!("ask before {actions}")
    } else {
        format!("{actions} auto-approved")
    };
    let limit = opts.max_turns.map_or("unlimited".into(), |n| n.to_string());
    let folder = display(&cwd.to_string_lossy());
    if tty {
        let color = env::var_os("NO_COLOR").is_none();
        let title = markdown::paint("◆ koji-code", "1;36", color);
        let policy = markdown::paint(&policy, "33", color);
        eprintln!("\n{title}  {model}\n  {folder}\n  {policy} · requests: {limit}");
    } else {
        eprintln!("{model} · {policy} · {folder} · requests: {limit}");
    }
    if ui.interactive {
        ui.live.surface.editor.restore(&agent.state.history);
        eprintln!("↑↓ history · Tab commands · Ctrl/Alt-V screenshot · /tools commands · /help");
        eprintln!("While working: Enter to steer · Ctrl-G pauses · Ctrl-C stops");
    } else if !once {
        eprintln!("/help for commands · Ctrl-C stops");
    }
    let mut input = terminal::Input::default();
    let result = converse(&mut agent, &mut ui, initial, once, || input.line());
    ui.live.surface.clear();
    ui.flush_activity();
    let usage = agent.state.usage;
    if matches!(result, Err(Error::Interrupted)) {
        eprintln!("\nStopped.");
    }
    eprintln!(
        "Session tokens · {} in · {} out",
        usage.input_tokens, usage.output_tokens
    );
    if ui.session.path().is_file() {
        eprintln!("Resume: {}", ui.resume_command());
    }
    match result {
        Err(Error::Interrupted) => Ok(130),
        other => other,
    }
}

struct Activity {
    command: String,
    status: String,
    success: bool,
    elapsed: Duration,
}

struct Console {
    live: composer::Live,
    tty: bool,
    answers: bool,
    session: Session,
    key: Option<Secret>,
    cancel: Cancellation,
    compact: bool,
    interactive: bool,
    commands: Vec<Activity>,
    summarized: usize,
}

impl Console {
    fn resume_command(&self) -> String {
        let flag = if self.key.is_none() { " --basalt" } else { "" };
        format!("./koji-code{flag} resume {}", self.session.id())
    }

    fn read(
        &mut self,
        fallback: &mut impl FnMut() -> Result<Option<String>>,
    ) -> Result<Option<String>> {
        if self.interactive {
            self.live.surface.read()
        } else {
            if self.tty && io::stdin().is_terminal() {
                write!(io::stderr(), "koji › ")?;
            }
            fallback()
        }
    }
    fn show_id(&self) {
        eprintln!("Session ID: {}", self.session.id());
    }
    fn reset_activity(&mut self) {
        self.commands.clear();
        self.summarized = 0;
    }
    fn flush_activity(&mut self) {
        if self.compact && self.summarized < self.commands.len() {
            let pending = &self.commands[self.summarized..];
            let failed = pending.iter().filter(|entry| !entry.success).count();
            let elapsed = pending
                .iter()
                .map(|e| e.elapsed)
                .sum::<Duration>()
                .as_secs_f32();
            let count = pending.len();
            let plural = if count == 1 { "" } else { "s" };
            let note = if failed > 0 {
                format!(" · {failed} unsuccessful")
            } else {
                String::new()
            };
            eprintln!("  Ran {count} command{plural} · {elapsed:.1}s{note} · /tools for details");
            self.summarized = self.commands.len();
        }
    }
}

fn show_command(label: &str, text: &str, manual: bool, tty: bool) -> io::Result<()> {
    writeln!(io::stderr(), "{}", command_line(label, text, manual, tty))
}
fn command_line(label: &str, text: &str, manual: bool, tty: bool) -> String {
    let safe = display(text);
    if !tty {
        return format!("{label}: {safe}");
    }
    let prefix = if matches!(label, "Bash" | "PowerShell") {
        "  $ ".to_string()
    } else {
        format!("  {label} › ")
    };
    let command = if !manual && (text.chars().count() > 320 || text.split('\n').count() > 4) {
        format!(
            "{} … ({} chars)",
            safe.lines()
                .next()
                .unwrap_or_default()
                .chars()
                .take(160)
                .collect::<String>(),
            text.chars().count()
        )
    } else {
        safe.replace('\n', "\n  │ ")
    };
    format!(
        "{}{command}",
        markdown::paint(&prefix, "1;33", env::var_os("NO_COLOR").is_none())
    )
}

impl AgentIo for Console {
    fn context_usage(&mut self, used: usize, limit: usize, compacted: bool) {
        let suffix = if compacted { " compacted" } else { "" };
        let line = format!("ctx ~{used}/{limit}{suffix}");
        if !self.interactive && (self.tty || compacted) {
            eprintln!("{line}");
        }
        self.live.surface.context = Some(line);
    }
    fn streaming(&self) -> bool {
        self.interactive
    }
    fn preview(&mut self, delta: &str) {
        if self.interactive {
            self.live.surface.preview(delta);
        }
    }
    fn end_preview(&mut self) {
        self.live.surface.clear();
    }
    fn steer(&mut self) -> Steering {
        if !self.interactive {
            return Steering::default();
        }
        match self.live.surface.steer() {
            Ok(queue) => {
                for message in &queue.messages {
                    let text = images::prompt(message);
                    eprintln!("  ↳ You · {}", display(&text).replace('\n', "\n          "));
                }
                queue
            }
            Err(_) => {
                self.cancel.cancel();
                Steering {
                    pause: true,
                    ..Default::default()
                }
            }
        }
    }
    fn checkpoint(&mut self, state: &Checkpoint) -> Result<()> {
        self.session.save_checked(state, self.key.as_ref())
    }
    fn approve(&mut self, proposal: &Proposal, manual: bool) -> Result<bool> {
        if self.cancel.is_cancelled() {
            return Err(Error::Interrupted);
        }
        self.live.surface.clear();
        if manual {
            self.live.surface.before_approval()?;
        }
        let mode = proposal.mode();
        let label = match proposal {
            Proposal::Bash { .. } => if cfg!(windows) { "PowerShell" } else { "Bash" }.into(),
            Proposal::Agent { tier, .. } => format!("Delegate agent ({tier})"),
            _ => format!("Delegate {}", mode.unwrap()),
        };
        if manual || !self.compact || mode.is_some() {
            show_command(&label, proposal.value(), manual, self.tty)?;
        }
        let approved = !manual
            || terminal::confirm(if mode.is_some() {
                "Delegate using additional API requests?"
            } else if self.key.is_none() {
                "Run as your user and send output to local Basalt?"
            } else {
                "Run as your user and send output to OpenAI?"
            })?;
        if approved && mode.is_none() && self.interactive {
            self.live.command(self.cancel.clone())?;
        }
        if !approved && mode.is_none() {
            self.commands.push(Activity {
                command: proposal.value().into(),
                status: "denied".into(),
                success: false,
                elapsed: Duration::ZERO,
            });
        }
        Ok(approved)
    }
    fn emit(&mut self, text: &str) {
        self.live.surface.clear();
        self.flush_activity();
        if self.answers {
            let color = env::var_os("NO_COLOR").is_none();
            let width = terminal::size(true).0.saturating_sub(1).clamp(1, 110);
            println!("\n{}", markdown::paint("◆ koji", "1;36", color));
            println!("{}", markdown::answer(text, width, color));
        } else {
            println!("{}", display(text));
        }
    }
    fn info(&mut self, text: &str) {
        self.live.surface.clear();
        eprintln!("{}", display(text));
    }
    fn thinking(&mut self, step: usize, active: usize, remaining: Option<usize>) {
        if self.interactive {
            let budget = remaining.map_or(String::new(), |n| format!(" · {n} requests left"));
            let label = format!("Thinking · Step {step} · {active} active{budget}");
            if self.live.surface.start(label).is_err() {
                self.cancel.cancel();
            }
        }
    }
    fn command_finished(&mut self, command: &str, result: &ToolResult, elapsed: Duration) {
        if self.live.join().is_err() {
            self.cancel.cancel();
        }
        let outcome = if result.timed_out {
            "timed out".into()
        } else {
            format!("exit {}", result.exit_code)
        };
        let status = format!("{outcome} · {:.1}s", elapsed.as_secs_f32());
        if !self.compact {
            eprintln!("{status}");
        }
        self.commands.push(Activity {
            command: command.into(),
            status,
            elapsed,
            success: result.exit_code == 0 && !result.timed_out,
        });
    }
}

fn split_word(text: &str) -> (&str, &str) {
    text.split_once(char::is_whitespace)
        .map_or((text, ""), |(word, rest)| (word, rest.trim_start()))
}

fn interactive_task(line: &str, agent: &mut Agent, ui: &mut Console) -> Result<Option<Task>> {
    if settings::is_command(line) {
        if let Err(e) = settings::command(line, agent, ui) {
            eprintln!("{e}");
        }
        return Ok(None);
    }
    match line {
        "" => (),
        "/session" => ui.show_id(),
        "/help" => eprintln!("{COMMANDS}"),
        "/usage" => {
            if let Some(context) = &ui.live.surface.context {
                eprintln!("{context}");
            }
            eprintln!(
                "{} input · {} output tokens",
                agent.state.usage.input_tokens, agent.state.usage.output_tokens
            );
        }
        "/image" => eprintln!("Clipboard images require an interactive terminal."),
        "/tools" => {
            if ui.commands.is_empty() {
                eprintln!("No commands in the last task.");
            }
            for Activity {
                command, status, ..
            } in &ui.commands
            {
                show_command(
                    if cfg!(windows) { "PowerShell" } else { "Bash" },
                    command,
                    true,
                    ui.tty,
                )?;
                eprintln!("{status}");
            }
        }
        "/clear" => {
            ui.session.clear()?;
            ui.live.surface.context = None;
            ui.live.surface.editor.clear();
            agent.state = Checkpoint {
                ask: agent.state.ask,
                usage: agent.state.usage,
                ..Default::default()
            };
            ui.reset_activity();
            eprintln!("Conversation and checkpoint cleared. Scratch remains until exit.");
            ui.show_id();
        }
        "/continue" => {
            if agent.state.workflow.is_none() && agent.state.history.is_empty() {
                eprintln!("No task to continue.");
            } else {
                return Ok(Some(Task::Continue));
            }
        }
        _ if agent.state.workflow.is_some() => {
            eprintln!("Mode paused. Use /continue to resume or /clear to discard it.")
        }
        _ => {
            let (verb, mut text) = split_word(line);
            let Some(mode) = verb.strip_prefix('/').and_then(|v| v.parse::<Mode>().ok()) else {
                return Ok(Some(Task::Chat(line.into())));
            };
            let mut tier = None;
            let (option, rest) = split_word(text);
            if mode == Mode::Agent && (option == "--tier" || option.starts_with("--tier=")) {
                let (name, rest) = match option.strip_prefix("--tier=") {
                    Some(name) => (name, rest),
                    None => split_word(rest),
                };
                tier = name.parse().ok();
                if tier.is_none() || rest.is_empty() {
                    eprintln!("Usage: /agent --tier tiny|small|medium|large TASK");
                    return Ok(None);
                }
                text = rest;
            }
            if text.is_empty() {
                eprintln!("Usage: {verb} TASK");
            } else {
                return Ok(Some(Task::Explicit(mode, text.into(), tier)));
            }
        }
    }
    Ok(None)
}

fn converse(
    agent: &mut Agent,
    ui: &mut Console,
    mut first: Option<Task>,
    once: bool,
    mut read: impl FnMut() -> Result<Option<String>>,
) -> Result<u8> {
    loop {
        let task = if let Some(task) = first.take() {
            task
        } else {
            let Some(mut line) = ui.read(&mut read)? else {
                return Ok(0);
            };
            if ui.interactive && ui.live.surface.editor.image_command(&line) {
                continue;
            }
            if input_text(&line) == "/paste" {
                eprintln!("Paste text. Finish with /end on its own line.");
                line.clear();
                loop {
                    let Some(part) = ui.read(&mut read)? else {
                        return Ok(0);
                    };
                    if part == "/end" {
                        break;
                    }
                    line.push_str(&part);
                    line.push('\n');
                }
            }
            let line = input_text(&line);
            if line == "/exit" {
                return Ok(0);
            }
            if ui.interactive {
                ui.live.surface.editor.remember(line);
            }
            let Some(task) = interactive_task(line, agent, ui)? else {
                ui.live.surface.editor.images.clear();
                continue;
            };
            if let Task::Explicit(Mode::Zerg | Mode::Cook, _, _) = &task {
                // These workflows inherit the conversation, not multipart tasks.
                let content = ui.live.surface.editor.images.submit(line.into());
                if content.is_array() {
                    agent
                        .state
                        .history
                        .push(serde_json::json!({"role":"user","content":content}));
                }
            }
            task
        };
        ui.reset_activity();
        let start = Instant::now();
        let before = agent.state.usage;
        let images = &mut ui.live.surface.editor.images;
        let result = match task {
            Task::Chat(text) => agent.ask(images.submit(text), ui),
            Task::Explicit(mode, text, tier) => agent.explicit(mode, images.submit(text), tier, ui),
            Task::Continue => {
                images.clear();
                agent.resume(ui)
            }
        };
        ui.live.finish()?;
        if ui.cancel.is_cancelled() {
            return Err(Error::Interrupted);
        }
        ui.flush_activity();
        match result {
            Err(e @ (Error::Paused(_) | Error::TurnLimit)) => {
                eprintln!(
                    "{} Checkpoint saved. Use /continue or {}.",
                    display(&e.to_string()),
                    ui.resume_command()
                );
                if once {
                    return Ok(2);
                }
            }
            Err(e) => return Err(e),
            Ok(_) if once => return Ok(0),
            Ok(_) => {
                let after = agent.state.usage;
                let tokens = (after.input_tokens - before.input_tokens)
                    .saturating_add(after.output_tokens - before.output_tokens);
                eprintln!(
                    "Worked for {:.1}s · {tokens} tokens",
                    start.elapsed().as_secs_f32()
                );
            }
        }
    }
}

#[cfg(test)]
mod tests;
