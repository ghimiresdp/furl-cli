//! What goes into a download and what comes out of it: the answer to the
//! probe, the caller's decisions, and the result.

use std::path::PathBuf;

use super::config::DownloadConfig;

/// What the server told us about a file, before anything is written to disk.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct RemoteFile {
    /// The requested url, not the target of a redirect. Credentials embedded
    /// in it are removed, so it is safe to show or save.
    pub url: String,
    /// A bare file name that is safe to use, from `Content-Disposition` or
    /// else from the url.
    pub suggested_name: Option<String>,
    /// Size in bytes. `None` when the server doesn't support byte ranges.
    pub size: Option<u64>,
    /// Whether the file can be downloaded in parallel chunks.
    pub accepts_ranges: bool,
    pub content_type: Option<String>,
    pub etag: Option<String>,
    pub last_modified: Option<String>,
}

impl RemoteFile {
    /// The suggested name, or `download.dat` when there is none.
    pub fn file_name(&self) -> &str {
        self.suggested_name.as_deref().unwrap_or("download.dat")
    }
}

/// What to do when the destination already exists.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum ExistingFile {
    /// Stop with [`DownloadError::Exists`](crate::DownloadError::Exists) and
    /// leave the file alone.
    #[default]
    Fail,
    Overwrite,
}

/// How to download a [`RemoteFile`]. Start from [`DownloadPlan::new`] and
/// change the fields that need another value.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct DownloadPlan {
    /// Full path of the file to write.
    pub dest: PathBuf,
    /// Number of parallel workers. `0` is treated as `1`.
    pub threads: u8,
    /// Largest chunk to request at once, in bytes.
    pub max_chunk_size: u64,
    pub on_existing: ExistingFile,
}

impl DownloadPlan {
    /// A plan with the defaults of [`DownloadConfig`] that never replaces an
    /// existing file.
    pub fn new<P: Into<PathBuf>>(dest: P) -> Self {
        let defaults = DownloadConfig::new();
        Self {
            dest: dest.into(),
            threads: defaults.threads,
            max_chunk_size: defaults.max_chunk_size,
            on_existing: ExistingFile::default(),
        }
    }
}

/// How a download is split up.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct ChunkLayout {
    /// Number of chunks. `1` when the size is unknown, `0` for an empty file.
    pub chunks: usize,
    /// Size of every chunk except possibly the last, in bytes. `0` when the
    /// size is unknown.
    pub chunk_size: u64,
    /// The most chunks that are downloaded at the same time.
    pub workers: usize,
}

/// A finished download.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct Summary {
    /// The file that was written.
    pub dest: PathBuf,
    /// Its size in bytes.
    pub bytes: u64,
}

/// A handle for controlling a running download.
///
/// It has no controls yet. `fetch` already takes it so that adding them later
/// does not change its signature.
#[derive(Clone, Debug, Default)]
#[non_exhaustive]
pub struct DownloadControl {}

impl DownloadControl {
    pub fn new() -> Self {
        Self::default()
    }
}
