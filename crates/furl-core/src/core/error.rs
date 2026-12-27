use std::{fmt, io, path::PathBuf};

use reqwest::StatusCode;

/// Why a download failed.
///
/// `probe`, `fetch` and `download` return it boxed; get it back with
/// `downcast_ref`:
///
/// ```rust
/// use furl_core::DownloadError;
///
/// fn needs_password(err: &(dyn std::error::Error + Send + Sync + 'static)) -> bool {
///     matches!(
///         err.downcast_ref::<DownloadError>(),
///         Some(DownloadError::Status { code: 401, .. })
///     )
/// }
/// ```
#[derive(Debug)]
#[non_exhaustive]
pub enum DownloadError {
    /// The server answered with an HTTP error status (4xx or 5xx).
    Status { code: u16, url: String },
    /// The connection failed or was dropped.
    Network(String),
    /// The server did not send the byte range that was requested.
    BadRange(String),
    /// The destination exists, and the plan says [`ExistingFile::Fail`].
    ///
    /// [`ExistingFile::Fail`]: crate::ExistingFile::Fail
    Exists(PathBuf),
    /// The file could not be created or written.
    Io(io::Error),
}

impl fmt::Display for DownloadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Status { code, url } => match StatusCode::from_u16(*code) {
                Ok(status) => write!(f, "server responded with {status} for {url}"),
                Err(_) => write!(f, "server responded with {code} for {url}"),
            },
            Self::Network(message) | Self::BadRange(message) => f.write_str(message),
            Self::Exists(path) => write!(f, "{} already exists", path.display()),
            Self::Io(err) => err.fmt(f),
        }
    }
}

impl std::error::Error for DownloadError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(err) => Some(err),
            _ => None,
        }
    }
}

impl From<io::Error> for DownloadError {
    fn from(err: io::Error) -> Self {
        Self::Io(err)
    }
}

impl From<reqwest::Error> for DownloadError {
    fn from(err: reqwest::Error) -> Self {
        Self::Network(err.to_string())
    }
}
