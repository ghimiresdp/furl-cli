//! # `furl-cli`
//!
//! A fast, multithreaded CLI downloader built in Rust.
//!
//! ## Usage
//!
//! ```bash
//! furl [URL]
//! ```
//!

use clap::Parser;
use furl_cli::config::{self, load_config};
use furl_cli::{Dashboard, FurlCliArgs, FurlCommand};
use furl_core::{DownloadConfig, DownloadControl, DownloadPlan, Downloader, ExistingFile, Summary};
use indicatif::HumanBytes;
use regex::Regex;
use std::process::exit;

use std::error::Error;
use std::path::PathBuf;

#[tokio::main]
async fn main() {
    let args = FurlCliArgs::parse();

    if let Some(FurlCommand::Config { key, value, reset }) = args.command {
        config::handle(key, value, reset);
        return;
    }

    let Some(url) = args.download.url else {
        eprintln!("Error: a URL is required");
        exit(1);
    };

    // config file values, overridden by any CLI args the user passed
    let mut config = load_config();
    if let Some(out) = args.download.out {
        config = config.set_download_dir(PathBuf::from(out));
    }
    if let Some(threads) = args.download.threads {
        config = config.set_threads(threads);
    }
    if let Some(chunksize) = args.download.chunksize {
        config = config.set_max_chunk_size(chunksize);
    }

    let filename = args.download.filename;

    if !config.download_dir.exists() {
        println!("The destination path does not exist");
        exit(1);
    }

    // TODO: add extensive url pattern matcher
    let re = Regex::new(r"https?://[^\s/$.?#].[^\s]*").unwrap();
    if re.captures(&url).is_some() {
        let dashboard = Dashboard::new(args.download.compact);
        let mut downloader = Downloader::new(&url).with_reporter(dashboard.clone());
        // warn for `-u` and for credentials embedded in the url alike; parsing
        // also makes the scheme check case-insensitive (`HTTP://`)
        let parsed_url = reqwest::Url::parse(&url).ok();
        let url_has_credentials = parsed_url
            .as_ref()
            .is_some_and(|u| !u.username().is_empty() || u.password().is_some());
        if parsed_url.as_ref().is_some_and(|u| u.scheme() == "http")
            && (args.download.user.is_some() || url_has_credentials)
        {
            eprintln!(
                "Warning: sending credentials over plain HTTP; they can be read by anyone on the network"
            );
        }
        if let Some(auth) = args.download.user {
            let password = match auth.password {
                Some(password) => password,
                None => rpassword::prompt_password(format!("Password for '{}': ", auth.username))
                    .unwrap_or_else(|err| {
                        eprintln!("Error: could not read password: {err}");
                        exit(1);
                    }),
            };
            downloader = downloader.with_basic_auth(auth.username, Some(password));
        }
        let result = download(&mut downloader, &config, filename).await;
        dashboard.close();
        match result {
            Ok(summary) => println!(
                "Download completed! Total size: {}",
                HumanBytes(summary.bytes)
            ),
            Err(err) => {
                eprintln!("Error: {err}");
                exit(1);
            }
        }
        return;
    }
    eprintln!("Error: invalid URL '{url}'");
    exit(1);
}

/// Probes the server, tells the user what it found, and downloads the file.
async fn download(
    downloader: &mut Downloader,
    config: &DownloadConfig,
    filename: Option<String>,
) -> Result<Summary, Box<dyn Error + Send + Sync>> {
    let remote = downloader.probe().await?;
    let filename = filename.unwrap_or_else(|| remote.file_name().to_owned());
    println!("Downloading \"{filename}\"");
    match remote.size {
        Some(size) => println!("file size: {}", HumanBytes(size)),
        None => println!("Unable to determine the file size. skipping threads"),
    }

    // not `join`, which would leave the directory for a name like `/x`
    let dest = format!("{}/{filename}", config.download_dir.display());
    let mut plan = DownloadPlan::new(dest);
    plan.threads = config.threads;
    plan.max_chunk_size = config.max_chunk_size;
    plan.on_existing = ExistingFile::Overwrite;
    downloader
        .fetch(&remote, plan, DownloadControl::new())
        .await
}
