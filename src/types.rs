use crate::{Error, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::sync::Arc;

pub type History = Vec<Value>;
pub type Content = Value;
pub type Cancellation = tokio_util::sync::CancellationToken;
/// A non-blocking sink for speculative text only.
pub type Preview = Option<Arc<dyn Fn(&str) + Send + Sync>>;

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(default)]
pub struct Usage {
    pub input_tokens: u64,
    pub output_tokens: u64,
}

impl std::ops::AddAssign for Usage {
    fn add_assign(&mut self, other: Self) {
        self.input_tokens = self.input_tokens.saturating_add(other.input_tokens);
        self.output_tokens = self.output_tokens.saturating_add(other.output_tokens);
    }
}

macro_rules! labels {
    ($ty:ident { $($variant:ident => $name:literal),+ }) => {
        #[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
        pub enum $ty { $(#[serde(rename=$name)] $variant),+ }
        impl $ty {
            pub const fn as_str(self) -> &'static str {
                match self { $(Self::$variant => $name),+ }
            }
        }
        impl std::fmt::Display for $ty {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result { f.write_str(self.as_str()) }
        }
        impl std::str::FromStr for $ty {
            type Err = Error;
            fn from_str(s: &str) -> Result<Self> {
                match s { $($name => Ok(Self::$variant),)+ _ => Err(Error::Protocol(concat!("Invalid ", stringify!($ty), ".").into())) }
            }
        }
    };
}
labels!(Status { Working => "working", Proposed => "proposed", Executing => "executing", Paused => "paused", Complete => "complete" });
labels!(Tier { Tiny => "tiny", Small => "small", Medium => "medium", Large => "large" });
labels!(Mode { Agent => "agent", Zerg => "zerg", Cook => "cook" });
labels!(Verbosity { Low => "low", Medium => "medium", High => "high" });
labels!(ServiceTier { Auto => "auto", Default => "default", Flex => "flex", Priority => "priority" });
labels!(Effort {
    None => "none", Minimal => "minimal", Low => "low", Medium => "medium",
    High => "high", XHigh => "xhigh"
});

#[derive(Clone, Debug, Default)]
pub struct RequestSpec {
    pub verbosity: Option<Verbosity>,
    pub max_output_tokens: Option<u32>,
    pub service_tier: Option<ServiceTier>,
    pub deadline: Option<std::time::Duration>,
    pub instructions: String,
    pub history: History,
    pub tools: Vec<Value>,
    pub model: Option<String>,
    pub effort: Option<Effort>,
    pub stream: bool,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Response {
    pub output: History,
    pub usage: Usage,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ToolResult {
    pub exit_code: i64,
    pub output: String,
    pub timed_out: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub full_output_path: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Report {
    pub output: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub full_output_path: Option<String>,
}

/// Call on a disposable request worker, never the conversation thread.
pub trait Transport: Send + Sync {
    fn local(&self) -> bool {
        false
    }
    fn local_window(&self) -> Option<usize> {
        None
    }
    fn local_tokens(&self, _req: &RequestSpec) -> Option<usize> {
        None
    }
    fn create(&self, req: RequestSpec, cancel: Cancellation, preview: Preview) -> Result<Response>;
}

pub trait Runner {
    fn run(&self, command: &str) -> Result<ToolResult>;
    fn report(&self, text: &str) -> Result<Report>;
    /// Never default to an unsandboxed host shell when adapting another runner.
    fn child(&self) -> Result<Box<dyn Runner>> {
        Err(Error::Protocol("Child scratch unavailable.".into()))
    }
}
