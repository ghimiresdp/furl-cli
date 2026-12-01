//! End-to-end tests for file names suggested by the server through
//! `Content-Disposition`, against a minimal in-process HTTP server.

use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use furl_core::Downloader;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

const BODY: &[u8] = b"hello";

/// Serves `BODY` with the given `Content-Disposition` header value.
async fn spawn_server(disposition: &'static str) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    tokio::spawn(async move {
        loop {
            let (mut socket, _) = listener.accept().await.unwrap();
            tokio::spawn(async move {
                // read the request head; its content doesn't matter here
                let mut buf = Vec::new();
                let mut byte = [0u8; 1];
                while !buf.ends_with(b"\r\n\r\n") {
                    if socket.read(&mut byte).await.unwrap() == 0 {
                        break;
                    }
                    buf.push(byte[0]);
                }

                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Disposition: {disposition}\r\n\
                     Content-Length: {}\r\nConnection: close\r\n\r\n",
                    BODY.len()
                );
                socket.write_all(head.as_bytes()).await.unwrap();
                socket.write_all(BODY).await.unwrap();
            });
        }
    });

    format!("http://{addr}")
}

/// A fresh `<temp>/<unique>/out` directory; the parent is where an escaping
/// file would land.
fn temp_out_dir() -> PathBuf {
    static COUNTER: AtomicUsize = AtomicUsize::new(0);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir()
        .join(format!(
            "furl-filename-test-{}-{nanos}-{n}",
            std::process::id()
        ))
        .join("out");
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// Downloads `url` into a fresh directory without an explicit file name and
/// returns the output directory.
async fn download(url: String) -> PathBuf {
    let dir = temp_out_dir();
    Downloader::new(url)
        .download(dir.to_str().unwrap(), None, Some(1))
        .await
        .unwrap();
    dir
}

#[tokio::test]
async fn parent_directory_in_server_filename_stays_inside_output_dir() {
    let base = spawn_server("attachment; filename=\"../escaped.txt\"").await;

    let dir = download(format!("{base}/file")).await;

    assert_eq!(std::fs::read(dir.join("escaped.txt")).unwrap(), BODY);
    assert!(!dir.parent().unwrap().join("escaped.txt").exists());
    std::fs::remove_dir_all(dir.parent().unwrap()).unwrap();
}

#[tokio::test]
async fn absolute_server_filename_stays_inside_output_dir() {
    let base = spawn_server("attachment; filename=\"/tmp/furl-escaped.txt\"").await;

    let dir = download(format!("{base}/file")).await;

    assert_eq!(std::fs::read(dir.join("furl-escaped.txt")).unwrap(), BODY);
    std::fs::remove_dir_all(dir.parent().unwrap()).unwrap();
}

#[tokio::test]
async fn unusable_server_filename_falls_back_to_url_name() {
    let base = spawn_server("attachment; filename=\"..\"").await;

    let dir = download(format!("{base}/from-url.bin")).await;

    assert_eq!(std::fs::read(dir.join("from-url.bin")).unwrap(), BODY);
    std::fs::remove_dir_all(dir.parent().unwrap()).unwrap();
}
