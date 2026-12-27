//! End-to-end tests for the `furl` binary's exit code and error output.

use std::process::{Command, Output};

/// Runs `furl` with a throwaway home, so it never touches the user's config.
fn furl(name: &str, args: &[&str]) -> Output {
    let home = std::env::temp_dir().join(format!("furl-exit-test-{}-{name}", std::process::id()));
    std::fs::create_dir_all(&home).unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_furl"))
        .args(args)
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .output()
        .unwrap();
    std::fs::remove_dir_all(&home).unwrap();
    output
}

#[test]
fn invalid_url_fails_and_prints_to_stderr() {
    for (name, url) in [("text", "notaurl"), ("empty", "")] {
        let output = furl(name, &[url]);

        assert_eq!(output.status.code(), Some(1), "url: {url:?}");
        assert_eq!(
            String::from_utf8_lossy(&output.stderr),
            format!("Error: invalid URL '{url}'\n")
        );
        assert!(output.stdout.is_empty(), "url: {url:?}");
    }
}
