//! End-to-end tests for the calls a `ProgressReporter` receives, against a
//! minimal in-process HTTP server.

use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use furl_core::{DownloadConfig, Downloader, ProgressReporter};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

/// Records every `on_start` and `on_finish` call.
#[derive(Clone, Default)]
struct Recorder {
    starts: Arc<Mutex<Vec<(usize, u64)>>>,
    finishes: Arc<Mutex<Vec<usize>>>,
}

impl ProgressReporter for Recorder {
    fn on_start(&self, chunk_index: usize, total_bytes: u64) {
        self.starts.lock().unwrap().push((chunk_index, total_bytes));
    }
    fn on_progress(&self, _chunk_index: usize, _bytes_downloaded: u64) {}
    fn on_finish(&self, chunk_index: usize) {
        self.finishes.lock().unwrap().push(chunk_index);
    }
}

/// Serves `body`. With `ranges`, it answers `Range` requests with `206` and
/// a `Content-Range` header; without, it always sends the whole body with
/// `200`, so the client can't learn the size up front.
async fn spawn_server(body: Vec<u8>, ranges: bool) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let body = Arc::new(body);

    tokio::spawn(async move {
        loop {
            let (mut socket, _) = listener.accept().await.unwrap();
            let body = Arc::clone(&body);
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut byte = [0u8; 1];
                while !buf.ends_with(b"\r\n\r\n") {
                    if socket.read(&mut byte).await.unwrap() == 0 {
                        break;
                    }
                    buf.push(byte[0]);
                }
                let request = String::from_utf8_lossy(&buf);

                let range = request
                    .lines()
                    .find_map(|line| {
                        let (key, value) = line.split_once(':')?;
                        key.eq_ignore_ascii_case("range").then_some(value)
                    })
                    .filter(|_| ranges)
                    .and_then(|range| {
                        let range = range.trim().strip_prefix("bytes=")?;
                        let (start, end) = range.split_once('-')?;
                        let start: usize = start.parse().ok()?;
                        let end: usize = end.parse().ok()?;
                        Some((start, end.min(body.len() - 1)))
                    });

                let (status, extra, payload) = match range {
                    Some((start, end)) => (
                        "206 Partial Content",
                        format!("Content-Range: bytes {start}-{end}/{}\r\n", body.len()),
                        &body[start..=end],
                    ),
                    None => ("200 OK", String::new(), &body[..]),
                };
                let head = format!(
                    "HTTP/1.1 {status}\r\n{extra}Content-Length: {}\r\nConnection: close\r\n\r\n",
                    payload.len()
                );
                socket.write_all(head.as_bytes()).await.unwrap();
                socket.write_all(payload).await.unwrap();
            });
        }
    });

    format!("http://{addr}")
}

fn test_body(len: usize) -> Vec<u8> {
    (0..len).map(|i| (i * 31 % 251) as u8).collect()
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
        "furl-progress-test-{}-{nanos}-{n}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// Downloads `body` from a fresh server, asserts the saved file matches, and
/// returns what the reporter saw.
async fn download(body: &[u8], ranges: bool) -> Recorder {
    let base = spawn_server(body.to_vec(), ranges).await;
    let recorder = Recorder::default();
    let dir = temp_dir();

    Downloader::new(format!("{base}/file.bin"))
        .with_config(DownloadConfig::default().set_max_chunk_size(256 * 1024))
        .with_reporter(recorder.clone())
        .download(dir.to_str().unwrap(), None, Some(4))
        .await
        .unwrap();

    assert_eq!(std::fs::read(dir.join("file.bin")).unwrap(), body);
    std::fs::remove_dir_all(&dir).unwrap();
    recorder
}

#[tokio::test]
async fn unknown_size_download_reports_a_start_with_zero_total() {
    let recorder = download(&test_body(10 * 1024), false).await;

    assert_eq!(*recorder.starts.lock().unwrap(), vec![(0, 0)]);
    assert_eq!(*recorder.finishes.lock().unwrap(), vec![0]);
}

#[tokio::test]
async fn chunk_totals_add_up_to_the_file_size() {
    // 3 MB + 1 byte with a 256 KB chunk cap -> 13 chunks, the last 1 byte
    let len = 3 * 1024 * 1024 + 1;
    let recorder = download(&test_body(len), true).await;

    let mut starts = recorder.starts.lock().unwrap().clone();
    starts.sort();
    assert_eq!(starts.len(), 13);
    assert_eq!(starts.last(), Some(&(12, 1)));
    let total: u64 = starts.iter().map(|(_, total)| total).sum();
    assert_eq!(total, len as u64);
}
