use crate::{Content, Error, History, Mode, Result, Secret, Status, Tier, Usage, storage};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    env, fs,
    path::{Path, PathBuf},
    time::SystemTime,
};

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Step {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub history: Option<History>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub answer: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub denied: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Workflow {
    pub mode: Mode,
    pub task: Content,
    pub steps: BTreeMap<String, Step>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub call_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tier: Option<Tier>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub history: Option<History>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub active: Option<String>,
}
impl Workflow {
    pub fn new(mode: Mode, task: Content) -> Self {
        Self {
            mode,
            task,
            steps: BTreeMap::new(),
            call_id: None,
            tier: None,
            history: None,
            active: None,
        }
    }
}

/// Operator-facing metadata only. Never include arguments, results, paths,
/// model-generated labels or provider call IDs in the activity feed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ToolStatus {
    Running,
    Completed,
    Failed,
    Denied,
    Interrupted,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolRecord {
    pub id: String,
    pub name: String,
    pub summary: String,
    pub status: ToolStatus,
    pub duration_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unix_ms: Option<u64>,
    pub history_index: usize,
}

// Only map literal prefixes to fixed public categories. This is a display
// hint, never a shell parser, access decision, or replacement for approval.
fn shell_summary(command: &str) -> &'static str {
    let mut words = command.split_ascii_whitespace();
    match (
        words.next().unwrap_or_default(),
        words.next().unwrap_or_default(),
    ) {
        ("rg" | "grep" | "find" | "fd", _) => "Searching files",
        ("cat" | "head" | "tail" | "less" | "wc", _) => "Reading files",
        ("ls" | "pwd" | "tree", _) => "Inspecting workspace",
        ("git", "diff" | "show" | "status" | "log") => "Reviewing repository changes",
        ("cargo" | "go" | "npm", "test") | ("pytest", _) => "Running tests",
        ("cargo" | "go", "build") | ("make", _) => "Building project",
        ("cargo", "clippy" | "check" | "fmt") => "Checking code",
        _ => "Shell command",
    }
}

impl ToolRecord {
    pub(crate) fn start(mode: Option<Mode>, command: &str, history_index: usize) -> Result<Self> {
        let (name, summary) = match mode {
            None => ("bash", shell_summary(command)),
            Some(Mode::Agent) => ("agent", "Focused worker"),
            Some(Mode::Zerg) => ("zerg", "Plan and verify parallel work"),
            Some(Mode::Cook) => ("cook", "Measure and refine"),
        };
        Ok(Self {
            id: new_id()?,
            name: name.into(),
            summary: summary.into(),
            status: ToolStatus::Running,
            duration_ms: 0,
            unix_ms: unix_ms(),
            history_index,
        })
    }
}

fn unix_ms() -> Option<u64> {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .ok()?
        .as_millis()
        .try_into()
        .ok()
}

/// Sparse sidecar for the unabridged main transcript, never model input.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistoryMeta {
    pub history_index: usize,
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unix_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Checkpoint {
    #[serde(default)]
    pub ask: bool,
    pub status: Status,
    pub history: History,
    pub usage: Usage,
    pub workflow: Option<Workflow>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tool_records: Vec<ToolRecord>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub history_meta: Vec<HistoryMeta>,
}
impl Default for Checkpoint {
    fn default() -> Self {
        Self {
            ask: false,
            status: Status::Working,
            history: vec![],
            usage: Usage::default(),
            workflow: None,
            tool_records: vec![],
            history_meta: vec![],
        }
    }
}

fn invalid() -> Error {
    Error::Storage("Invalid session checkpoint.".into())
}

impl Checkpoint {
    /// Only index new rows. A legacy session has no reliable creation times.
    pub(crate) fn index_history(&mut self, from: usize, steering_ids: &[String]) -> Result<()> {
        let steer_start = self
            .history
            .len()
            .checked_sub(steering_ids.len())
            .ok_or_else(invalid)?;
        if steer_start < from {
            return Err(invalid());
        }
        for (history_index, item) in self.history.iter().enumerate().skip(from) {
            if !matches!(item["role"].as_str(), Some("user" | "assistant"))
                && item["type"] != "message"
                && !crate::api::is_compaction(item)
            {
                continue;
            }
            let input_id = if history_index >= steer_start {
                if item["role"] != "user" {
                    return Err(invalid());
                }
                Some(steering_ids[history_index - steer_start].clone())
            } else {
                None
            };
            self.history_meta.push(HistoryMeta {
                history_index,
                id: new_id()?,
                unix_ms: unix_ms(),
                input_id,
            });
        }
        Ok(())
    }

    fn recover(&mut self) -> Result<()> {
        // This process does not own calls from a previous bridge turn.
        for record in &mut self.tool_records {
            if record.status == ToolStatus::Running {
                record.status = ToolStatus::Interrupted;
            }
        }
        let outcome = match self.status {
            Status::Proposed => "Interrupted before execution. No command ran.",
            Status::Executing => {
                self.ask = true;
                "Interrupted. Outcome unknown. Check the workspace before proceeding."
            }
            _ => return Ok(()),
        };
        let history = match &mut self.workflow {
            Some(flow) => {
                let active = flow.active.as_ref().ok_or_else(invalid)?;
                let step = flow.steps.get_mut(active).ok_or_else(invalid)?;
                step.history
                    .as_mut()
                    .or(flow.history.as_mut())
                    .unwrap_or(&mut self.history)
            }
            None => &mut self.history,
        };
        let call = history
            .iter()
            .rev()
            .find(|i| i["type"] == "function_call" || i["type"] == "function_call_output")
            .ok_or_else(invalid)?;
        if call["type"] != "function_call" {
            return Err(invalid());
        }
        let id = call["call_id"]
            .as_str()
            .filter(|s| !s.trim().is_empty())
            .ok_or_else(invalid)?;
        history.push(json!({"type":"function_call_output","call_id":id,"output":outcome}));
        Ok(())
    }
}

#[derive(Debug, Clone)]
pub enum Selection {
    New,
    Latest,
    Id(String),
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionEntry {
    pub id: String,
    pub path: PathBuf,
    pub modified: SystemTime,
}
#[derive(Debug)]
pub struct Session {
    cwd: PathBuf,
    path: PathBuf,
    id: String,
}

pub fn valid_id(s: &str) -> bool {
    s.len() == 32
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}
fn new_id() -> Result<String> {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes)
        .map_err(|_| Error::Storage("Unable to allocate session ID.".into()))?;
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    Ok(format!("{:032x}", u128::from_be_bytes(bytes)))
}

fn state_home() -> Result<PathBuf> {
    match env::var_os("XDG_STATE_HOME") {
        Some(p) if !p.is_empty() => Ok(p.into()),
        _ => Ok(storage::home()?.join(".local/state")),
    }
}

fn folder(root: &Path, cwd: &Path) -> Result<PathBuf> {
    if !root.is_absolute() {
        return Err(Error::Storage("XDG_STATE_HOME must be absolute.".into()));
    }
    let hash = Sha256::digest(cwd.as_os_str().as_encoded_bytes());
    let dir = root.join("koji-code").join(format!("{hash:x}"));
    storage::create_private_dir(&dir)?;
    Ok(dir)
}

// For latest selection *include* unsafe candidates before ordering. Never fall
// back to an older conversation if the newest one isn't safe to open.
fn discover(dir: &Path, include_unsafe: bool) -> Result<Vec<(SessionEntry, bool)>> {
    let mut files = Vec::new();
    for item in fs::read_dir(dir)? {
        let path = item?.path();
        let Some(id) = path
            .file_stem()
            .and_then(|s| s.to_str())
            .filter(|s| valid_id(s))
        else {
            continue;
        };
        if path
            .extension()
            .is_none_or(|s| s != "json" && !(cfg!(windows) && s.eq_ignore_ascii_case("json")))
        {
            continue;
        }
        let meta = path.symlink_metadata()?;
        let safe = meta.is_file() && storage::private(&meta);
        if include_unsafe || safe {
            files.push((
                SessionEntry {
                    id: id.to_owned(),
                    path,
                    modified: meta.modified()?,
                },
                safe,
            ));
        }
    }
    files.sort_unstable_by(|(a, _), (b, _)| (b.modified, &b.id).cmp(&(a.modified, &a.id)));
    Ok(files)
}
impl Session {
    pub fn id(&self) -> &str {
        &self.id
    }
    pub fn path(&self) -> &Path {
        &self.path
    }
    pub fn cwd(&self) -> &Path {
        &self.cwd
    }
    pub fn folder(cwd: &Path) -> Result<PathBuf> {
        folder(&state_home()?, &storage::resolve(cwd)?)
    }
    pub fn basalt_root() -> Result<PathBuf> {
        Ok(state_home()?.join("koji-basalt"))
    }
    pub fn saved(cwd: &Path) -> Result<Vec<SessionEntry>> {
        Self::saved_in(&state_home()?, cwd)
    }
    pub fn saved_in(root: &Path, cwd: &Path) -> Result<Vec<SessionEntry>> {
        Ok(discover(&folder(root, &storage::resolve(cwd)?)?, false)?
            .into_iter()
            .map(|(entry, _)| entry)
            .collect())
    }
    pub fn open(cwd: &Path, selection: Selection) -> Result<Self> {
        Self::open_in(&state_home()?, cwd, selection)
    }
    pub fn open_in(root: &Path, cwd: &Path, selection: Selection) -> Result<Self> {
        let cwd = storage::resolve(cwd)?;
        let dir = folder(root, &cwd)?;
        let unsafe_file = || Error::Storage("Refusing to load a non-private checkpoint.".into());
        let id = match selection {
            Selection::New => new_id()?,
            Selection::Latest => {
                let (entry, safe) = discover(&dir, true)?.into_iter().next().ok_or_else(|| {
                    Error::Storage("No saved session in this working directory.".into())
                })?;
                if !safe {
                    return Err(unsafe_file());
                }
                entry.id
            }
            Selection::Id(id) => {
                if !valid_id(&id) {
                    return Err(Error::Storage(
                        "Invalid session ID. Use ./koji-code sessions to list IDs.".into(),
                    ));
                }
                let file = dir.join(format!("{id}.json"));
                match file.symlink_metadata() {
                    Ok(meta) if meta.is_file() && storage::private(&meta) => (),
                    Ok(_) => return Err(unsafe_file()),
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                        return Err(Error::Storage(
                            "Session not found in this working directory.".into(),
                        ));
                    }
                    Err(e) => return Err(e.into()),
                }
                id
            }
        };
        Ok(Self {
            cwd,
            path: dir.join(format!("{id}.json")),
            id,
        })
    }
    pub fn clear(&mut self) -> Result<()> {
        let id = new_id()?;
        storage::remove_private(&self.path)?;
        self.path.set_file_name(format!("{id}.json"));
        self.id = id;
        Ok(())
    }
    pub fn save(&self, state: &Checkpoint, key: &Secret) -> Result<()> {
        self.save_checked(state, Some(key))
    }
    pub fn save_checked(&self, state: &Checkpoint, key: Option<&Secret>) -> Result<()> {
        #[derive(Serialize)]
        struct Record<'a> {
            version: u8,
            cwd: &'a Path,
            #[serde(flatten)]
            state: &'a Checkpoint,
        }
        let payload = serde_json::to_string(&Record {
            version: 1,
            cwd: &self.cwd,
            state,
        })
        .map_err(|_| invalid())?;
        if key.is_some_and(|key| key.in_json(&payload)) {
            return Err(Error::Storage(
                "Stopped before saving a session containing the configured API key.".into(),
            ));
        }
        storage::write_private(&self.path, &payload).inspect_err(|e| {
            if let Error::Io(err) = e {
                crate::diagnostics::io_failure("checkpoint.write", err);
            }
        })
    }
    /// Returns the original status for UI reporting. `ask` includes the unknown-
    /// outcome safety override; the CLI must also OR it with its requested policy.
    pub fn restore(&self) -> Result<Checkpoint> {
        let text = storage::read_private(&self.path)?;
        let mut data = crate::api::strict_json(text.as_bytes()).map_err(|_| invalid())?;
        if data["version"] != 1
            || data["cwd"].as_str() != Some(self.cwd.to_str().ok_or_else(invalid)?)
        {
            return Err(Error::Storage(
                "Checkpoint belongs to another directory or version.".into(),
            ));
        }
        if !data["usage"].is_object() {
            return Err(invalid());
        }
        if data["workflow"]["mode"] == "swarm" {
            data["workflow"]["mode"] = json!("zerg");
        }
        if let Some(flow) = data.get("workflow").filter(|f| !f.is_null()) {
            let steps = flow["steps"].as_object().ok_or_else(invalid)?;
            if flow.get("history").is_some_and(|h| !h.is_array())
                || steps
                    .values()
                    .any(|s| !s.is_object() || s.get("history").is_some_and(|h| !h.is_array()))
            {
                return Err(invalid());
            }
        }
        let mut state: Checkpoint = serde_json::from_value(data).map_err(|_| invalid())?;
        state.recover()?;
        Ok(state)
    }
}

#[cfg(test)]
#[path = "session_tests.rs"]
mod tests;
