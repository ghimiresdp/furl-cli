//! End-to-end tests for servers that answer the probe with a byte range but
//! don't send the requested range for a chunk, against a minimal in-process
//! HTTP server.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use furl_core::{DownloadConfig, Downloader};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

/// How the server answers chunk requests. The `bytes=0-0` probe always gets
/// a correct `206`.
#[derive(Clone, Copy)]
enum Chunks {
    /// `200 OK` with the whole body, ignoring the range
    WholeBody,
    /// `206 Partial Content`, but one byte short
    TooShort,
    /// `206 Partial Content`, but one byte too long
    TooLong,
}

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

async fn spawn_server(body: Vec<u8>, chunks: Chunks) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let body = Arc::new(body);

    tokio::spawn(async move {
        loop {
            let (mut socket, _) = listener.accept().await.unwrap();
            let body = Arc::clone(&body);
            tokio::spawn(async move {
                let (start, end) = read_range(&mut socket).await;
                let partial = "206 Partial Content";
                let (status, payload) = match chunks {
                    _ if (start, end) == (0, 0) => (partial, &body[..1]),
                    Chunks::WholeBody => ("200 OK", &body[..]),
                    Chunks::TooShort => (partial, &body[start..end]),
                    Chunks::TooLong => (partial, &body[start..(end + 2).min(body.len())]),
                };
                let head = format!(
                    "HTTP/1.1 {status}\r\nContent-Range: bytes {start}-{end}/{}\r\n\
                     Content-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len(),
                    payload.len()
                );
                // the client may hang up early once it rejects a response
                let _ = socket.write_all(head.as_bytes()).await;
                let _ = socket.write_all(payload).await;
            });
        }
    });

    format!("http://{addr}")
}

/// Deterministic, non-repeating-ish content so misplaced chunks are caught.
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
        "furl-range-test-{}-{nanos}-{n}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// Downloads `body` in chunks of at most 256 KB. Returns the error, if any,
/// and the saved file, if it exists.
async fn download(body: &[u8], chunks: Chunks) -> (Option<String>, Option<Vec<u8>>) {
    let base = spawn_server(body.to_vec(), chunks).await;
    let dir = temp_dir();
    let result = Downloader::new(format!("{base}/file.bin"))
        .with_config(DownloadConfig::default().set_max_chunk_size(256 * 1024))
        .download(dir.to_str().unwrap(), None, Some(4))
        .await;
    let saved = std::fs::read(dir.join("file.bin")).ok();
    std::fs::remove_dir_all(&dir).unwrap();
    (result.err().map(|err| err.to_string()), saved)
}

#[tokio::test]
async fn whole_body_instead_of_a_chunk_fails() {
    let (err, saved) = download(&test_body(2 * 1024 * 1024), Chunks::WholeBody).await;

    let err = err.expect("a corrupt download must not succeed");
    assert!(err.contains("200 OK"), "unexpected error: {err}");
    assert!(saved.is_none(), "corrupt file was left behind");
}

#[tokio::test]
async fn whole_body_is_accepted_when_the_file_is_a_single_chunk() {
    let body = test_body(10 * 1024);
    let (err, saved) = download(&body, Chunks::WholeBody).await;

    assert_eq!(err, None);
    assert_eq!(saved.as_deref(), Some(&body[..]));
}

#[tokio::test]
async fn chunk_of_the_wrong_length_fails() {
    for chunks in [Chunks::TooShort, Chunks::TooLong] {
        let (err, saved) = download(&test_body(2 * 1024 * 1024), chunks).await;

        let err = err.expect("a corrupt download must not succeed");
        assert!(err.contains("instead of"), "unexpected error: {err}");
        assert!(saved.is_none(), "corrupt file was left behind");
    }
}
