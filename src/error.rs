use thiserror::Error;

pub type Result<T> = std::result::Result<T, Error>;

/// Messages are for display. Never wrap raw HTTP, TLS or JSON diagnostics here.
#[derive(Debug, Error)]
pub enum Error {
    #[error("{0}")]
    Api(String),
    #[error("{1}")]
    Rejected(&'static str, String),
    #[error("{0}")]
    ConnectionLost(String),
    #[error("{0}")]
    Protocol(String),
    #[error("{0}")]
    Paused(String),
    #[error("Request limit reached. Last proposed tool call was not executed.")]
    TurnLimit,
    #[error("Request interrupted.")]
    Interrupted,
    #[error("{0}")]
    Storage(String),
    #[error(transparent)]
    Io(std::io::Error),
}

impl From<std::io::Error> for Error {
    #[track_caller]
    fn from(error: std::io::Error) -> Self {
        crate::diagnostics::io_failure("io", &error);
        Self::Io(error)
    }
}
