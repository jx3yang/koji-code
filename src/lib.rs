//! Native Koji engine. The CLI owns presentation, approvals and checkpoint I/O.
//! Implement [`Transport`] and [`Runner`] for offline or constrained environments.

// The Unix supervisor relies on Linux waitid semantics to kill descendants
// before reaping the group leader. Never silently omit that guarantee.
#[cfg(not(any(windows, target_os = "linux")))]
compile_error!("Koji process supervision currently supports Windows and Linux only.");

pub mod agent;
pub mod api;
pub mod credentials;
pub mod diagnostics;
pub mod error;
mod local_context;
mod local_request;
pub mod prompts;
pub mod session;
pub mod shell;
mod sse;
pub mod storage;
pub mod types;
pub mod workflows;

pub use credentials::Secret;
pub use error::{Error, Result};
pub use types::*;
