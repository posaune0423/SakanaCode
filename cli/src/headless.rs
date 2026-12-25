//! Headless one-shot mode: `sakana exec "<prompt>"` / `-p` runs a single
//! turn of the same `Conversation` the TUI uses, then exits — the scripting
//! and piping surface, following the codex `exec` output contract.
//!
//! Text mode: stdout is ONLY the settled assistant text — each model step
//! prints as one block once it completes, never mid-stream. Everything else
//! (config block, tool notices, token footer) goes to stderr. `--json`:
//! stdout is codex-schema JSON Lines and stderr stays silent, so even a
//! `2>&1` consumer parses cleanly. Every native event is also appended to
//! `<session>.events.jsonl` beside the transcript, so metrics survive any
//! pipe. Exit codes: 0 complete, 1 error, 130 interrupted.
//!
//! The core has no approval prompts — the sandbox [`Policy`] bound at spawn
//! decides all tool access — so a headless run can never block on a human.
//!
//! This file owns only the RUN ORCHESTRATION (gates → spawn → submit →
//! settle); the reusable pieces live in submodules so both stay small as the
//! surface grows: [`schema`] is the codex output contract, [`event_log`] the
//! native-event JSONL, and [`drain`] the per-turn event pump.
//!
//! [`Policy`]: sakanacode_core::policy::Policy

mod drain;
mod event_log;
mod schema;

pub(crate) use drain::{without_pragmas, PragmaStream};

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use anyhow::{Context, Result};
use sakanacode_core::providers;
use sakanacode_core::session::store::SessionStore;
use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::cli::PermissionMode;
use crate::spawn::{self, ClientSettings};
use event_log::EventLog;
use schema::{outcome_word, turn_failed};

/// Headless run options.
pub struct Options {
    /// Emit codex-aligned JSON Lines instead of human text.
    pub json: bool,
    /// Write the final assistant message to this path if the run completes.
    pub output_last_message: Option<PathBuf>,
    /// The session index the run registers in.
    pub store: Arc<SessionStore>,
}

/// Run a single turn and exit. `Error` terminal → exit(1); `TurnAborted` →
/// exit(130); `TurnComplete` → exit(0). `prompt: None` reads the prompt from
/// stdin (the `echo "…" | sakana -p` shape).
///
/// In `--json` mode even pre-flight failures (no key, empty prompt, broken
/// engine) keep the contract: a `turn.failed` line on stdout, exit 1, stderr
/// silent.
pub async fn run(
    cwd: PathBuf,
    prompt: Option<String>,
    mode: PermissionMode,
    allow_network: bool,
    client: ClientSettings,
    engine: Option<String>,
    opts: Options,
) -> Result<()> {
    run_inner(cwd, prompt, mode, allow_network, client, engine, &opts)
        .await
        .map_err(|e| fail(e, opts.json))
}

/// End a headless run on an error it cannot recover from.
///
/// With `json`, prints a `turn.failed` line on stdout and exits the process
/// with code 1. Otherwise returns `error` for the caller to propagate.
pub fn fail(error: anyhow::Error, json: bool) -> anyhow::Error {
    if json {
        // The exit below skips `main`, which logs every other fatal error.
        log::error!("{error:#}");
        println!("{}", turn_failed(&format!("{error:#}")));
        std::process::exit(1);
    }
    error
}

async fn run_inner(
    cwd: PathBuf,
    prompt: Option<String>,
    mode: PermissionMode,
    allow_network: bool,
    client: ClientSettings,
    engine: Option<String>,
    opts: &Options,
) -> Result<()> {
    let prompt = match prompt {
        Some(p) if p != "-" => p,
        _ => read_stdin_prompt().await?,
    };
    // Headless runs fail on malformed project activation because there is no
    // interactive surface on which to report a degraded configuration.
    match crate::module::middleware_health(&cwd) {
        crate::module::MiddlewareHealth::Ok => {}
        crate::module::MiddlewareHealth::ConfigError(e) => {
            anyhow::bail!("cannot read middleware config: {e}");
        }
        crate::module::MiddlewareHealth::Broken(modules) => {
            anyhow::bail!("user middleware failed to load: {}", modules.join("; "));
        }
    }
    // Mirrors the middleware gate above; `--json` turns this into a
    // `turn.failed` line via the wrapper.
    let spawn::EngineChoice {
        builder: engine,
        label: engine_label,
    } = spawn::resolve_engine(engine.as_deref(), &cwd)?;
    let model = client.model.clone();
    let client = client
        .client()?
        .with_metadata([("client", "Sakana Code (headless)")])
        .with_client_name(&format!(
            "sakana-code-cli-headless/{}",
            crate::update::VERSION
        ))
        .with_retry();
    // Only for the model catalog; no picker reads the answer.
    drop(crate::tui::spawn_model_discovery());
    // The permission mode binds as the session policy at spawn — the same
    // seam the TUI and the GUI use.
    let mut convo = spawn::spawn(
        client,
        &cwd,
        mode,
        allow_network,
        engine,
        Arc::clone(&opts.store),
    );
    let mut log = EventLog::beside(convo.transcript_path());
    let mut out = tokio::io::stdout();

    // On stderr in either output mode: stdout stays the JSONL stream.
    let policy = spawn::policy_for(mode, &cwd, allow_network);
    if let Some(warning) = sakanacode_core::sandbox::warning(&policy) {
        eprintln!("warning: {warning}");
    }
    if opts.json {
        // codex `thread.started`, with the sakanacode record paths as extras.
        let header = json!({
            "type": "thread.started",
            "thread_id": convo.session_id(),
            "transcript": convo.transcript_path(),
            "events": log.path(),
        });
        let _ = out.write_all(header.to_string().as_bytes()).await;
        let _ = out.write_all(b"\n").await;
    } else {
        // The codex-style config block: what this run is, before it runs — so
        // a CI log always shows the model, sandbox, and workspace a surprise
        // came from.
        eprintln!("Sakana Code v{}", crate::update::VERSION);
        eprintln!("--------");
        eprintln!("workdir: {}", cwd.display());
        eprintln!("model: {model}");
        eprintln!("base url: {}", providers::active().resolved_base_url());
        eprintln!("engine: {engine_label}");
        eprintln!("sandbox: {}", mode_word(mode));
        let network = spawn::network_allowed(mode, allow_network);
        eprintln!("network: {}", if network { "allowed" } else { "denied" });
        eprintln!("session id: {}", convo.session_id());
        eprintln!("transcript: {}", convo.transcript_path().display());
        if let Some(path) = log.path() {
            eprintln!("events: {}", path.display());
        }
        eprintln!("--------");
        eprintln!("user");
        eprintln!("{prompt}");
        eprintln!("Sakana Code");
    }

    let sub_id = convo.submitter().user_input(prompt);
    let started = Instant::now();
    // First Ctrl-C interrupts the turn (drains to TurnAborted → exit 130);
    // a second one falls back to the OS default and kills the process.
    let interrupter = convo.submitter();
    tokio::spawn(async move {
        if tokio::signal::ctrl_c().await.is_ok() {
            interrupter.interrupt();
        }
    });
    let (mut exit_code, last_message, metrics) =
        drain::drain_turn(&mut convo, &sub_id, opts, &mut out, &mut log).await;

    // `-o/--output-last-message`: persist the final assistant text. A run that
    // did not complete leaves the file alone: its last message is an interim
    // step, and writing it would destroy an earlier run's result.
    if let Some(path) = opts.output_last_message.as_deref() {
        let skipped = match exit_code {
            0 if !last_message.is_empty() => None,
            0 => Some("no assistant message"),
            _ => Some("run did not complete"),
        };
        if let Some(reason) = skipped {
            if !opts.json {
                eprintln!("{reason}; {} not written", path.display());
            }
        } else if let Err(e) = write_last_message(&cwd, path, &last_message)
            .with_context(|| format!("writing last message to {}", path.display()))
        {
            log::error!("{e:#}");
            if opts.json {
                println!("{}", json!({"type": "error", "message": format!("{e:#}")}));
            } else {
                eprintln!("error: {e:#}");
            }
            exit_code = 1;
        }
    }

    // The metrics footer outlives the pipe (the log file holds the rest).
    // Silent in `--json`: `turn.completed` already carried the usage.
    if !opts.json {
        eprintln!("tokens used");
        eprintln!(
            "{}",
            metrics.footer(outcome_word(exit_code), started.elapsed().as_secs_f32())
        );
    }

    // Drop the conversation explicitly (cascades core shutdown) before exit.
    drop(convo);
    if exit_code != 0 {
        std::process::exit(exit_code);
    }
    Ok(())
}

/// The CLI's kebab name for a sandbox mode.
fn mode_word(mode: PermissionMode) -> &'static str {
    match mode {
        PermissionMode::ReadOnly => "read-only",
        PermissionMode::WorkspaceWrite => "workspace-write",
        PermissionMode::FullAccess => "full-access",
    }
}

/// Read the prompt from stdin (piped input), verbatim; empty input is an error.
async fn read_stdin_prompt() -> Result<String> {
    use std::io::IsTerminal;
    // An interactive terminal here means nothing is piped: reading would
    // block silently until Ctrl-D and look like a hang.
    anyhow::ensure!(
        !std::io::stdin().is_terminal(),
        "no prompt: pass one as an argument or pipe it in"
    );
    let mut buf = String::new();
    tokio::io::stdin()
        .read_to_string(&mut buf)
        .await
        .context("read prompt from stdin")?;
    anyhow::ensure!(!buf.trim().is_empty(), "no prompt: pass one or pipe it in");
    Ok(buf)
}

/// Write the final assistant message to `path` (resolved against `cwd` when
/// relative), creating parent directories.
fn write_last_message(cwd: &Path, path: &Path, text: &str) -> Result<()> {
    let file = if path.is_absolute() {
        path.to_path_buf()
    } else {
        cwd.join(path)
    };
    if let Some(parent) = file.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    std::fs::write(&file, text)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `-o` resolves relative paths against the workspace and creates parents.
    #[test]
    fn last_message_lands_relative_to_the_workspace() {
        let dir = std::env::temp_dir().join(format!("sakanacode-lastmsg-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        write_last_message(&dir, Path::new("out/reply.md"), "pong").unwrap();
        assert_eq!(
            std::fs::read_to_string(dir.join("out/reply.md")).unwrap(),
            "pong"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
