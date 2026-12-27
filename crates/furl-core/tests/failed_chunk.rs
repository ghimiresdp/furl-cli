//! End-to-end test that one failed chunk stops the whole download, against a
//! minimal in-process HTTP server.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use furl_core::{DownloadConfig, Downloader};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

const SIZE: usize = 2 * 1024 * 1024;
const THREADS: usize = 4;

/// Reads a request head and returns the requested `(start, end)` byte range.
async fn read_range(socket: &mut TcpStream) -> (usize, usize) {
    let mut buf = Vec::new();
    let mut byte = [0u8; 1];
    while !buf.ends_with(b"\r\n\r\n") {
        if socket.read(&mut byte).await.unwrap() == 0 {
            break;
        }
        buf.push(byte[0]);
    }
    let request = String::from_utf8_lossy(&buf).to_ascii_lowercase();
    let range = request
        .lines()
        .find_map(|line| line.strip_prefix("range: bytes="))
        .expect("every request must ask for a range");
    let (start, end) = range.split_once('-').unwrap();
    (start.parse().unwrap(), end.parse().unwrap())
}

/// Answers the probe, rejects the first chunk with `403`, and never answers
/// any other chunk. Returns the url and the number of chunk requests.
async fn spawn_server() -> (String, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let requests = Arc::new(AtomicUsize::new(0));

    let server_requests = Arc::clone(&requests);
    tokio::spawn(async move {
        loop {
            let (mut socket, _) = listener.accept().await.unwrap();
            let requests = Arc::clone(&server_requests);
            tokio::spawn(async move {
                let response = match read_range(&mut socket).await {
                    (0, 0) => format!(
                        "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 0-0/{SIZE}\r\n\
                         Content-Length: 1\r\nConnection: close\r\n\r\nx"
                    ),
                    (start, _) => {
                        requests.fetch_add(1, Ordering::SeqCst);
                        if start != 0 {
                            std::future::pending::<()>().await;
                        }
                        "HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\n\
                         Connection: close\r\n\r\n"
                            .to_string()
                    }
                };
                socket.write_all(response.as_bytes()).await.unwrap();
            });
        }
    });

    (format!("http://{addr}"), requests)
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
        "furl-failed-chunk-test-{}-{nanos}-{n}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[tokio::test]
async fn failed_chunk_stops_the_other_workers() {
    let (base, requests) = spawn_server().await;
    let dir = temp_dir();
    let mut downloader = Downloader::new(format!("{base}/file.bin"))
        .with_config(DownloadConfig::default().set_max_chunk_size(128 * 1024));

    // the other workers' requests hang, so this only returns if they are
    // stopped
    let result = tokio::time::timeout(
        Duration::from_secs(10),
        downloader.download(dir.to_str().unwrap(), None, Some(THREADS as u8)),
    )
    .await
    .expect("the download kept waiting for the other chunks");

    let err = result.unwrap_err().to_string();
    assert!(err.contains("403"), "unexpected error: {err}");
    // 16 chunks in total, but no worker got past its first one
    assert!(requests.load(Ordering::SeqCst) <= THREADS);
    assert!(
        !dir.join("file.bin").exists(),
        "partial file was left behind"
    );
    std::fs::remove_dir_all(&dir).unwrap();
}
