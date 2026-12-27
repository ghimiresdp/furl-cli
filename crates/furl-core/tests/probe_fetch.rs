//! End-to-end tests for `probe` followed by `fetch`, against a minimal
//! in-process HTTP server.

use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use furl_core::{
    ChunkLayout, DownloadControl, DownloadError, DownloadPlan, Downloader, ExistingFile,
    ProgressReporter, RemoteFile,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

const BODY_LEN: usize = 3 * 1024 * 1024 + 1;

fn test_body() -> Vec<u8> {
    (0..BODY_LEN).map(|i| (i * 31 % 251) as u8).collect()
}

/// Serves `test_body()` with range support at every path except `/missing`,
/// which is a `404`.
async fn spawn_server() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let body = Arc::new(test_body());

    tokio::spawn(async move {
        loop {
            let (mut socket, _) = listener.accept().await.unwrap();
            let body = Arc::clone(&body);
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut byte = [0u8; 1];
                while !buf.ends_with(b"\r\n\r\n") {
                    if socket.read(&mut byte).await.unwrap() == 0 {
                        return;
                    }
                    buf.push(byte[0]);
                }
                let request = String::from_utf8_lossy(&buf).to_ascii_lowercase();
                if request.starts_with("get /missing") {
                    let head =
                        "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                    socket.write_all(head.as_bytes()).await.unwrap();
                    return;
                }

                let range = request
                    .lines()
                    .find_map(|line| line.strip_prefix("range: bytes="))
                    .unwrap();
                let (start, end) = range.split_once('-').unwrap();
                let start: usize = start.parse().unwrap();
                let end = end.parse::<usize>().unwrap().min(body.len() - 1);
                let payload = &body[start..=end];
                let head = format!(
                    "HTTP/1.1 206 Partial Content\r\n\
                     Content-Range: bytes {start}-{end}/{}\r\n\
                     Content-Length: {}\r\n\
                     Content-Type: application/x-test\r\n\
                     Content-Disposition: attachment; filename=\"named.bin\"\r\n\
                     ETag: \"v1\"\r\n\
                     Last-Modified: Tue, 10 Nov 2026 10:00:00 GMT\r\n\
                     Connection: close\r\n\r\n",
                    body.len(),
                    payload.len()
                );
                socket.write_all(head.as_bytes()).await.unwrap();
                socket.write_all(payload).await.unwrap();
            });
        }
    });

    format!("http://{addr}")
}

/// A fresh temp directory, unique per call so parallel tests never collide.
fn temp_dir() -> PathBuf {
    static COUNTER: AtomicUsize = AtomicUsize::new(0);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "furl-probe-fetch-test-{}-{nanos}-{n}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[tokio::test]
async fn probe_describes_the_file() {
    let base = spawn_server().await;
    let with_credentials = base.replace("http://", "http://alice:s3cret@");
    let remote = Downloader::new(format!("{with_credentials}/file.bin"))
        .probe()
        .await
        .unwrap();

    assert_eq!(remote.url, format!("{base}/file.bin"));
    assert_eq!(remote.file_name(), "named.bin");
    assert_eq!(remote.size, Some(BODY_LEN as u64));
    assert!(remote.accepts_ranges);
    assert_eq!(remote.content_type.as_deref(), Some("application/x-test"));
    assert_eq!(remote.etag.as_deref(), Some("\"v1\""));
    assert_eq!(
        remote.last_modified.as_deref(),
        Some("Tue, 10 Nov 2026 10:00:00 GMT")
    );
}

#[tokio::test]
async fn http_errors_can_be_told_apart() {
    let base = spawn_server().await;
    let err = Downloader::new(format!("{base}/missing"))
        .probe()
        .await
        .unwrap_err();

    assert!(
        matches!(
            err.downcast_ref(),
            Some(DownloadError::Status { code: 404, .. })
        ),
        "unexpected error: {err:?}"
    );
    assert!(err.to_string().contains("404 Not Found"), "{err}");
}

/// Records whether the destination existed at the time of `on_plan`.
#[derive(Clone)]
struct PlanRecorder {
    dest: PathBuf,
    plans: Arc<Mutex<Vec<(ChunkLayout, bool)>>>,
}

impl ProgressReporter for PlanRecorder {
    fn on_plan(&self, _remote: &RemoteFile, layout: &ChunkLayout) {
        self.plans
            .lock()
            .unwrap()
            .push((*layout, self.dest.exists()));
    }
    fn on_start(&self, _chunk_index: usize, _total_bytes: u64) {
        assert_eq!(self.plans.lock().unwrap().len(), 1, "on_plan comes first");
    }
    fn on_progress(&self, _chunk_index: usize, _bytes_downloaded: u64) {}
    fn on_finish(&self, _chunk_index: usize) {}
}

#[tokio::test]
async fn fetch_follows_the_plan() {
    let base = spawn_server().await;
    let dir = temp_dir();
    let dest = dir.join("chosen.bin");
    let recorder = PlanRecorder {
        dest: dest.clone(),
        plans: Arc::default(),
    };
    let mut downloader =
        Downloader::new(format!("{base}/file.bin")).with_reporter(recorder.clone());
    let remote = downloader.probe().await.unwrap();

    let mut plan = DownloadPlan::new(&dest);
    plan.threads = 3;
    plan.max_chunk_size = 256 * 1024;
    let summary = downloader
        .fetch(&remote, plan, DownloadControl::new())
        .await
        .unwrap();

    assert_eq!(summary.dest, dest);
    assert_eq!(summary.bytes, BODY_LEN as u64);
    assert_eq!(std::fs::read(&dest).unwrap(), test_body());

    let plans = recorder.plans.lock().unwrap();
    assert_eq!(plans.len(), 1);
    let (layout, file_existed) = plans[0];
    assert_eq!(
        (layout.chunks, layout.chunk_size, layout.workers),
        (13, 256 * 1024, 3)
    );
    assert!(!file_existed, "on_plan must run before the file is created");
    std::fs::remove_dir_all(&dir).unwrap();
}

#[tokio::test]
async fn an_existing_file_is_only_replaced_when_the_plan_says_so() {
    let base = spawn_server().await;
    let dir = temp_dir();
    let dest = dir.join("file.bin");
    std::fs::write(&dest, "precious").unwrap();
    let mut downloader = Downloader::new(format!("{base}/file.bin"));
    let remote = downloader.probe().await.unwrap();

    let err = downloader
        .fetch(&remote, DownloadPlan::new(&dest), DownloadControl::new())
        .await
        .unwrap_err();
    assert!(
        matches!(err.downcast_ref(), Some(DownloadError::Exists(path)) if *path == dest),
        "unexpected error: {err:?}"
    );
    assert_eq!(std::fs::read(&dest).unwrap(), b"precious");

    // the same downloader can be used again
    for _ in 0..2 {
        let mut plan = DownloadPlan::new(&dest);
        plan.on_existing = ExistingFile::Overwrite;
        downloader
            .fetch(&remote, plan, DownloadControl::new())
            .await
            .unwrap();
        assert_eq!(std::fs::read(&dest).unwrap(), test_body());
    }
    std::fs::remove_dir_all(&dir).unwrap();
}
