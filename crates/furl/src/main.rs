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
use furl_cli::{FurlCliArgs, FurlCommand};
use furl_core::{Downloader, GraphicalProgressReporter};
use regex::Regex;
use std::process::exit;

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
        let out = config.download_dir.to_string_lossy().into_owned();
        let threads = config.threads;

        let mut downloader = Downloader::new(&url)
            .with_config(config)
            .with_reporter(GraphicalProgressReporter::new());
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
        match downloader.download(&out, filename, Some(threads)).await {
            Ok(()) => println!("Download Complete!"),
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
