use super::{Agent, Console, Error, Result, Session, split_word};
use koji_code::{agent::ChatSettings, storage};

fn invalid() -> Error {
    Error::Protocol("Invalid chat setting. See /help for accepted values.".into())
}

fn validate(s: &ChatSettings) -> Result<()> {
    if !(1..=128).contains(&s.model.len())
        || !s
            .model
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"-._:".contains(&c))
        || !(1..=86400).contains(&s.timeout)
        || s.max_output_tokens.is_some_and(|n| n < 16)
    {
        return Err(invalid());
    }
    Ok(())
}

fn path(session: &Session) -> std::path::PathBuf {
    session.path().with_file_name("chat-settings.json")
}

pub fn load(session: &Session) -> Result<ChatSettings> {
    let file = path(session);
    if !file.try_exists()? {
        return Ok(ChatSettings::default());
    }
    let s = serde_json::from_str(&storage::read_private(&file)?).map_err(|_| invalid())?;
    validate(&s)?;
    Ok(s)
}

fn summary(s: &ChatSettings) -> String {
    let effort = s.effort.map_or("default", |v| v.as_str());
    let stream = if s.stream { "on" } else { "off" };
    let max = s
        .max_output_tokens
        .map_or_else(|| "auto".into(), |n| n.to_string());
    let tier = s.service_tier.map_or("unset", |v| v.as_str());
    format!(
        "{} | effort:{effort} verb:{} stream:{stream} max:{max} tier:{tier} {}s",
        s.model, s.verbosity, s.timeout
    )
}

pub fn apply(s: &ChatSettings, ui: &mut Console) {
    ui.live.surface.settings = Some(summary(s));
}

pub fn is_command(line: &str) -> bool {
    matches!(
        split_word(line).0,
        "/settings"
            | "/model"
            | "/effort"
            | "/verbosity"
            | "/stream"
            | "/max-tokens"
            | "/service-tier"
            | "/timeout"
    )
}

pub fn command(line: &str, agent: &mut Agent, ui: &mut Console) -> Result<()> {
    let mut s = agent.config.chat.clone().unwrap_or_default();
    match split_word(line) {
        ("/settings", "save") => {
            let json = serde_json::to_string(&s).map_err(|_| invalid())?;
            storage::write_private(&path(&ui.session), &json)?;
            eprintln!("Saved chat defaults for this workspace.");
        }
        ("/settings", "reset") => s = ChatSettings::default(),
        (_, "") => (),
        ("/model", _) if ui.key.is_none() => {
            return Err(Error::Protocol("Basalt uses qwen4.".into()));
        }
        ("/model", id) => s.model = id.into(),
        ("/effort", "default") => s.effort = None,
        ("/effort", v) => s.effort = Some(v.parse()?),
        ("/verbosity", v) => s.verbosity = v.parse()?,
        ("/stream", "on") => s.stream = true,
        ("/stream", "off") => s.stream = false,
        ("/max-tokens", "default") => s.max_output_tokens = None,
        ("/max-tokens", v) => s.max_output_tokens = Some(v.parse().map_err(|_| invalid())?),
        ("/service-tier", "unset") => s.service_tier = None,
        ("/service-tier", v) => s.service_tier = Some(v.parse()?),
        ("/timeout", v) => s.timeout = v.parse().map_err(|_| invalid())?,
        _ => return Err(invalid()),
    }
    if ui.key.is_none() {
        s.model = "qwen4".into();
    }
    validate(&s)?;
    eprintln!("{}", summary(&s));
    apply(agent.config.chat.insert(s), ui);
    Ok(())
}
