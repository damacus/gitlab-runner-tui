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

mod client;
mod conductor;
mod config;
mod credentials;
mod fixtures;
mod metrics;
mod models;
mod rotation_wait;
mod time;
mod tui;

#[cfg(test)]
mod allocation_counter {
    use std::{
        alloc::{GlobalAlloc, Layout, System},
        cell::Cell,
    };

    thread_local! {
        static ENABLED: Cell<bool> = const { Cell::new(false) };
        static ALLOCATIONS: Cell<usize> = const { Cell::new(0) };
    }

    pub struct CountingAllocator;

    // SAFETY: allocation and deallocation use the system allocator unchanged.
    unsafe impl GlobalAlloc for CountingAllocator {
        unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
            ENABLED.with(|enabled| {
                if enabled.get() {
                    ALLOCATIONS.with(|count| count.set(count.get() + 1));
                }
            });
            // SAFETY: the caller supplies the layout under the GlobalAlloc contract.
            unsafe { System.alloc(layout) }
        }

        unsafe fn dealloc(&self, pointer: *mut u8, layout: Layout) {
            // SAFETY: the caller supplies the original system allocation and layout.
            unsafe { System.dealloc(pointer, layout) }
        }
    }

    pub fn count_allocations<T>(operation: impl FnOnce() -> T) -> (T, usize) {
        ALLOCATIONS.with(|count| count.set(0));
        ENABLED.with(|enabled| enabled.set(true));
        let result = operation();
        ENABLED.with(|enabled| enabled.set(false));
        let allocations = ALLOCATIONS.with(Cell::get);
        (result, allocations)
    }
}

#[cfg(test)]
#[global_allocator]
static TEST_ALLOCATOR: allocation_counter::CountingAllocator =
    allocation_counter::CountingAllocator;

const DEMO_HOST: &str = "https://demo.gitlab.example.com";

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use client::GitLabClient;
use conductor::{Conductor, QueryOutcome, QueryProfile};
#[cfg(test)]
use config::{parse_runner_targets, RunnerDiscoveryMode, RunnerTarget};
use config::{AppConfig, RotationWaitConfig};
use jiff::{tz::TimeZone, Timestamp};
use models::runner::{parse_stale_cutoff, ContactThreshold, RunnerFilters};
use ratatui_core::terminal::Terminal;
use rotation_wait::{RotationWaitOptions, RotationWaitState};
use std::{env, io::Write, path::PathBuf};
use termina::{
    escape::csi::{Csi, DecPrivateMode, DecPrivateModeCode, Mode},
    EventStream, PlatformTerminal, Terminal as TerminaTerminal,
};
use time::{classify_civil_timestamp, now, parse_clock_time, system_time_zone, CivilTimestamp};
use tui::{
    app::App,
    event::{Event, EventHandler},
    termina_backend::TerminaBackend,
    ui,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Subcommand)]
enum CliCommand {
    /// Check GitLab authentication or find sign-out instructions
    Auth {
        #[command(subcommand)]
        command: AuthCommand,
    },
    /// List all discovered runners
    Fetch {
        /// Return list endpoint data only without per-runner detail or manager requests
        #[arg(long)]
        summary: bool,
    },
    /// List offline runners where all managers are offline
    Switch,
    /// List runners whose managers have not contacted GitLab recently
    Flames,
    /// List runners with no registered managers
    Empty,
    /// List runners with more than one manager
    Rotating {
        /// Poll until all matching runners have rotated
        #[arg(long)]
        wait: bool,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Subcommand)]
enum AuthCommand {
    /// Show the active GitLab host and token source
    Status,
    /// Remove a legacy config token and show how to sign out of glab
    Logout,
}

#[derive(Parser)]
#[command(version, about, long_about = None, disable_version_flag = true)]
struct Args {
    #[command(subcommand)]
    command: Option<CliCommand>,

    #[arg(long, env("GITLAB_HOST"), global = true)]
    host: Option<String>,

    /// Use the saved glab login even if `GITLAB_TOKEN` is set
    #[arg(long, global = true, conflicts_with = "demo")]
    glab_auth: bool,

    /// Load configuration from this explicitly trusted file instead of the canonical user config
    #[arg(long, value_name = "PATH", global = true)]
    config: Option<PathBuf>,

    /// Load environment variables from this explicitly trusted dotenv file
    #[arg(long, value_name = "PATH", global = true)]
    dotenv: Option<PathBuf>,

    /// Comma-separated tags to filter runners
    #[arg(long, global = true)]
    tags: Option<String>,

    /// Version prefix to filter runners (e.g. "16.11")
    #[arg(long = "version", global = true)]
    version_filter: Option<String>,

    /// Cutoff for flames: HH:MM, HH:MM:SS, or RFC3339 timestamp
    #[arg(long, global = true)]
    stale_cutoff: Option<String>,

    /// Run with demo fixture data (no GitLab credentials required)
    #[arg(long, global = true)]
    demo: bool,
}

impl std::fmt::Debug for Args {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Args")
            .field("host", &self.host)
            .field("glab_auth", &self.glab_auth)
            .field("config", &self.config)
            .field("dotenv", &self.dotenv)
            .field("command", &self.command)
            .field("tags", &self.tags)
            .field("version", &self.version_filter)
            .field("stale_cutoff", &self.stale_cutoff)
            .field("demo", &self.demo)
            .finish()
    }
}

#[allow(
    clippy::disallowed_methods,
    reason = "Read GitLab configuration at the CLI boundary."
)]
fn gitlab_environment(name: &str) -> Option<String> {
    env::var(name).ok()
}

fn main() -> Result<()> {
    let args = Args::parse();
    load_explicit_dotenv(args.dotenv.as_deref())?;
    let runtime = tokio::runtime::Runtime::new()?;
    tokio::task::LocalSet::new().block_on(&runtime, run(args))
}

async fn run(args: Args) -> Result<()> {
    let mut config = match args.config.as_deref() {
        Some(path) => AppConfig::load_from_path(path)?,
        None => AppConfig::load()?,
    };
    let env_token = gitlab_environment("GITLAB_TOKEN");
    let token = configured_token(&args, &config, env_token.as_deref());
    if let Some(CliCommand::Auth { command }) = args.command {
        return run_auth_command(command, &args, &config, token).await;
    }
    validate_cli_args(&args)?;
    config.validate_enrichment_request_limit()?;

    // Setup logging
    let file_appender = tracing_appender::rolling::daily("logs", "gitlab-runner-tui.log");
    let (non_blocking, _guard) = tracing_appender::non_blocking(file_appender);
    tracing_subscriber::fmt()
        .with_writer(non_blocking)
        .with_ansi(false)
        .init();

    let is_command_mode = args.command.is_some();
    if is_command_mode {
        config.validate_runtime_settings()?;
    }

    let client = if args.demo {
        GitLabClient::new(DEMO_HOST.to_string(), "demo-token".to_string())?
    } else {
        let host = effective_host(&args, &config, token.is_none()).await?;
        let client = match token {
            Some((token, _)) => GitLabClient::new(host.clone(), token.to_string())?,
            None => GitLabClient::with_glab_auth(&host).await?,
        };
        if !is_command_mode {
            client.validate_token().await?;
        }
        config.gitlab_host = Some(host);
        client
    };
    config.gitlab_token = None;
    let mut conductor = Conductor::new_with_mode_and_enrichment_limit(
        client,
        config.discovery_mode,
        config.runner_targets.clone(),
        config.max_enrichment_requests,
    );
    conductor.demo_mode = args.demo;
    if let Some(command) = args.command {
        if matches!(command, CliCommand::Rotating { wait: true }) {
            let completed = run_rotation_wait(
                &conductor,
                &config,
                args.tags.as_deref(),
                args.version_filter.as_deref(),
            )
            .await?;
            if !completed {
                #[allow(
                    clippy::disallowed_methods,
                    clippy::exit,
                    reason = "Rotation wait uses status 2 to distinguish an expired deadline."
                )]
                std::process::exit(2);
            }
        } else {
            let outcome = run_cli_query(
                &conductor,
                command,
                args.tags.as_deref(),
                args.version_filter.as_deref(),
                args.stale_cutoff.as_deref(),
            )
            .await?;
            println!("{}", render_json_output(&outcome)?);
        }
        return Ok(());
    }

    let mut app = App::new(conductor, config);
    if args.demo {
        app.demo_mode = true;
        app.seed_demo_data(fixtures::demo_runners());
    } else {
        app.start_search();
    }
    run_tui(app).await
}

type ConfiguredToken<'a> = (&'a str, &'static str);

fn configured_token<'a>(
    args: &Args,
    config: &'a AppConfig,
    env_token: Option<&'a str>,
) -> Option<ConfiguredToken<'a>> {
    if args.glab_auth {
        return None;
    }
    env_token
        .map(|token| (token, "GITLAB_TOKEN environment variable"))
        .or_else(|| {
            args.config.as_ref()?;
            config
                .gitlab_token
                .as_deref()
                .map(|token| (token, "explicit config file"))
        })
}

async fn effective_host(args: &Args, config: &AppConfig, use_glab: bool) -> Result<String> {
    if let Some(host) = args
        .host
        .clone()
        .or_else(|| gitlab_environment("GITLAB_HOST"))
        .or_else(|| config.gitlab_host.clone())
    {
        return Ok(host);
    }
    if use_glab {
        return credentials::glab_default_host().await;
    }
    Ok("https://gitlab.com".to_string())
}

async fn run_auth_command(
    command: AuthCommand,
    args: &Args,
    config: &AppConfig,
    token: Option<ConfiguredToken<'_>>,
) -> Result<()> {
    match command {
        AuthCommand::Status => {
            let host = effective_host(args, config, token.is_none()).await?;
            let source = if let Some((_, source)) = token {
                source
            } else {
                GitLabClient::with_glab_auth(&host)
                    .await?
                    .validate_token()
                    .await?;
                "saved glab login"
            };
            println!("GitLab host: {host}");
            println!("Token source: {source}");
        }
        AuthCommand::Logout => {
            if config.gitlab_token.is_some() {
                let path = args
                    .config
                    .clone()
                    .map_or_else(AppConfig::canonical_path, Ok)?;
                let mut cleaned = config.clone();
                cleaned.gitlab_token = None;
                cleaned.save_to_path(&path)?;
                println!("Removed the legacy token from {}.", path.display());
            }
            println!("Use glab auth logout to sign out of the shared GitLab login.");
            if env::var_os("GITLAB_TOKEN").is_some() {
                println!("Unset GITLAB_TOKEN to stop using the environment token.");
            }
        }
    }
    Ok(())
}

type AppTerminal<T> = Terminal<TerminaBackend<T>>;

struct TuiSession<T: TerminaTerminal = PlatformTerminal> {
    terminal: AppTerminal<T>,
    restored: bool,
}

impl TuiSession<PlatformTerminal> {
    fn new() -> Result<Self> {
        let terminal = Terminal::new(TerminaBackend::new(platform_terminal()?))?;
        let mut session = Self {
            terminal,
            restored: false,
        };

        if let Err(error) = enter_tui_mode(&mut session.terminal) {
            let _ = session.restore();
            return Err(error.into());
        }

        Ok(session)
    }
}

impl<T> TuiSession<T>
where
    T: TerminaTerminal,
{
    fn event_stream(&self) -> EventStream {
        EventStream::new(self.terminal.backend().terminal().event_reader(), |_| true)
    }

    fn restore(&mut self) -> std::io::Result<()> {
        let result = restore_tui_mode(&mut self.terminal);
        self.restored = result.is_ok();
        result
    }
}

impl<T> Drop for TuiSession<T>
where
    T: TerminaTerminal,
{
    fn drop(&mut self) {
        if !self.restored {
            let _ = self.restore();
        }
    }
}

#[cfg(windows)]
fn platform_terminal() -> std::io::Result<PlatformTerminal> {
    PlatformTerminal::with_mode(termina::windows::InputReaderMode::Legacy)
}

#[cfg(not(windows))]
fn platform_terminal() -> std::io::Result<PlatformTerminal> {
    PlatformTerminal::new()
}

const fn terminal_mode(mode: DecPrivateModeCode, enabled: bool) -> Csi {
    let mode = DecPrivateMode::Code(mode);
    if enabled {
        Csi::Mode(Mode::SetDecPrivateMode(mode))
    } else {
        Csi::Mode(Mode::ResetDecPrivateMode(mode))
    }
}

fn enter_tui_mode<T>(terminal: &mut Terminal<TerminaBackend<T>>) -> std::io::Result<()>
where
    T: TerminaTerminal,
{
    let backend = terminal.backend_mut();
    backend.terminal_mut().enter_raw_mode()?;
    let alternate_screen = terminal_mode(DecPrivateModeCode::ClearAndEnableAlternateScreen, true);
    let hide_cursor = terminal_mode(DecPrivateModeCode::ShowCursor, false);
    write!(backend, "{alternate_screen}{hide_cursor}")?;
    backend.flush()
}

fn restore_tui_mode<T>(terminal: &mut Terminal<TerminaBackend<T>>) -> std::io::Result<()>
where
    T: TerminaTerminal,
{
    let backend = terminal.backend_mut();
    let alternate_screen = terminal_mode(DecPrivateModeCode::ClearAndEnableAlternateScreen, false);
    let show_cursor = terminal_mode(DecPrivateModeCode::ShowCursor, true);
    let screen_result =
        write!(backend, "{alternate_screen}{show_cursor}").and_then(|()| backend.flush());
    let raw_mode_result = backend.terminal_mut().enter_cooked_mode();
    screen_result.and(raw_mode_result)
}

async fn run_tui(app: App) -> Result<()> {
    let session = TuiSession::new()?;
    let event_handler = EventHandler::new(
        std::time::Duration::from_millis(250),
        session.event_stream(),
    );

    run_tui_with_session(app, session, event_handler).await
}

async fn run_tui_with_session<T>(
    mut app: App,
    mut session: TuiSession<T>,
    mut event_handler: EventHandler,
) -> Result<()>
where
    T: TerminaTerminal,
{
    let result = loop {
        if let Err(error) = session.terminal.draw(|frame| ui::render(&mut app, frame)) {
            break Err(error.into());
        }

        let event = match event_handler.next().await {
            Ok(event) => event,
            Err(error) => break Err(error).context("Failed to read terminal event"),
        };
        match event {
            Event::Key(key) => app.handle_key(key).await,
            Event::Resize(_, _) => {}
            Event::Tick => app.tick().await,
        }

        if app.should_quit {
            break Ok(());
        }
    };

    finish_tui(result, &mut event_handler, &mut session).await
}

async fn finish_tui<T>(
    result: Result<()>,
    event_handler: &mut EventHandler,
    session: &mut TuiSession<T>,
) -> Result<()>
where
    T: TerminaTerminal,
{
    event_handler.stop().await;

    match (result, session.restore()) {
        (Ok(()), Ok(())) => Ok(()),
        (Err(error), Ok(())) => Err(error),
        (Ok(()), Err(error)) => Err(error.into()),
        (Err(error), Err(restoration_error)) => Err(error.context(format!(
            "terminal restoration also failed: {restoration_error}"
        ))),
    }
}

fn load_explicit_dotenv(path: Option<&std::path::Path>) -> Result<()> {
    if let Some(path) = path {
        // SAFETY: main calls this before it creates the Tokio runtime or any worker threads.
        unsafe { dotenv::EnvLoader::with_path(path).load_and_modify() }
            .map(|_| ())
            .map_err(anyhow::Error::from)
            .with_context(|| format!("Failed to load dotenv file {}", path.display()))?;
    }
    Ok(())
}

fn validate_cli_args(args: &Args) -> Result<()> {
    if matches!(args.command, Some(CliCommand::Rotating { .. }))
        && build_runner_filters(args.tags.as_deref(), None)
            .tag_list
            .is_none()
    {
        anyhow::bail!("rotating requires --tags with at least one non-empty tag");
    }

    if matches!(args.command, Some(CliCommand::Fetch { summary: true }))
        && args.version_filter.is_some()
    {
        anyhow::bail!("fetch --summary cannot be combined with --version");
    }

    if args.stale_cutoff.is_some() && args.command != Some(CliCommand::Flames) {
        anyhow::bail!("--stale-cutoff is only supported with flames");
    }

    Ok(())
}

async fn run_cli_query(
    conductor: &Conductor,
    command: CliCommand,
    tags: Option<&str>,
    version: Option<&str>,
    stale_cutoff: Option<&str>,
) -> Result<QueryOutcome> {
    let filters = build_runner_filters(tags, version);

    if matches!(command, CliCommand::Rotating { .. }) && filters.tag_list.is_none() {
        anyhow::bail!("rotating requires --tags with at least one non-empty tag");
    }
    if matches!(command, CliCommand::Fetch { summary: true }) && filters.version_prefix.is_some() {
        anyhow::bail!("fetch --summary cannot be combined with --version");
    }

    let stale_threshold = build_stale_threshold(command, stale_cutoff)?;

    match command {
        CliCommand::Fetch { summary: true } => {
            conductor.fetch_runner_summaries_with_metrics(filters).await
        }
        CliCommand::Fetch { summary: false } => conductor.fetch_runners_with_metrics(filters).await,
        CliCommand::Switch => conductor.list_offline_runners_with_metrics(filters).await,
        CliCommand::Flames => {
            conductor
                .list_uncontacted_runners_with_metrics(filters, stale_threshold)
                .await
        }
        CliCommand::Empty => {
            conductor
                .list_runners_without_managers_with_metrics(filters)
                .await
        }
        CliCommand::Rotating { .. } => {
            conductor
                .detect_rotating_runners_with_metrics(filters)
                .await
        }
        CliCommand::Auth { .. } => anyhow::bail!("auth commands do not query runners"),
    }
}

async fn run_rotation_wait(
    conductor: &Conductor,
    config: &AppConfig,
    tags: Option<&str>,
    version: Option<&str>,
) -> Result<bool> {
    let started_at = std::time::Instant::now();
    let filters = build_runner_filters(tags, version);
    let options = build_rotation_wait_options(&config.rotation_wait, now())?;
    let mut state = RotationWaitState::new(options);
    let poll_interval = std::time::Duration::from_secs(config.poll_interval_secs);

    loop {
        let outcome = conductor
            .fetch_runners_with_profile_and_metrics(filters.clone(), QueryProfile::Managers)
            .await?;
        let event = state.observe(&outcome.runners, now());
        println!("{}", serde_json::to_string(&event)?);

        if event.is_complete {
            return Ok(true);
        }

        if started_at.elapsed().as_secs() >= config.poll_timeout_secs {
            println!("{}", serde_json::to_string(&state.timeout_event())?);
            return Ok(false);
        }

        tokio::time::sleep(poll_interval).await;
    }
}

fn build_rotation_wait_options(
    config: &RotationWaitConfig,
    command_started_at: Timestamp,
) -> Result<RotationWaitOptions> {
    Ok(RotationWaitOptions {
        rotation_window_start: resolve_rotation_window_start(config, command_started_at)?,
        active_contacted_within_secs: config.active_contacted_within_secs,
        missing_runner_grace_polls: config.missing_runner_grace_polls,
        completion_stability_polls: config.completion_stability_polls,
    })
}

fn resolve_rotation_window_start(
    config: &RotationWaitConfig,
    command_started_at: Timestamp,
) -> Result<Timestamp> {
    let Some(start) = config.rotation_window_start.as_deref() else {
        return Ok(command_started_at);
    };

    let time = parse_clock_time(start.trim())
        .with_context(|| "rotation_window_start must use HH:MM or HH:MM:SS")?;

    if let Some(timezone) = config
        .timezone
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        let time_zone = TimeZone::get(timezone)
            .with_context(|| format!("Unsupported rotation_wait timezone: {timezone}"))?;
        let local_now = command_started_at.to_zoned_datetime(time_zone.clone());
        let local_window = local_now.date().to_datetime(time);
        match classify_civil_timestamp(&time_zone, local_window)? {
            CivilTimestamp::Unambiguous(timestamp) | CivilTimestamp::Fold(timestamp) => {
                Ok(timestamp)
            }
            CivilTimestamp::Gap => {
                anyhow::bail!("rotation_window_start does not exist in timezone {timezone} today")
            }
        }
    } else {
        let time_zone = system_time_zone();
        let local_now = command_started_at.to_zoned_datetime(time_zone.clone());
        let local_window = local_now.date().to_datetime(time);
        match classify_civil_timestamp(&time_zone, local_window)? {
            CivilTimestamp::Unambiguous(timestamp) | CivilTimestamp::Fold(timestamp) => {
                Ok(timestamp)
            }
            CivilTimestamp::Gap => {
                anyhow::bail!("rotation_window_start does not exist in the system timezone today")
            }
        }
    }
}

fn render_json_output(outcome: &QueryOutcome) -> Result<String> {
    Ok(serde_json::to_string_pretty(outcome)?)
}

fn build_stale_threshold(
    command: CliCommand,
    stale_cutoff: Option<&str>,
) -> Result<ContactThreshold> {
    match (command, stale_cutoff) {
        (CliCommand::Flames, Some(input)) => {
            let local_now = now().to_zoned_datetime(system_time_zone());
            let cutoff = parse_stale_cutoff(input, &local_now)
                .map_err(anyhow::Error::msg)?
                .context("--stale-cutoff cannot be blank")?;
            Ok(ContactThreshold::Since(cutoff))
        }
        (_, Some(_)) => anyhow::bail!("--stale-cutoff is only supported with flames"),
        (_, None) => Ok(ContactThreshold::OlderThanSecs(3600)),
    }
}

fn build_runner_filters(tags: Option<&str>, version: Option<&str>) -> RunnerFilters {
    let tag_list = tags.and_then(|tag_str| {
        let tags: Vec<String> = tag_str
            .split(',')
            .map(str::trim)
            .filter(|tag| !tag.is_empty())
            .map(ToOwned::to_owned)
            .collect();

        if tags.is_empty() {
            None
        } else {
            Some(tags)
        }
    });

    RunnerFilters {
        tag_list,
        version_prefix: version.map(std::string::ToString::to_string),
        ..RunnerFilters::default()
    }
}

#[cfg(test)]
#[allow(
    clippy::significant_drop_tightening,
    reason = "Tests retain mock servers and guards until their assertions finish."
)]
mod tests {
    use super::*;
    use crate::config::RunnerTargetKind;
    use mockito::{Matcher, Server};

    fn list_response_body(id: u64, status: &str) -> String {
        format!(
            r#"{{
                "id": {},
                "runner_type": "group_type",
                "active": true,
                "paused": false,
                "description": "Runner {}",
                "ip_address": "",
                "is_shared": false,
                "status": "{}",
                "name": null,
                "online": {}
            }}"#,
            id,
            id,
            status,
            status == "online"
        )
    }

    fn detail_response_body(id: u64, status: &str, tags: &[&str]) -> String {
        let tags_json: Vec<String> = tags.iter().map(|tag| format!("\"{tag}\"")).collect();
        format!(
            r#"{{
                "id": {},
                "runner_type": "group_type",
                "active": true,
                "paused": false,
                "description": "Runner {}",
                "ip_address": "",
                "is_shared": false,
                "status": "{}",
                "version": "17.5.0",
                "revision": "abc123",
                "tag_list": [{}]
            }}"#,
            id,
            id,
            status,
            tags_json.join(", ")
        )
    }

    fn manager_response_body(id: u64, runner_id: u64, status: &str) -> String {
        manager_response_body_with_times(
            id,
            runner_id,
            status,
            "2024-01-15T10:30:00.000Z",
            "2024-01-20T14:22:00.000Z",
        )
    }

    fn manager_response_body_with_times(
        id: u64,
        runner_id: u64,
        status: &str,
        created_at: &str,
        contacted_at: &str,
    ) -> String {
        format!(
            r#"{{
                "id": {id},
                "system_id": "host-{runner_id}",
                "created_at": "{created_at}",
                "contacted_at": "{contacted_at}",
                "ip_address": "10.0.1.1",
                "status": "{status}",
                "version": "17.5.0",
                "revision": "abc123"
            }}"#
        )
    }

    async fn setup_command_runner_mocks(
        server: &mut Server,
        tags: Option<&str>,
        expected_detail_ids: &[u64],
    ) -> Vec<mockito::Mock> {
        let list_body = format!(
            "[{},{}]",
            list_response_body(1, "online"),
            list_response_body(2, "online")
        );
        let mut query_matchers = vec![
            Matcher::UrlEncoded("per_page".into(), "100".into()),
            Matcher::UrlEncoded("page".into(), "1".into()),
        ];
        if let Some(tag) = tags {
            query_matchers.push(Matcher::UrlEncoded("tag_list[]".into(), tag.into()));
        }

        let mut mocks = vec![
            server
                .mock("GET", "/api/v4/groups/123/runners")
                .match_query(Matcher::AllOf(query_matchers))
                .with_status(200)
                .with_body(list_body)
                .create_async()
                .await,
        ];

        for (id, manager_ids) in [(1, vec![11, 12]), (2, vec![21])] {
            mocks.push(
                server
                    .mock("GET", format!("/api/v4/runners/{id}").as_str())
                    .with_status(200)
                    .with_body(detail_response_body(id, "online", &["prod"]))
                    .expect(usize::from(expected_detail_ids.contains(&id)))
                    .create_async()
                    .await,
            );

            let manager_body = manager_ids
                .into_iter()
                .map(|manager_id| manager_response_body(manager_id, id, "online"))
                .collect::<Vec<_>>()
                .join(",");
            mocks.push(
                server
                    .mock("GET", format!("/api/v4/runners/{id}/managers").as_str())
                    .with_status(200)
                    .with_body(format!("[{manager_body}]"))
                    .create_async()
                    .await,
            );
        }

        mocks
    }

    fn command_test_conductor(server_url: String) -> Conductor {
        let client = GitLabClient::new(server_url, "test-token".to_string()).unwrap();
        Conductor::new_with_mode(
            client,
            RunnerDiscoveryMode::ConfiguredTargets,
            vec![RunnerTarget {
                kind: RunnerTargetKind::Group,
                id: "123".to_string(),
                label: None,
            }],
        )
    }

    #[test]
    fn parses_no_subcommand_as_tui_mode() {
        let args = Args::try_parse_from(["gitlab-runner-tui"]).unwrap();

        assert_eq!(args.command, None);
    }

    #[test]
    fn parses_supported_cli_commands() {
        for (name, expected) in [
            ("fetch", CliCommand::Fetch { summary: false }),
            ("switch", CliCommand::Switch),
            ("flames", CliCommand::Flames),
            ("empty", CliCommand::Empty),
            ("rotating", CliCommand::Rotating { wait: false }),
        ] {
            let args = Args::try_parse_from(["gitlab-runner-tui", name]).unwrap();
            assert_eq!(args.command, Some(expected));
        }
    }

    #[test]
    fn parses_auth_commands() {
        for (name, expected) in [
            ("status", AuthCommand::Status),
            ("logout", AuthCommand::Logout),
        ] {
            let args = Args::try_parse_from(["gitlab-runner-tui", "auth", name]).unwrap();
            assert_eq!(args.command, Some(CliCommand::Auth { command: expected }));
        }
    }

    #[test]
    fn parses_fetch_summary_option() {
        let args = Args::try_parse_from(["gitlab-runner-tui", "fetch", "--summary"]).unwrap();

        assert_eq!(args.command, Some(CliCommand::Fetch { summary: true }));
    }

    #[test]
    fn parses_rotating_wait_option() {
        let args =
            Args::try_parse_from(["gitlab-runner-tui", "rotating", "--wait", "--tags", "prod"])
                .unwrap();

        assert_eq!(args.command, Some(CliCommand::Rotating { wait: true }));
        assert_eq!(args.tags, Some("prod".to_string()));
    }

    #[test]
    fn rejects_removed_once_json_and_command_flags() {
        assert!(Args::try_parse_from(["gitlab-runner-tui", "--once", "fetch"]).is_err());
        assert!(Args::try_parse_from(["gitlab-runner-tui", "--json", "fetch"]).is_err());
        assert!(Args::try_parse_from(["gitlab-runner-tui", "--command", "fetch"]).is_err());
        assert!(Args::try_parse_from(["gitlab-runner-tui", "--token", "sentinel-secret"]).is_err());
    }

    #[test]
    fn parses_only_explicit_local_config_and_dotenv_paths() {
        let args = Args::try_parse_from([
            "gitlab-runner-tui",
            "--config",
            "/trusted/config.toml",
            "--dotenv",
            "/trusted/runtime.env",
        ])
        .unwrap();

        assert_eq!(args.config, Some(PathBuf::from("/trusted/config.toml")));
        assert_eq!(args.dotenv, Some(PathBuf::from("/trusted/runtime.env")));
    }

    #[tokio::test]
    async fn rotating_requires_non_empty_tags_before_querying() {
        let conductor = command_test_conductor("http://127.0.0.1:1".to_string());

        let missing_error = match run_cli_query(
            &conductor,
            CliCommand::Rotating { wait: false },
            None,
            None,
            None,
        )
        .await
        {
            Ok(_) => panic!("rotating without tags should fail"),
            Err(error) => error.to_string(),
        };
        assert!(missing_error.contains("rotating requires --tags"));

        let blank_error = match run_cli_query(
            &conductor,
            CliCommand::Rotating { wait: false },
            Some(" , "),
            None,
            None,
        )
        .await
        {
            Ok(_) => panic!("rotating with blank tags should fail"),
            Err(error) => error.to_string(),
        };
        assert!(blank_error.contains("rotating requires --tags"));
    }

    #[tokio::test]
    async fn fetch_command_returns_json_envelope_for_all_runners() {
        let mut server = Server::new_async().await;
        let mocks = setup_command_runner_mocks(&mut server, None, &[1, 2]).await;
        let conductor = command_test_conductor(server.url());

        let outcome = run_cli_query(
            &conductor,
            CliCommand::Fetch { summary: false },
            None,
            None,
            None,
        )
        .await
        .unwrap();
        let output = render_json_output(&outcome).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&output).unwrap();

        assert_eq!(outcome.runners.len(), 2);
        assert_eq!(outcome.metrics.result_count, 2);
        assert_eq!(outcome.metrics.request_counts.detail_requests, 2);
        assert_eq!(outcome.metrics.request_counts.manager_requests, 2);
        assert!(parsed.get("runners").is_some());
        assert!(parsed.get("metrics").is_some());
        assert!(parsed.get("all_runners_fell_back").is_some());

        for mock in mocks {
            mock.assert_async().await;
        }
    }

    #[tokio::test]
    async fn fetch_summary_command_returns_list_only_json_envelope() {
        let mut server = Server::new_async().await;
        let list = server
            .mock("GET", "/api/v4/groups/123/runners")
            .match_query(Matcher::AllOf(vec![
                Matcher::UrlEncoded("per_page".into(), "100".into()),
                Matcher::UrlEncoded("page".into(), "1".into()),
            ]))
            .with_status(200)
            .with_body(format!(
                "[{},{}]",
                list_response_body(1, "online"),
                list_response_body(2, "offline")
            ))
            .create_async()
            .await;
        let conductor = command_test_conductor(server.url());

        let outcome = run_cli_query(
            &conductor,
            CliCommand::Fetch { summary: true },
            None,
            None,
            None,
        )
        .await
        .unwrap();
        let output = render_json_output(&outcome).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&output).unwrap();

        assert_eq!(outcome.runners.len(), 2);
        assert_eq!(outcome.metrics.result_count, 2);
        assert_eq!(outcome.metrics.request_counts.list_requests, 1);
        assert_eq!(outcome.metrics.request_counts.detail_requests, 0);
        assert_eq!(outcome.metrics.request_counts.manager_requests, 0);
        assert!(parsed.get("runners").is_some());
        assert!(parsed.get("metrics").is_some());
        assert!(parsed.get("all_runners_fell_back").is_some());

        list.assert_async().await;
    }

    #[tokio::test]
    async fn fetch_summary_rejects_version_filter_before_querying() {
        let conductor = command_test_conductor("http://127.0.0.1:1".to_string());

        let error = match run_cli_query(
            &conductor,
            CliCommand::Fetch { summary: true },
            None,
            Some("17.5"),
            None,
        )
        .await
        {
            Ok(_) => panic!("fetch --summary with --version should fail"),
            Err(error) => error.to_string(),
        };

        assert!(error.contains("fetch --summary cannot be combined with --version"));
    }

    #[test]
    fn validate_cli_args_rejects_fetch_summary_with_version() {
        let args = Args::try_parse_from([
            "gitlab-runner-tui",
            "fetch",
            "--summary",
            "--version",
            "17.5",
        ])
        .unwrap();

        let error = validate_cli_args(&args).unwrap_err().to_string();

        assert!(error.contains("fetch --summary cannot be combined with --version"));
    }

    #[tokio::test]
    async fn rotating_command_returns_filtered_json_envelope() {
        let mut server = Server::new_async().await;
        let mocks = setup_command_runner_mocks(&mut server, Some("prod"), &[1]).await;
        let conductor = command_test_conductor(server.url());

        let outcome = run_cli_query(
            &conductor,
            CliCommand::Rotating { wait: false },
            Some("prod"),
            None,
            None,
        )
        .await
        .unwrap();
        let output = render_json_output(&outcome).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&output).unwrap();
        let runners = parsed["runners"].as_array().unwrap();

        assert_eq!(outcome.runners.len(), 1);
        assert_eq!(outcome.runners[0].id, 1);
        assert_eq!(outcome.metrics.result_count, 1);
        assert_eq!(outcome.metrics.request_counts.detail_requests, 1);
        assert_eq!(outcome.metrics.request_counts.manager_requests, 2);
        assert_eq!(runners.len(), 1);
        assert_eq!(runners[0]["id"], 1);

        for mock in mocks {
            mock.assert_async().await;
        }
    }

    #[tokio::test]
    async fn rotating_wait_completes_for_already_rotated_runner() {
        let mut server = Server::new_async().await;
        let list = server
            .mock("GET", "/api/v4/groups/123/runners")
            .match_query(Matcher::AllOf(vec![
                Matcher::UrlEncoded("per_page".into(), "100".into()),
                Matcher::UrlEncoded("page".into(), "1".into()),
                Matcher::UrlEncoded("tag_list[]".into(), "prod".into()),
            ]))
            .with_status(200)
            .with_body(format!("[{}]", list_response_body(1, "online")))
            .create_async()
            .await;
        let detail = server
            .mock("GET", "/api/v4/runners/1")
            .with_status(200)
            .with_body(detail_response_body(1, "online", &["prod"]))
            .expect(0)
            .create_async()
            .await;
        let managers = server
            .mock("GET", "/api/v4/runners/1/managers")
            .with_status(200)
            .with_body(format!(
                "[{}]",
                manager_response_body_with_times(
                    11,
                    1,
                    "online",
                    "2999-01-01T00:00:00Z",
                    "2999-01-01T00:00:00Z",
                )
            ))
            .create_async()
            .await;
        let conductor = command_test_conductor(server.url());
        let config = AppConfig {
            poll_interval_secs: 1,
            poll_timeout_secs: 1,
            rotation_wait: crate::config::RotationWaitConfig {
                completion_stability_polls: 1,
                ..crate::config::RotationWaitConfig::default()
            },
            ..AppConfig::default()
        };

        let completed = run_rotation_wait(&conductor, &config, Some("prod"), None)
            .await
            .unwrap();

        assert!(completed);
        list.assert_async().await;
        detail.assert_async().await;
        managers.assert_async().await;
    }

    #[test]
    fn builds_default_stale_threshold_for_flames() {
        assert_eq!(
            build_stale_threshold(CliCommand::Flames, None).unwrap(),
            ContactThreshold::OlderThanSecs(3600)
        );
    }

    #[test]
    fn accepts_stale_cutoff_for_flames() {
        let threshold =
            build_stale_threshold(CliCommand::Flames, Some("2026-05-12T11:00:00+01:00")).unwrap();

        assert!(matches!(threshold, ContactThreshold::Since(_)));
    }

    #[test]
    fn rejects_stale_cutoff_for_non_flames_commands() {
        let error = build_stale_threshold(CliCommand::Rotating { wait: false }, Some("11:00"))
            .unwrap_err()
            .to_string();

        assert!(error.contains("--stale-cutoff is only supported with flames"));
    }

    #[test]
    fn rotation_wait_defaults_window_start_to_command_start() {
        let command_started_at = time::parse_rfc3339("2026-06-29T12:34:56Z").unwrap();

        let options = build_rotation_wait_options(
            &crate::config::RotationWaitConfig::default(),
            command_started_at,
        )
        .unwrap();

        assert_eq!(options.rotation_window_start, command_started_at);
        assert_eq!(options.active_contacted_within_secs, 3600);
        assert_eq!(options.missing_runner_grace_polls, 2);
        assert_eq!(options.completion_stability_polls, 2);
    }

    #[test]
    fn rotation_wait_uses_configured_timezone_window_start() {
        let command_started_at = time::parse_rfc3339("2026-06-29T12:00:00Z").unwrap();
        let config = crate::config::RotationWaitConfig {
            timezone: Some("Europe/London".to_string()),
            rotation_window_start: Some("00:00".to_string()),
            ..crate::config::RotationWaitConfig::default()
        };

        let options = build_rotation_wait_options(&config, command_started_at).unwrap();

        assert_eq!(
            options.rotation_window_start,
            time::parse_rfc3339("2026-06-28T23:00:00Z").unwrap()
        );
    }

    #[test]
    fn rotation_wait_configured_timezone_fold_uses_earlier_instant() {
        let command_started_at = time::parse_rfc3339("2026-10-25T12:00:00Z").unwrap();
        let config = crate::config::RotationWaitConfig {
            timezone: Some("Europe/London".to_string()),
            rotation_window_start: Some("01:30".to_string()),
            ..crate::config::RotationWaitConfig::default()
        };

        let options = build_rotation_wait_options(&config, command_started_at).unwrap();

        assert_eq!(
            options.rotation_window_start,
            time::parse_rfc3339("2026-10-25T00:30:00Z").unwrap()
        );
    }

    #[test]
    fn rotation_wait_configured_timezone_gap_is_rejected() {
        let command_started_at = time::parse_rfc3339("2026-03-29T12:00:00Z").unwrap();
        let config = crate::config::RotationWaitConfig {
            timezone: Some("Europe/London".to_string()),
            rotation_window_start: Some("01:30".to_string()),
            ..crate::config::RotationWaitConfig::default()
        };

        let error = build_rotation_wait_options(&config, command_started_at)
            .unwrap_err()
            .to_string();

        assert!(
            error.contains("rotation_window_start does not exist in timezone Europe/London today")
        );
    }

    #[test]
    fn rejects_blank_stale_cutoff_for_cli() {
        let error = build_stale_threshold(CliCommand::Flames, Some(" "))
            .unwrap_err()
            .to_string();

        assert!(error.contains("--stale-cutoff cannot be blank"));
    }

    #[test]
    fn builds_empty_filters_when_tags_missing_or_blank() {
        assert_eq!(build_runner_filters(None, None), RunnerFilters::default());
        assert_eq!(
            build_runner_filters(Some(" , , "), None),
            RunnerFilters::default()
        );
    }

    #[test]
    fn builds_trimmed_tag_filters() {
        let filters = build_runner_filters(Some(" alm, production ,, linux "), None);
        assert_eq!(
            filters.tag_list,
            Some(vec![
                "alm".to_string(),
                "production".to_string(),
                "linux".to_string()
            ])
        );
        assert_eq!(filters.status, None);
        assert_eq!(filters.runner_type, None);
        assert_eq!(filters.version_prefix, None);
        assert_eq!(filters.paused, None);
    }

    #[test]
    fn builds_tag_filters_preserving_order_and_duplicates() {
        let filters = build_runner_filters(Some("prod, staging,prod,qa"), None);
        assert_eq!(
            filters.tag_list,
            Some(vec![
                "prod".to_string(),
                "staging".to_string(),
                "prod".to_string(),
                "qa".to_string()
            ])
        );
    }

    #[test]
    fn builds_tag_filters_with_tab_and_newline_whitespace() {
        let filters = build_runner_filters(Some("\tprod,\nqa,  staging "), None);
        assert_eq!(
            filters.tag_list,
            Some(vec![
                "prod".to_string(),
                "qa".to_string(),
                "staging".to_string()
            ])
        );
    }

    #[test]
    fn builds_version_filter() {
        let filters = build_runner_filters(None, Some("16.11"));
        assert_eq!(filters.version_prefix, Some("16.11".to_string()));
        assert_eq!(filters.tag_list, None);
    }

    #[test]
    fn parses_mixed_runner_targets() {
        let targets = parse_runner_targets("group:my-org/platform, project:42").unwrap();

        assert_eq!(targets.len(), 2);
        assert_eq!(targets[0].kind, RunnerTargetKind::Group);
        assert_eq!(targets[0].id, "my-org/platform");
        assert_eq!(targets[1].kind, RunnerTargetKind::Project);
        assert_eq!(targets[1].id, "42");
    }

    #[test]
    fn rejects_runner_targets_without_kind_prefix() {
        let error = parse_runner_targets("my-org/platform")
            .unwrap_err()
            .to_string();
        assert!(error.contains("group:<id-or-path> or project:<id-or-path>"));
    }

    #[test]
    fn selects_glab_by_default_and_keeps_explicit_automation_credentials() {
        let config = AppConfig {
            gitlab_token: Some("legacy-token".to_string()),
            ..AppConfig::default()
        };
        let args = Args::try_parse_from(["gitlab-runner-tui"]).unwrap();
        assert_eq!(configured_token(&args, &config, None), None);
        assert_eq!(
            configured_token(&args, &config, Some("ci-token")),
            Some(("ci-token", "GITLAB_TOKEN environment variable"))
        );

        let args = Args::try_parse_from(["gitlab-runner-tui", "--config", "trusted.toml"]).unwrap();
        assert_eq!(
            configured_token(&args, &config, None),
            Some(("legacy-token", "explicit config file"))
        );

        let args = Args::try_parse_from(["gitlab-runner-tui", "--glab-auth"]).unwrap();
        assert_eq!(configured_token(&args, &config, Some("ci-token")), None);
    }

    #[derive(Clone)]
    struct CleanupTerminal {
        output: std::sync::Arc<std::sync::Mutex<Vec<u8>>>,
        raw_mode_calls: std::sync::Arc<std::sync::atomic::AtomicUsize>,
        cooked_mode_calls: std::sync::Arc<std::sync::atomic::AtomicUsize>,
        producer_stopped: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
        cleanup_after_producer_stop: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
        fail_writes: bool,
    }

    impl CleanupTerminal {
        fn new(fail_writes: bool) -> Self {
            Self {
                output: std::sync::Arc::default(),
                raw_mode_calls: std::sync::Arc::default(),
                cooked_mode_calls: std::sync::Arc::default(),
                producer_stopped: None,
                cleanup_after_producer_stop: None,
                fail_writes,
            }
        }

        fn observe_producer_stop(
            mut self,
            producer_stopped: std::sync::Arc<std::sync::atomic::AtomicBool>,
            cleanup_after_producer_stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
        ) -> Self {
            self.producer_stopped = Some(producer_stopped);
            self.cleanup_after_producer_stop = Some(cleanup_after_producer_stop);
            self
        }
    }

    impl std::io::Write for CleanupTerminal {
        fn write(&mut self, buffer: &[u8]) -> std::io::Result<usize> {
            if self.fail_writes {
                return Err(std::io::Error::other("output failed"));
            }
            self.output.lock().expect("output lock").extend(buffer);
            Ok(buffer.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl TerminaTerminal for CleanupTerminal {
        fn enter_raw_mode(&mut self) -> std::io::Result<()> {
            self.raw_mode_calls
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            Ok(())
        }

        fn enter_cooked_mode(&mut self) -> std::io::Result<()> {
            self.cooked_mode_calls
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            if let (Some(producer_stopped), Some(cleanup_after_producer_stop)) =
                (&self.producer_stopped, &self.cleanup_after_producer_stop)
            {
                cleanup_after_producer_stop.store(
                    producer_stopped.load(std::sync::atomic::Ordering::Acquire),
                    std::sync::atomic::Ordering::Release,
                );
            }
            Ok(())
        }

        fn get_dimensions(&self) -> std::io::Result<termina::WindowSize> {
            Ok(termina::WindowSize {
                cols: 80,
                rows: 24,
                pixel_width: None,
                pixel_height: None,
            })
        }

        fn event_reader(&self) -> termina::EventReader {
            unreachable!("cleanup tests do not read terminal events")
        }

        fn poll<F: Fn(&termina::Event) -> bool>(
            &self,
            _filter: F,
            _timeout: Option<std::time::Duration>,
        ) -> std::io::Result<bool> {
            unreachable!("cleanup tests do not poll terminal events")
        }

        fn read<F: Fn(&termina::Event) -> bool>(
            &self,
            _filter: F,
        ) -> std::io::Result<termina::Event> {
            unreachable!("cleanup tests do not read terminal events")
        }

        fn set_panic_hook(
            &mut self,
            _hook: impl Fn(&mut termina::PlatformHandle) + Send + Sync + 'static,
        ) {
        }
    }

    fn cleanup_test_app() -> App {
        let client = GitLabClient::new("https://gitlab.com".to_string(), "token".to_string())
            .expect("client");
        App::new(
            Conductor::new_with_mode(client, RunnerDiscoveryMode::ConfiguredTargets, Vec::new()),
            AppConfig::default(),
        )
    }

    async fn run_tui_until_terminal_failure<S>(reader: S) -> (anyhow::Error, CleanupTerminal)
    where
        S: futures_util::Stream<Item = std::io::Result<termina::Event>> + Send + Unpin + 'static,
    {
        let output = CleanupTerminal::new(false);
        let output_state = output.clone();
        let terminal = Terminal::new(TerminaBackend::new(output)).expect("terminal");
        let mut session = TuiSession {
            terminal,
            restored: false,
        };
        enter_tui_mode(&mut session.terminal).expect("enter TUI mode");
        let event_handler =
            EventHandler::with_stream(std::time::Duration::from_secs(60), 1, reader);

        let error = run_tui_with_session(cleanup_test_app(), session, event_handler)
            .await
            .expect_err("terminal input failure should stop the TUI");

        (error, output_state)
    }

    fn assert_terminal_was_restored(output: &CleanupTerminal) {
        assert_eq!(
            output
                .raw_mode_calls
                .load(std::sync::atomic::Ordering::Relaxed),
            1
        );
        assert_eq!(
            output
                .cooked_mode_calls
                .load(std::sync::atomic::Ordering::Relaxed),
            1
        );
        let restore_sequence = b"\x1b[?1049l\x1b[?25h";
        let output_bytes = output.output.lock().expect("output lock");
        assert!(output_bytes
            .windows(restore_sequence.len())
            .any(|window| window == restore_sequence));
    }

    #[test]
    fn tui_mode_restores_the_screen_cursor_and_raw_mode() {
        let output = CleanupTerminal::new(false);
        let output_state = output.clone();
        let mut terminal = Terminal::new(TerminaBackend::new(output)).expect("terminal");

        enter_tui_mode(&mut terminal).expect("enter TUI mode");
        restore_tui_mode(&mut terminal).expect("restore TUI mode");

        assert_eq!(
            String::from_utf8(output_state.output.lock().expect("output lock").clone())
                .expect("terminal output"),
            "\u{1b}[?1049h\u{1b}[?25l\u{1b}[?1049l\u{1b}[?25h"
        );
        assert_eq!(
            output_state
                .raw_mode_calls
                .load(std::sync::atomic::Ordering::Relaxed),
            1
        );
        assert_eq!(
            output_state
                .cooked_mode_calls
                .load(std::sync::atomic::Ordering::Relaxed),
            1
        );
    }

    #[test]
    fn restoration_attempts_to_leave_raw_mode_after_output_failure() {
        let output = CleanupTerminal::new(true);
        let output_state = output.clone();
        let mut terminal = Terminal::new(TerminaBackend::new(output)).expect("terminal");

        assert!(restore_tui_mode(&mut terminal).is_err());
        assert_eq!(
            output_state
                .cooked_mode_calls
                .load(std::sync::atomic::Ordering::Relaxed),
            1
        );
    }

    #[tokio::test]
    async fn terminal_read_error_restores_terminal_before_returning_error() {
        let reader =
            futures_util::stream::iter([Err(std::io::Error::other("terminal read failed"))]);

        let (error, output) = run_tui_until_terminal_failure(reader).await;

        assert!(
            format!("{error:#}").contains("Failed to read terminal event: terminal read failed")
        );
        assert_terminal_was_restored(&output);
    }

    #[tokio::test]
    async fn terminal_stream_eof_restores_terminal_before_returning_error() {
        let reader = futures_util::stream::empty::<std::io::Result<termina::Event>>();

        let (error, output) = run_tui_until_terminal_failure(reader).await;

        assert!(format!("{error:#}")
            .contains("Failed to read terminal event: terminal event stream closed"));
        assert_terminal_was_restored(&output);
    }

    struct StopAwarePendingStream {
        stopped: std::sync::Arc<std::sync::atomic::AtomicBool>,
    }

    impl futures_util::Stream for StopAwarePendingStream {
        type Item = std::io::Result<termina::Event>;

        fn poll_next(
            self: std::pin::Pin<&mut Self>,
            _context: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Option<Self::Item>> {
            std::task::Poll::Pending
        }
    }

    impl Drop for StopAwarePendingStream {
        fn drop(&mut self) {
            self.stopped
                .store(true, std::sync::atomic::Ordering::Release);
        }
    }

    #[tokio::test]
    async fn draw_failure_stops_events_before_restoring_and_reports_restore_failure() {
        let producer_stopped = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let cleanup_after_producer_stop =
            std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let output = CleanupTerminal::new(true).observe_producer_stop(
            std::sync::Arc::clone(&producer_stopped),
            std::sync::Arc::clone(&cleanup_after_producer_stop),
        );
        let terminal = Terminal::new(TerminaBackend::new(output)).expect("terminal");
        let mut session = TuiSession {
            terminal,
            restored: false,
        };
        let reader = StopAwarePendingStream {
            stopped: std::sync::Arc::clone(&producer_stopped),
        };
        let mut event_handler =
            EventHandler::with_stream(std::time::Duration::from_secs(60), 1, reader);

        let error = finish_tui(
            Err(anyhow::anyhow!("draw failed")),
            &mut event_handler,
            &mut session,
        )
        .await
        .expect_err("draw and restoration failures should be returned");

        assert!(producer_stopped.load(std::sync::atomic::Ordering::Acquire));
        assert!(cleanup_after_producer_stop.load(std::sync::atomic::Ordering::Acquire));
        assert!(format!("{error:#}").contains("draw failed"));
        assert!(format!("{error:#}").contains("terminal restoration also failed: output failed"));
    }
}
