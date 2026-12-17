#![warn(
    clippy::pedantic,
    clippy::nursery,
    clippy::cargo,
    clippy::cognitive_complexity,
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::exit,
    clippy::dbg_macro,
    clippy::todo,
    clippy::unimplemented,
    clippy::unreachable,
    clippy::undocumented_unsafe_blocks,
    clippy::as_conversions
)]
#![allow(
    // Transitive duplicate versions are outside our control.
    clippy::multiple_crate_versions,
    // Error behaviour is documented at module level, not via per-fn
    // `# Errors` sections; the public surface is consumed internally.
    clippy::missing_errors_doc,
    clippy::missing_panics_doc,
    // Function length is governed by cognitive-complexity, not lines.
    clippy::too_many_lines,
    // Licence/keyword metadata is a maintainer decision, not a lint.
    clippy::cargo_common_metadata,
)]
#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        clippy::indexing_slicing,
        clippy::unreachable,
        clippy::disallowed_methods,
        clippy::future_not_send,
        clippy::assert_is_empty,
    )
)]

use std::path::Path;
use std::process::{Command, Output};
use std::time::{SystemTime, UNIX_EPOCH};

fn auth_status(
    current_dir: &Path,
    config_path: &Path,
    dotenv_path: Option<&Path>,
    inherited_host: Option<&str>,
) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_gitlab-runner-tui"));
    command
        .current_dir(current_dir)
        .arg("--config")
        .arg(config_path)
        .env("GITLAB_TOKEN", "test-process-token")
        .env_remove("GITLAB_HOST");

    if let Some(dotenv_path) = dotenv_path {
        command.arg("--dotenv").arg(dotenv_path);
    }
    if let Some(inherited_host) = inherited_host {
        command.env("GITLAB_HOST", inherited_host);
    }

    command
        .args(["auth", "status"])
        .output()
        .expect("failed to execute gitlab-runner-tui")
}

#[test]
fn test_help_output_does_not_leak_token() {
    let output = Command::new(env!("CARGO_BIN_EXE_gitlab-runner-tui"))
        .arg("--help")
        .env("GITLAB_TOKEN", "sensitive-token-value")
        .output()
        .expect("failed to execute process");

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "help failed: {stderr}");
    assert!(
        stdout.contains("Usage:"),
        "expected application help: {stdout}"
    );

    // Check that the token is NOT present in the output
    assert!(
        !stdout.contains("sensitive-token-value") && !stderr.contains("sensitive-token-value"),
        "GITLAB_TOKEN leaked in --help output!"
    );

    // The unsafe argv token option has been removed entirely.
    assert!(
        !stdout.contains("--token") && !stdout.contains("[env: GITLAB_TOKEN]"),
        "help must not advertise a token argument or echo credential state"
    );
}

#[test]
fn dotenv_is_explicit_and_preserves_existing_environment_values() {
    let suffix = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let directory = std::env::temp_dir().join(format!("gitlab-runner-tui-dotenv-{suffix}"));
    let dotenv_path = directory.join(".env");
    let config_path = directory.join("config.toml");
    let dotenv_host = format!("https://dotenv-{suffix}.example.test");
    let inherited_host = format!("https://process-{suffix}.example.test");

    std::fs::create_dir(&directory).unwrap();
    std::fs::write(&dotenv_path, format!("GITLAB_HOST={dotenv_host}\n")).unwrap();

    let unselected = auth_status(&directory, &config_path, None, None);
    assert!(unselected.status.success());
    assert!(String::from_utf8_lossy(&unselected.stdout).contains("GitLab host: https://gitlab.com"));

    let selected = auth_status(&directory, &config_path, Some(&dotenv_path), None);
    assert!(selected.status.success());
    assert!(
        String::from_utf8_lossy(&selected.stdout).contains(&format!("GitLab host: {dotenv_host}"))
    );

    let inherited = auth_status(
        &directory,
        &config_path,
        Some(&dotenv_path),
        Some(&inherited_host),
    );
    assert!(inherited.status.success());
    assert!(String::from_utf8_lossy(&inherited.stdout)
        .contains(&format!("GitLab host: {inherited_host}")));

    std::fs::remove_dir_all(directory).unwrap();
}

#[cfg(unix)]
#[test]
fn default_glab_login_uses_the_configured_host_and_allows_an_override() {
    use std::os::unix::fs::PermissionsExt;

    let directory = std::env::temp_dir().join(format!(
        "gitlab-runner-tui-glab-{}",
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir(&directory).unwrap();
    let helper = directory.join("glab");
    std::fs::write(
        &helper,
        r#"#!/bin/sh
case "$*" in
  'config get host --global') printf '%s\n' 'glab-default.example.test:8443' ;;
  'auth git-credential get')
    IFS= read -r protocol
    IFS= read -r host
    printf '%s\n%s\n' "$protocol" "$host" > helper-input
    ;;
  *) exit 1 ;;
esac
"#,
    )
    .unwrap();
    std::fs::set_permissions(&helper, std::fs::Permissions::from_mode(0o700)).unwrap();
    let config = directory.join("config.toml");
    std::fs::write(&config, "").unwrap();
    let run_status = |host: Option<&str>| {
        let mut command = Command::new(env!("CARGO_BIN_EXE_gitlab-runner-tui"));
        command
            .current_dir(&directory)
            .env("PATH", &directory)
            .env_remove("GITLAB_TOKEN")
            .env_remove("GITLAB_HOST")
            .args(["auth", "status", "--config"])
            .arg(&config);
        if let Some(host) = host {
            command.arg("--host").arg(host);
        }
        command.output().unwrap()
    };
    let read_host = || std::fs::read_to_string(directory.join("helper-input")).unwrap();

    let default_status = run_status(None);
    assert!(!default_status.status.success());
    assert!(String::from_utf8_lossy(&default_status.stderr).contains("No usable glab credential"));
    assert_eq!(
        read_host(),
        "protocol=https\nhost=glab-default.example.test:8443\n"
    );
    let override_status = run_status(Some("https://override.example.test"));
    assert!(!override_status.status.success());
    assert_eq!(read_host(), "protocol=https\nhost=override.example.test\n");

    std::fs::remove_dir_all(directory).unwrap();
}
