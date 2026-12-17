use crate::client::normalize_host;
use anyhow::{Context, Result};
use std::{process::Stdio, time::Duration};

pub async fn glab_default_host() -> Result<String> {
    let output = tokio::time::timeout(
        Duration::from_secs(15),
        glab_command()
            .args(["config", "get", "host", "--global"])
            .output(),
    )
    .await
    .context("Timed out reading the default GitLab host from glab")?
    .context("Failed to start glab; install the GitLab CLI and run glab auth login")?;
    if !output.status.success() {
        anyhow::bail!(
            "Could not read the default host from glab; check glab config or supply --host"
        );
    }
    let host = std::str::from_utf8(&output.stdout)
        .context("glab returned an invalid default host")?
        .trim();
    let host = if host.is_empty() { "gitlab.com" } else { host };
    normalize_host(host, false)
}

fn glab_command() -> tokio::process::Command {
    let mut command = tokio::process::Command::new("glab");
    command
        .env_remove("GITLAB_TOKEN")
        .env_remove("GITLAB_ACCESS_TOKEN")
        .env_remove("OAUTH_TOKEN")
        .env_remove("CI_JOB_TOKEN")
        .env_remove("GLAB_ENABLE_CI_AUTOLOGIN")
        .env_remove("GLAB_DEBUG_HTTP")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    command
}

/// Read the current credential through glab so it owns OAuth storage and rotation.
pub async fn glab_bearer_header(url: &reqwest::Url) -> Result<reqwest::header::HeaderValue> {
    use tokio::io::AsyncWriteExt;

    let host = url
        .host_str()
        .context("GitLab host must include a hostname")?;
    let authority = url
        .port()
        .map_or_else(|| host.to_string(), |port| format!("{host}:{port}"));
    let mut helper = glab_command();
    helper
        .args(["auth", "git-credential", "get"])
        .stdin(Stdio::piped());
    let mut child = helper
        .spawn()
        .context("Failed to start glab; install the GitLab CLI")?;
    let request = format!("protocol=https\nhost={authority}\n\n");
    let mut stdin = child
        .stdin
        .take()
        .context("Failed to open glab credential input")?;
    stdin
        .write_all(request.as_bytes())
        .await
        .context("Failed to send the host to glab")?;
    drop(stdin);

    let output = tokio::time::timeout(Duration::from_secs(15), child.wait_with_output())
        .await
        .context("Timed out retrieving the glab credential")?
        .context("Failed to read the glab credential")?;
    if !output.status.success() {
        anyhow::bail!("glab could not supply a credential for {authority}; run glab auth login --hostname {authority} --web");
    }
    let output =
        std::str::from_utf8(&output.stdout).context("glab returned invalid credential data")?;
    parse_glab_bearer_header(output).with_context(|| {
        format!("No usable glab credential for {authority}; run glab auth login --hostname {authority} --web")
    })
}

#[cfg(test)]
#[test]
fn glab_credential_response_yields_a_sensitive_bearer_value() {
    let header = parse_glab_bearer_header("username=oauth2\npassword=synthetic=token\n\n").unwrap();
    assert!(header.is_sensitive());
    assert_eq!(header, "Bearer synthetic=token");
    assert!(parse_glab_bearer_header("username=oauth2\npassword=\n").is_err());
}

fn parse_glab_bearer_header(output: &str) -> Result<reqwest::header::HeaderValue> {
    let token = output
        .lines()
        .find_map(|line| line.strip_prefix("password="))
        .filter(|token| !token.is_empty())
        .context("glab did not return a credential")?;
    let mut header = reqwest::header::HeaderValue::from_str(&format!("Bearer {token}"))
        .context("glab returned an invalid credential")?;
    header.set_sensitive(true);
    Ok(header)
}
