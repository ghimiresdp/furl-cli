use std::{
    cmp::min,
    error::Error,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};

use reqwest::{
    self, RequestBuilder, Response, StatusCode, Url,
    header::{
        AsHeaderName, CONTENT_DISPOSITION, CONTENT_RANGE, CONTENT_TYPE, ETAG, HeaderMap,
        LAST_MODIFIED, RANGE,
    },
};

// use tokio::stream;
use futures_util::StreamExt;
use tokio::{
    fs::{File, OpenOptions},
    io::{AsyncSeekExt, AsyncWriteExt, SeekFrom},
    sync::Mutex,
    task::JoinSet,
};

use super::{
    config::DownloadConfig,
    error::DownloadError,
    plan::{ChunkLayout, DownloadControl, DownloadPlan, ExistingFile, RemoteFile, Summary},
};

type BoxError = Box<dyn Error + Send + Sync>;

const _1MB: u64 = 1024 * 1024;
/// How much downloaded data a chunk holds in memory before writing it to the
/// file.
const WRITE_BUFFER_SIZE: u64 = _1MB;

pub trait ProgressReporter: Send + Sync {
    /// Called once before a chunk starts downloading. `total_bytes` is `0`
    /// when the size is unknown (the server sent no `Content-Range`), in
    /// which case the whole file is streamed as chunk `0`.
    fn on_start(&self, chunk_index: usize, total_bytes: u64);
    fn on_progress(&self, chunk_index: usize, bytes_downloaded: u64);
    /// Called once the whole chunk has been written to the file and flushed.
    fn on_finish(&self, chunk_index: usize);
    /// Called once per download, before the file is created and before any
    /// other method.
    fn on_plan(&self, _remote: &RemoteFile, _layout: &ChunkLayout) {}
}

// No-op for consumers who don't care about progress
pub struct NoopReporter;

impl ProgressReporter for NoopReporter {
    fn on_start(&self, _chunk_index: usize, _total_bytes: u64) {}
    fn on_progress(&self, _chunk_index: usize, _bytes_downloaded: u64) {}
    fn on_finish(&self, _chunk_index: usize) {}
}

/// Credentials for HTTP Basic Authentication.
///
/// Kept on the [`Downloader`] rather than in `DownloadConfig`, since the
/// config is meant to be persisted and credentials should never be written
/// to disk.
#[derive(Clone)]
pub struct BasicAuth {
    pub username: String,
    pub password: Option<String>,
}

// hand-written so the password never leaks through `{:?}` in logs or panics
impl std::fmt::Debug for BasicAuth {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BasicAuth")
            .field("username", &self.username)
            .field("password", &self.password.as_ref().map(|_| "***"))
            .finish()
    }
}

/// Turns an HTTP error status (4xx/5xx) into an error, so an error page such
/// as a `401 Unauthorized` body is never saved as if it were the file.
///
/// `416 Range Not Satisfiable` is let through: it is what servers answer to
/// the `bytes=0-0` probe for an empty file.
fn check_status(response: Response) -> Result<Response, DownloadError> {
    let status = response.status();
    if (status.is_client_error() || status.is_server_error())
        && status != StatusCode::RANGE_NOT_SATISFIABLE
    {
        return Err(DownloadError::Status {
            code: status.as_u16(),
            url: response.url().to_string(),
        });
    }
    Ok(response)
}

/// Checks that the server honored a `Range` request with `206 Partial
/// Content`. Any other status means the body is not the requested range: a
/// `200 OK` carries the whole file, which would be written at the chunk's
/// offset and corrupt the download.
///
/// `200 OK` is fine when the range covers the whole file, since both bodies
/// are then the same.
fn check_range_status(
    response: &Response,
    (start, end): (u64, u64),
    file_size: Option<u64>,
) -> Result<(), DownloadError> {
    let status = response.status();
    let is_whole_file = start == 0 && file_size == Some(end + 1);
    if status == StatusCode::PARTIAL_CONTENT || (status == StatusCode::OK && is_whole_file) {
        return Ok(());
    }
    Err(DownloadError::BadRange(format!(
        "server responded with {status} instead of the requested byte range for {}",
        response.url()
    )))
}

#[derive(Debug)]
struct Chunk {
    start_byte: u64,
    end_byte: u64,
    downloaded: u64,
}

impl Chunk {
    fn new(start_byte: u64, end_byte: u64) -> Self {
        Self {
            start_byte,
            end_byte,
            downloaded: 0,
        }
    }
}

pub struct Downloader {
    url: String,
    file_size: Option<u64>,
    chunks: Arc<Mutex<Vec<Chunk>>>, // this stores downloaded chunk size
    reporter: Arc<dyn ProgressReporter + Send + Sync>,
    config: Arc<DownloadConfig>,
    auth: Option<Arc<BasicAuth>>,
}

pub trait HeaderUtils {
    /// # `extract_filename`
    ///
    /// When response header provides content disposition or any other keys to
    /// provide file name or file type, we can extract it from here.
    ///
    /// We can also guess file name from the url and content-type too.
    fn extract_filename(&self) -> Result<String, Box<dyn std::error::Error + Send + Sync>>;

    /// # `extract_file_size`
    ///
    /// When response header provides content-range, it is easy to extract the
    /// actual file size in bytes.
    ///
    /// example response: `Content-Range` `bytes 0-0/360996864`
    ///
    /// From the above response header, we can extract value in bytes
    ///
    /// It will help us downloading partial data with multiple threads.
    ///
    fn extract_file_size(&self) -> Result<u64, Box<dyn std::error::Error + Send + Sync>>;
}

/// Since HeaderMap is imported from Reqwest, we need to define trait and then
/// implement it to the HeaderMap struct.
impl HeaderUtils for HeaderMap {
    fn extract_filename(&self) -> Result<String, Box<dyn std::error::Error + Send + Sync>> {
        if let Some(disposition) = &self.get(CONTENT_DISPOSITION) {
            let value = disposition.to_str()?;
            if let Some(filename) = value
                .split("filename=")
                .nth(1)
                .and_then(|name| sanitize_filename(name.trim_matches('"')))
            {
                return Ok(filename);
            }
        }
        Err(Box::from("Unable to extract filename".to_owned()))
        // TODO: guess filename from content type
    }

    /// Returns the file size in bytes.
    ///
    /// If the content-length is is not found or not extracted, it just returns
    /// Error
    fn extract_file_size(&self) -> Result<u64, Box<dyn std::error::Error + Send + Sync>> {
        let &cr = &self
            .get(CONTENT_RANGE)
            .ok_or_else(|| Box::<dyn Error + Send + Sync>::from("Content_range not found"))?;
        let content_range =
            cr.to_str()?.split("/").last().ok_or_else(|| {
                Box::<dyn Error + Send + Sync>::from("Invalid Content_range_format")
            })?;
        Ok(content_range.parse()?)
    }
}

/// # Extract file name from Urls
/// This method is used when we do not have any headers passed for file name
/// For example: if content disposition is not provided, but there is a valid
/// filename in the request url
pub fn extract_filename_from_url(url: &str) -> Option<String> {
    if let Ok(parsed_url) = Url::parse(url)
        && let Some(segment) = parsed_url.path_segments().and_then(|mut s| s.next_back())
    {
        return sanitize_filename(segment);
    }

    None
}

/// Writes `data` into the shared `file` starting at byte `offset`.
async fn write_at(file: &Mutex<File>, offset: u64, data: &[u8]) -> Result<(), DownloadError> {
    if data.is_empty() {
        return Ok(());
    }
    let mut f = file.lock().await;
    f.seek(SeekFrom::Start(offset)).await?;
    f.write_all(data).await?;
    Ok(())
}

/// Splits `file_size` bytes into inclusive `(start, end)` byte ranges of at
/// most `chunk_size` bytes each, as used by the HTTP `Range` header. The
/// last range ends at `file_size - 1`, the last byte of the file.
///
/// A `chunk_size` of `0` is treated as `1`, so the split always terminates.
fn split_ranges(file_size: u64, chunk_size: u64) -> Vec<(u64, u64)> {
    let chunk_size = chunk_size.max(1);
    let mut ranges = Vec::new();
    let mut start = 0;
    while start < file_size {
        let end = min(start.saturating_add(chunk_size), file_size) - 1;
        ranges.push((start, end));
        start = end + 1;
    }
    ranges
}

/// Decides how a file of `size` bytes is split between `threads` workers.
fn chunk_layout(size: Option<u64>, threads: u64, max_chunk_size: u64) -> ChunkLayout {
    let Some(size) = size else {
        // a single stream of unknown length
        return ChunkLayout {
            chunks: 1,
            chunk_size: 0,
            workers: 1,
        };
    };
    let threads = threads.max(1);
    // Default to a per-thread slice, capped at `max_chunk_size` so large files
    // are split into more, retryable requests, or use the full file if it is
    // smaller than 1 MB (no threading benefit).
    let chunk_size = if size < _1MB {
        size
    } else {
        (size / threads).min(max_chunk_size).max(1)
    };
    let chunks = if size == 0 {
        0
    } else {
        size.div_ceil(chunk_size) as usize
    };
    ChunkLayout {
        chunks,
        chunk_size,
        workers: chunks.min(threads as usize),
    }
}

/// A response header as text, if it is present and readable.
fn header_text(headers: &HeaderMap, name: impl AsHeaderName) -> Option<String> {
    Some(headers.get(name)?.to_str().ok()?.to_owned())
}

/// Removes `user:pass@` from a url, so it can be shown and saved.
fn without_credentials(url: &str) -> String {
    match Url::parse(url) {
        Ok(mut parsed) if !parsed.username().is_empty() || parsed.password().is_some() => {
            let _ = parsed.set_username("");
            let _ = parsed.set_password(None);
            parsed.to_string()
        }
        _ => url.to_owned(),
    }
}

/// Reduces a filename suggested by the server (or derived from the url) to a
/// bare file name, so it can never point outside the download directory.
///
/// Anything up to the last `/`, `\` or `:` is dropped, which removes parent
/// directories (`../`), absolute paths (`/etc/x`, `C:\x`) and drive
/// prefixes (`C:x`) on every platform. Control characters are removed.
/// Returns `None` when nothing usable is left (empty, `.` or `..`).
fn sanitize_filename(name: &str) -> Option<String> {
    let base = name.rsplit(['/', '\\', ':']).next().unwrap_or_default();
    let base: String = base.chars().filter(|c| !c.is_control()).collect();
    let base = base.trim();

    match base {
        "" | "." | ".." => None,
        _ => Some(base.to_string()),
    }
}

impl Downloader {
    pub fn new<S: Into<String>>(url: S) -> Self {
        Self {
            url: url.into(),
            file_size: None,
            chunks: Arc::new(Mutex::new(Vec::new())),
            reporter: Arc::new(NoopReporter),
            config: Arc::new(DownloadConfig::new()),
            auth: None,
        }
    }

    pub fn with_config(mut self, config: DownloadConfig) -> Self {
        self.config = Arc::new(config);
        self
    }

    pub fn with_reporter<R: ProgressReporter + Send + Sync + 'static>(
        mut self,
        reporter: R,
    ) -> Self {
        self.reporter = Arc::new(reporter);
        self
    }

    /// Authenticates every request (the initial probe and each chunk) with
    /// HTTP Basic Authentication.
    ///
    /// Credentials embedded in the URL (`https://user:pass@host/file`) are
    /// also honored without calling this.
    pub fn with_basic_auth<U: Into<String>, P: Into<String>>(
        mut self,
        username: U,
        password: Option<P>,
    ) -> Self {
        // credentials given here replace any embedded in the url, like curl's
        // `-u`; otherwise reqwest would send both as two `Authorization`
        // headers
        self.url = without_credentials(&self.url);
        self.auth = Some(Arc::new(BasicAuth {
            username: username.into(),
            password: password.map(Into::into),
        }));
        self
    }

    /// Starts a GET request for the download url, with credentials attached
    /// when basic auth is configured.
    fn get_request(&self, client: &reqwest::Client) -> RequestBuilder {
        let builder = client.get(&self.url);
        match &self.auth {
            Some(auth) => builder.basic_auth(&auth.username, auth.password.as_ref()),
            None => builder,
        }
    }

    async fn get_chunk(
        &self,
        range: Option<(u64, u64)>,
        reporter: Arc<dyn ProgressReporter + Send + Sync>,
        file: Option<Arc<Mutex<File>>>,
        chunk_index: Option<usize>,
    ) -> Result<u64, DownloadError> {
        let client = reqwest::Client::new();
        let mut builder = self.get_request(&client);
        let total_bytes = match range {
            Some((start, end)) => {
                builder = builder.header(RANGE, &format!("bytes={start}-{end}"));
                end - start + 1
            }
            // unknown size: reporters show a spinner instead of a bar
            None => 0,
        };
        reporter.on_start(chunk_index.unwrap_or(0), total_bytes);
        let response = check_status(builder.send().await?)?;
        if let Some(range) = range {
            check_range_status(&response, range, self.file_size)?;
        }
        let mut stream = response.bytes_stream();
        let mut downloaded = 0u64;
        // a whole-file (unranged) download starts at the beginning
        let start = range.map_or(0, |(start, _)| start);
        // data received but not yet written; written out once it reaches
        // WRITE_BUFFER_SIZE, so memory stays bounded however large the chunk
        let mut pending = Vec::new();

        while let Some(chunk) = stream.next().await {
            let chunk = chunk?;
            pending.extend_from_slice(&chunk);
            downloaded += chunk.len() as u64;

            if pending.len() as u64 >= WRITE_BUFFER_SIZE {
                if let Some(file) = &file {
                    let offset = start + downloaded - pending.len() as u64;
                    write_at(file, offset, &pending).await?;
                }
                pending.clear();
            }

            reporter.on_progress(chunk_index.unwrap_or(0), downloaded);

            // Update chunk progress in shared state
            if let Some(idx) = chunk_index {
                let mut chunks = self.chunks.lock().await;
                if idx < chunks.len() {
                    chunks[idx].downloaded = downloaded;
                }
            }
        }

        // too little data leaves a gap in the file, too much overwrites the
        // next chunk
        if range.is_some() && downloaded != total_bytes {
            return Err(DownloadError::BadRange(format!(
                "server sent {downloaded} bytes instead of the requested {total_bytes}"
            )));
        }

        if let Some(file) = &file {
            let offset = start + downloaded - pending.len() as u64;
            write_at(file, offset, &pending).await?;
            // tokio's File writes in the background; flush so the data is on
            // disk before `download` returns
            file.lock().await.flush().await?;
        }

        reporter.on_finish(chunk_index.unwrap_or(0));

        Ok(downloaded)
    }

    /// Asks the server about the file without writing anything to disk.
    pub async fn probe(&self) -> Result<RemoteFile, BoxError> {
        let client = reqwest::Client::new();
        let response = self
            .get_request(&client)
            .header(RANGE, "bytes=0-0")
            .send()
            .await
            .map_err(DownloadError::from)?;
        let response = check_status(response)?;
        let headers = response.headers();
        let size = headers.extract_file_size().ok();

        Ok(RemoteFile {
            url: without_credentials(&self.url),
            suggested_name: headers
                .extract_filename()
                .ok()
                .or_else(|| extract_filename_from_url(&self.url)),
            size,
            accepts_ranges: response.status() == StatusCode::PARTIAL_CONTENT && size.is_some(),
            content_type: header_text(headers, CONTENT_TYPE),
            etag: header_text(headers, ETAG),
            last_modified: header_text(headers, LAST_MODIFIED),
        })
    }

    /// Downloads a probed file the way `plan` says.
    ///
    /// `remote` has to come from [`probe`](Self::probe) on this downloader.
    /// If the download fails, the partial file is deleted.
    pub async fn fetch(
        &mut self,
        remote: &RemoteFile,
        plan: DownloadPlan,
        _control: DownloadControl,
    ) -> Result<Summary, BoxError> {
        let overwrite = plan.on_existing == ExistingFile::Overwrite;
        if !overwrite && plan.dest.exists() {
            return Err(DownloadError::Exists(plan.dest).into());
        }

        self.file_size = remote.size;
        let layout = chunk_layout(remote.size, plan.threads.into(), plan.max_chunk_size);
        self.reporter.on_plan(remote, &layout);

        let mut options = OpenOptions::new();
        options.write(true);
        if overwrite {
            options.create(true).truncate(true);
        } else {
            // the file may have appeared since the check above
            options.create_new(true);
        }
        let file = options.open(&plan.dest).await.map_err(|err| {
            if err.kind() == std::io::ErrorKind::AlreadyExists {
                DownloadError::Exists(plan.dest.clone())
            } else {
                DownloadError::Io(err)
            }
        })?;

        // don't leave a truncated or zero-filled file behind when a request
        // fails partway, e.g. a chunk answered with 401 or 5xx
        match self.fetch_into(Arc::new(Mutex::new(file)), layout).await {
            Ok(bytes) => Ok(Summary {
                dest: plan.dest,
                bytes,
            }),
            Err(err) => {
                let _ = tokio::fs::remove_file(&plan.dest).await;
                Err(err)
            }
        }
    }

    /// Downloads the file into the provided directory, replacing an existing
    /// file of the same name. This is [`probe`](Self::probe) followed by
    /// [`fetch`](Self::fetch); use those to decide on the name, or on what
    /// happens to an existing file, after seeing the server's answer.
    ///
    /// # Arguments
    ///
    /// * `path`: directory to download into
    /// * `filename`: name of the file; defaults to the one the server or the
    ///   url suggests
    /// * `threads`: number of threads to use for downloading.
    ///   if you pass None, or Some(0), it will defaults to 8
    ///
    /// Note: If the download size is less than 1 MB, then it will completely
    /// ignore threads, and download it as a single thread. The same goes for
    /// a file of unknown size.
    pub async fn download(
        &mut self,
        path: &str,
        filename: Option<String>,
        threads: Option<u8>,
    ) -> Result<(), BoxError> {
        let remote = self.probe().await?;
        let filename = filename.unwrap_or_else(|| remote.file_name().to_owned());

        let mut plan = DownloadPlan::new(PathBuf::from(
            format!("{path}/{filename}").replace("//", "/"),
        ));
        plan.threads = threads.filter(|&count| count > 0).unwrap_or(8);
        plan.max_chunk_size = self.config.max_chunk_size;
        plan.on_existing = ExistingFile::Overwrite;

        self.fetch(&remote, plan, DownloadControl::new()).await?;
        Ok(())
    }

    /// Downloads the body into `file`: in parallel chunks when the size is
    /// known, as a single stream otherwise. Returns the number of bytes.
    async fn fetch_into(
        &mut self,
        file: Arc<Mutex<File>>,
        layout: ChunkLayout,
    ) -> Result<u64, BoxError> {
        // handle chunks with threads
        if let Some(file_size) = self.file_size {
            // allocate file's size if size is known
            // this helps seeking to the position and writing the chunk at that position
            file.lock().await.set_len(file_size).await?;

            // split chunks to download
            *self.chunks.lock().await = split_ranges(file_size, layout.chunk_size)
                .into_iter()
                .map(|(start, end)| Chunk::new(start, end))
                .collect();
            let num_chunks = layout.chunks;

            // Create tasks for concurrent downloading
            let mut workers = JoinSet::new();
            let chunks_clone = Arc::clone(&self.chunks);

            // Use a fixed-size worker pool and an atomic index so we don't spawn one task per chunk.
            // Each worker atomically pulls the next chunk index and processes it, which creates
            // queue-like behavior while keeping the number of concurrent tasks limited to `threads`.
            let index = Arc::new(AtomicUsize::new(0));

            for _ in 0..layout.workers {
                let chunks = Arc::clone(&chunks_clone);
                let file_clone = Arc::clone(&file);
                let url = self.url.clone();
                let index_clone = Arc::clone(&index);
                let reporter_clone = Arc::clone(&self.reporter);
                let config = Arc::clone(&self.config);
                let auth = self.auth.clone();

                workers.spawn(async move {
                    let mut worker_total: u64 = 0;
                    loop {
                        // fetch next chunk index
                        let i = index_clone.fetch_add(1, Ordering::SeqCst);
                        if i >= num_chunks {
                            break;
                        }

                        // Get chunk info
                        let (start, end) = {
                            let chunks_guard = chunks.lock().await;
                            (chunks_guard[i].start_byte, chunks_guard[i].end_byte)
                        };

                        // Create a downloader instance for this chunk
                        let downloader = Downloader {
                            url: url.clone(),
                            file_size: Some(file_size),
                            chunks: Arc::clone(&chunks),
                            reporter: Arc::clone(&reporter_clone),
                            config: Arc::clone(&config),
                            auth: auth.clone(),
                        };

                        // Download the chunk and accumulate the bytes downloaded by this worker
                        let downloaded = downloader
                            .get_chunk(
                                Some((start, end)),
                                Arc::clone(&reporter_clone),
                                Some(Arc::clone(&file_clone)),
                                Some(i),
                            )
                            .await?;
                        worker_total += downloaded;
                    }

                    Ok::<u64, DownloadError>(worker_total)
                });
            }

            // Wait for all downloads to complete
            let mut total_downloaded: u64 = 0;
            while let Some(result) = workers.join_next().await {
                let result = match result {
                    Ok(result) => result.map_err(BoxError::from),
                    Err(err) => Err(format!("Task join error: {err}").into()),
                };
                match result {
                    Ok(downloaded) => total_downloaded += downloaded,
                    Err(err) => {
                        // the download can't succeed anymore, so stop the
                        // other workers, and wait until none of them uses the
                        // file, which the caller deletes
                        workers.shutdown().await;
                        return Err(err);
                    }
                }
            }

            Ok(total_downloaded)
        } else {
            // continue without threads when the file size is unknown
            let reporter = Arc::clone(&self.reporter);
            Ok(self.get_chunk(None, reporter, Some(file), None).await?)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use reqwest::header::HeaderMap;

    /// `(chunks, chunk_size, workers)` for a file of `size` bytes.
    fn layout(size: Option<u64>, threads: u64, max_chunk_size: u64) -> (usize, u64, usize) {
        let layout = chunk_layout(size, threads, max_chunk_size);
        (layout.chunks, layout.chunk_size, layout.workers)
    }

    #[test]
    fn test_chunk_layout() {
        const MAX: u64 = 10 * _1MB;

        // capped at the maximum chunk size
        assert_eq!(layout(Some(381_671_928), 4, MAX), (37, MAX, 4));
        // one slice per thread, plus one for the remainder
        assert_eq!(layout(Some(8 * _1MB), 4, MAX), (4, 2 * _1MB, 4));
        assert_eq!(layout(Some(8 * _1MB + 1), 4, MAX), (5, 2 * _1MB, 4));
        // too small to split, empty, and unknown
        assert_eq!(layout(Some(1000), 4, MAX), (1, 1000, 1));
        assert_eq!(layout(Some(0), 4, MAX), (0, 0, 0));
        assert_eq!(layout(None, 4, MAX), (1, 0, 1));
        // values that would divide by zero
        assert_eq!(layout(Some(2 * _1MB), 0, MAX), (1, 2 * _1MB, 1));
        assert_eq!(layout(Some(_1MB), 4, 0), (_1MB as usize, 1, 4));
    }

    #[test]
    fn test_chunk_layout_matches_the_ranges() {
        for size in [0, 1, _1MB - 1, _1MB, 3 * _1MB + 1, 381_671_928] {
            let layout = chunk_layout(Some(size), 7, 256 * 1024);
            assert_eq!(
                split_ranges(size, layout.chunk_size).len(),
                layout.chunks,
                "size: {size}"
            );
        }
    }

    #[test]
    fn test_without_credentials() {
        assert_eq!(
            without_credentials("https://alice:s3cret@example.com/a?b=c"),
            "https://example.com/a?b=c"
        );
        // anything else is left exactly as it was
        assert_eq!(
            without_credentials("https://example.com"),
            "https://example.com"
        );
        assert_eq!(without_credentials("not a url"), "not a url");
    }

    #[test]
    fn test_extract_filename_from_url() {
        let url = "https://example.com/path/to/file.txt";
        assert_eq!(extract_filename_from_url(url), Some("file.txt".to_string()));
        let url2 = "https://example.com/path/to/";
        assert_eq!(extract_filename_from_url(url2), None);
    }

    #[test]
    fn test_header_extract_filename() {
        let mut headers = HeaderMap::new();
        headers.insert(
            reqwest::header::CONTENT_DISPOSITION,
            "attachment; filename=\"myfile.bin\"".parse().unwrap(),
        );
        let name = headers.extract_filename().unwrap();
        assert_eq!(name, "myfile.bin");
    }

    #[test]
    fn test_header_extract_file_size() {
        let mut headers = HeaderMap::new();
        headers.insert(
            reqwest::header::CONTENT_RANGE,
            "bytes 0-0/12345".parse().unwrap(),
        );
        let size = headers.extract_file_size().unwrap();
        assert_eq!(size, 12345u64);
    }

    #[test]
    fn test_split_ranges_covers_every_byte_exactly_once() {
        assert_eq!(split_ranges(10, 4), vec![(0, 3), (4, 7), (8, 9)]);
        assert_eq!(split_ranges(8, 4), vec![(0, 3), (4, 7)]);
        assert_eq!(split_ranges(5, 10), vec![(0, 4)]);
        assert_eq!(split_ranges(1, 1), vec![(0, 0)]);
        assert!(split_ranges(0, 4).is_empty());
    }

    #[test]
    fn test_split_ranges_last_range_ends_at_last_byte() {
        let ranges = split_ranges(25_000_000, 3_125_000);
        assert_eq!(ranges.len(), 8);
        assert_eq!(ranges.last(), Some(&(21_875_000, 24_999_999)));
        let total: u64 = ranges.iter().map(|(s, e)| e - s + 1).sum();
        assert_eq!(total, 25_000_000);
    }

    #[test]
    fn test_split_ranges_zero_chunk_size_terminates() {
        assert_eq!(split_ranges(3, 0), vec![(0, 0), (1, 1), (2, 2)]);
    }

    #[test]
    fn test_sanitize_filename_keeps_plain_names() {
        assert_eq!(sanitize_filename("file.bin"), Some("file.bin".to_string()));
        assert_eq!(sanitize_filename(".hidden"), Some(".hidden".to_string()));
        assert_eq!(
            sanitize_filename("my report.pdf"),
            Some("my report.pdf".to_string())
        );
    }

    #[test]
    fn test_sanitize_filename_strips_directories() {
        for name in [
            "../escaped.txt",
            "../../escaped.txt",
            "/etc/escaped.txt",
            "dir/sub/escaped.txt",
            "..\\..\\escaped.txt",
            "C:\\Windows\\escaped.txt",
            "C:escaped.txt",
            "\\\\server\\share\\escaped.txt",
        ] {
            assert_eq!(
                sanitize_filename(name),
                Some("escaped.txt".to_string()),
                "input: {name:?}"
            );
        }
    }

    #[test]
    fn test_sanitize_filename_rejects_unusable_names() {
        for name in ["", " ", ".", "..", "../", "/", "dir/..", "..\\", "\n"] {
            assert_eq!(sanitize_filename(name), None, "input: {name:?}");
        }
    }

    #[test]
    fn test_sanitize_filename_removes_control_characters() {
        assert_eq!(
            sanitize_filename("fi\0le\r\n.bin"),
            Some("file.bin".to_string())
        );
    }

    #[test]
    fn test_header_extract_filename_rejects_path_traversal() {
        let mut headers = HeaderMap::new();
        headers.insert(
            reqwest::header::CONTENT_DISPOSITION,
            "attachment; filename=\"../../escaped.txt\""
                .parse()
                .unwrap(),
        );
        assert_eq!(headers.extract_filename().unwrap(), "escaped.txt");

        // nothing usable left: falls through to the url-based name
        headers.insert(
            reqwest::header::CONTENT_DISPOSITION,
            "attachment; filename=\"..\"".parse().unwrap(),
        );
        assert!(headers.extract_filename().is_err());
    }

    #[test]
    fn test_extract_filename_from_url_never_escapes() {
        // `..` segments are normalized away by url parsing; encoded slashes
        // stay part of a single, literal file name
        assert_eq!(
            extract_filename_from_url("https://example.com/a/../file.txt"),
            Some("file.txt".to_string())
        );
        assert_eq!(
            extract_filename_from_url("https://example.com/..%2Fescaped.txt"),
            Some("..%2Fescaped.txt".to_string())
        );
    }

    #[test]
    fn test_downloader_new_and_defaults() {
        let d = Downloader::new("https://example.com/file");
        assert_eq!(d.url, "https://example.com/file");
        assert!(d.file_size.is_none());
    }

    #[test]
    fn test_custom_download_config() {
        let config = DownloadConfig::new().set_max_chunk_size(5 * 1024 * 1024);
        assert_eq!(config.max_chunk_size, (5 * 1024 * 1024));
    }

    #[test]
    fn test_default_download_config() {
        let config = DownloadConfig::new();
        assert_eq!(config.max_chunk_size, (10 * 1024 * 1024));
    }
}
