use thiserror::Error;
use windows::Win32::Foundation::{ERROR_ACCESS_DENIED, ERROR_SUCCESS, WIN32_ERROR};

#[derive(Debug, Error)]
pub enum EtwError {
    #[error(
        "access denied: real-time ETW sessions need administrator rights or membership in the \
         Performance Log Users group"
    )]
    AccessDenied,
    #[error("{call} failed: {source}")]
    Win32 {
        call: &'static str,
        #[source]
        source: windows::core::Error,
    },
}

impl EtwError {
    pub(crate) fn from_status(call: &'static str, status: WIN32_ERROR) -> Self {
        match status {
            ERROR_ACCESS_DENIED => Self::AccessDenied,
            other => Self::Win32 { call, source: other.into() },
        }
    }

    pub(crate) fn check(call: &'static str, status: WIN32_ERROR) -> Result<(), Self> {
        if status == ERROR_SUCCESS { Ok(()) } else { Err(Self::from_status(call, status)) }
    }
}
