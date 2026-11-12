use thiserror::Error;

#[non_exhaustive]
#[derive(Debug, Error)]
pub enum VncError {
    #[error("Auth is required but no password provided")]
    NoPassword,
    #[error("No VNC encoding selected")]
    NoEncoding,
    #[error("Unknown VNC security type: {0}")]
    InvalidSecurityType(u8),
    #[error("Wrong password")]
    WrongPassword,
    #[error("Connect error with unknown reason")]
    ConnectError,
    #[error("Unknown pixel format")]
    WrongPixelFormat,
    #[error("Unkonw server message")]
    WrongServerMessage,
    #[error("Image data cannot be decoded correctly")]
    InvalidImageData,
    #[error("The VNC client isn't started. Or it is already closed")]
    ClientNotRunning,
    #[error(transparent)]
    IoError(#[from] std::io::Error),
    #[error("VNC Error with message: {0}")]
    General(String),
    /// The server said something this client cannot make sense of.
    #[error("protocol error: {0}")]
    Protocol(String),
    /// The login was refused.
    #[error("{0}")]
    AuthFailed(String),
    /// The password was right and the account still may not share the screen.
    #[error("{0}")]
    AccessDenied(String),
    /// Something about the account is missing, such as its name.
    #[error("{0}")]
    CredentialsRequired(String),
    /// A Mac presented a host key nothing is pinned for yet.
    #[error("the Mac's host key ({bits}-bit RSA) is not known yet: {fingerprint}")]
    HostKeyUnknown { fingerprint: String, bits: usize },
    /// A Mac presented a different host key from the one pinned for it.
    #[error(
        "the Mac's host key has changed. Pinned {expected}, presented {actual}. \
         Someone may be intercepting the connection, or the Mac was reinstalled"
    )]
    HostKeyChanged { expected: String, actual: String },
}

impl<T> From<tokio::sync::mpsc::error::SendError<T>> for VncError {
    fn from(_value: tokio::sync::mpsc::error::SendError<T>) -> Self {
        VncError::General("Channel closed".to_string())
    }
}
