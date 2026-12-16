//! `@std/shell` — `bash`, run under the session's OS sandbox.

use std::path::Path;
mod shell_env;

use std::process::Stdio;
use std::sync::Arc;

use anyhow::Context;
use path_clean::PathClean;
use tokio::process::Command;

use super::BuiltinModule;
use crate::client::protocol::ToolSpec;
use crate::constants::tool::CAPTURE_MAX_BYTES;
use crate::ioutils::read_capped;
use crate::policy::Policy;
use crate::process_tree::ProcessTree;
use crate::sandbox;
use crate::tools::macros::define_tool;
use crate::tools::registry::ModuleSpec;
use crate::tools::tooldefs::{ToolImpl, ToolOutput};
use crate::tools::ToolCapability;

pub(super) struct ShellModule;

impl BuiltinModule for ShellModule {
    fn spec(&self) -> ModuleSpec {
        ModuleSpec::new(
            "@std/shell",
            "Shell",
            "Run shell commands inside the session sandbox.",
            true,
        )
    }

    fn tools(&self) -> Vec<(ToolSpec, Arc<ToolImpl>, Vec<ToolCapability>)> {
        vec![(
            bash_spec(),
            ToolImpl::from_async_fn(bash),
            vec![ToolCapability::ProcessExec],
        )]
    }
}

define_tool!(
    name = "bash",
    description = "Run a shell command and return its combined stdout/stderr and exit code.",
    args = {
        command: String => ( type = "string", description = "Shell command to execute." ),
        workdir: Option<String> => (
            type = "string",
            description = "Working directory for this command, relative to the session directory or absolute. Defaults to the session directory."
        ),
        timeout_ms: Option<u64> => (
            type = "integer",
            description = "Time limit in milliseconds (default 600000, i.e. 10 min; max 1800000, i.e. 30 min). On expiry the command is killed and reported as timed out."
        ),
    },
    required = ["command"],
    spec_fn = bash_spec,
    async fn bash(args, cwd, policy, cancel) {
        let workdir = args
            .workdir
            .map_or_else(|| cwd.clone(), |w| cwd.join(&w).clean());

        let started = std::time::Instant::now();
        // kill_on_drop: if cancel wins the select, the run future drops the child
        // and the OS process is killed instead of leaking past the interrupt.
        let mut child = sandboxed_bash(&policy, &workdir, &args.command)
            .await?
            .current_dir(&workdir)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .context("spawn bash")?;
        // So is everything bash started: the sandbox makes bash lead its own
        // process group, killed whole when `tree` drops.
        let tree = ProcessTree::of(&child);
        // Wall-clock limit: an unattended run (headless, benchmarks) must
        // never hang on a command that waits forever. The default is roomy
        // (10 min) so real work — builds, test suites, installs — completes;
        // the cap (30 min) is only the anti-hang backstop. Expiry is reported
        // in-band as the tool result, so the model can adapt and continue.
        let timeout =
            std::time::Duration::from_millis(args.timeout_ms.unwrap_or(600_000).min(1_800_000));
        let run = async {
            let stdout = child.stdout.take();
            let stderr = child.stderr.take();
            let (stdout, stderr) = tokio::join!(
                read_capped(stdout, CAPTURE_MAX_BYTES),
                read_capped(stderr, CAPTURE_MAX_BYTES),
            );
            anyhow::Ok((
                stdout.context("read stdout")?,
                stderr.context("read stderr")?,
                child.wait().await.context("bash")?,
            ))
        };
        let (stdout, stderr, status) = tokio::select! {
            _ = cancel.cancelled() => anyhow::bail!("cancelled"),
            res = tokio::time::timeout(timeout, run) => match res {
                Ok(r) => r?,
                // kill_on_drop reaps the child as the run future drops.
                Err(_) => anyhow::bail!("command timed out after {}s", timeout.as_secs()),
            },
        };
        tree.release();
        let code = status.code().unwrap_or(-1);
        Ok(ToolOutput {
            // Line 1 must stay `exit code N`: cli's transcript replay parses it.
            // Line 2 is `elapsed N.Ns`, timed from spawn so sandbox setup counts.
            output: format!(
                "exit code {code}\nelapsed {:.1}s\n{}{}",
                started.elapsed().as_secs_f64(),
                stdout.render("stdout"),
                stderr.render("stderr"),
            ),
            exit_code: Some(code),
            used: Vec::new(),
            images: Vec::new(),
            approval: None,
        })
    }
);

/// `bash -c command` in `workdir` under the session's OS sandbox.
async fn sandboxed_bash(policy: &Policy, workdir: &Path, command: &str) -> anyhow::Result<Command> {
    let mut cmd = sandbox::command(policy, workdir, "bash")?;

    // TODO: This is a very hacky way to check whether the code is running as a
    //       macOS app. We need a proper mechanism for passing runtime information
    //       so we can remove this hack.
    let is_tauri = std::env::var_os("__CFBundleIdentifier").as_deref()
        == Some(std::ffi::OsStr::new("ai.sakana.sakanacode"));
    if is_tauri {
        if let Some(env) = shell_env::get().await {
            env.apply(&mut cmd);
        }
    }
    cmd.arg("-c").arg(command);
    Ok(cmd)
}

#[cfg(test)]
mod tests {
    use super::super::testing::{cwd, nocancel, nopolicy, tool_args};
    use super::*;

    use std::path::Path;

    use tokio_util::sync::CancellationToken;

    use crate::agent::AgentState;
    use crate::client::LlmClient;
    use crate::process_tree::testing::{is_running, stops_running};

    #[tokio::test]
    #[ignore = "flaky test"]
    async fn bash_times_out_and_reports_in_band() {
        // No wall-clock assertion: `expect_err` IS the proof the limit cut
        // the wait — if the timeout mechanism broke, the command would run
        // to completion and return Ok. A clock bound only re-proved that
        // with a flake surface (a loaded CI runner stalled this task past
        // an earlier 5s bound).
        let err = bash(tool_args(
            r#"{"command":"sleep 120","timeout_ms":150}"#,
            &cwd(),
            &nopolicy(),
            &nocancel(),
            AgentState::test_default(LlmClient::new_null()),
        ))
        .await
        .expect_err("must time out");
        assert!(format!("{err:#}").contains("timed out after"));
    }

    /// The capture cap bounds retention per stream while every byte is still
    /// counted: the drop is announced in-band, and the other stream (stderr
    /// here) arrives intact.
    #[tokio::test]
    async fn bash_caps_captured_stdout_and_reports_dropped_bytes() {
        let out = bash(tool_args(
            r#"{"command":"yes | head -c 2000000; echo tail-err >&2"}"#,
            &cwd(),
            &nopolicy(),
            &nocancel(),
            AgentState::test_default(LlmClient::new_null()),
        ))
        .await
        .unwrap();
        assert_eq!(out.exit_code, Some(0));
        let dropped = 2_000_000 - CAPTURE_MAX_BYTES;
        assert!(out.output.contains(&format!(
            "[stdout capture capped: kept first {CAPTURE_MAX_BYTES} of 2000000 bytes, {dropped} bytes dropped]"
        )));
        assert!(out.output.contains("tail-err"));
        // Retained size is the cap plus small fixed overhead (exit-code line,
        // marker, stderr) — never the child's full 2MB.
        assert!(out.output.len() <= CAPTURE_MAX_BYTES + 256);
    }

    #[tokio::test]
    async fn bash_reports_nonzero_exit() {
        let r = bash(tool_args(
            r#"{"command":"exit 3"}"#,
            &cwd(),
            &nopolicy(),
            &nocancel(),
            AgentState::test_default(LlmClient::new_null()),
        ))
        .await
        .unwrap();
        assert_eq!(r.exit_code, Some(3));
    }

    #[tokio::test]
    async fn bash_reports_elapsed_time() {
        let r = bash(tool_args(
            r#"{"command":"sleep 0.3"}"#,
            &cwd(),
            &nopolicy(),
            &nocancel(),
            AgentState::test_default(LlmClient::new_null()),
        ))
        .await
        .unwrap();
        let secs: f64 = r
            .output
            .lines()
            .nth(1)
            .and_then(|line| line.strip_prefix("elapsed "))
            .and_then(|time| time.strip_suffix('s'))
            .and_then(|time| time.parse().ok())
            .unwrap_or_else(|| panic!("no elapsed line in {:?}", r.output));
        assert!(secs >= 0.3, "{secs}");
    }

    #[tokio::test]
    async fn bash_runs_in_cwd() {
        let dir = std::env::temp_dir();
        let r = bash(tool_args(
            r#"{"command":"pwd"}"#,
            &dir,
            &nopolicy(),
            &nocancel(),
            AgentState::test_default(LlmClient::new_null()),
        ))
        .await
        .unwrap();
        assert_eq!(r.exit_code, Some(0));
        // Lines 0-1 are the exit-code and elapsed header; pwd prints cwd next.
        // macOS symlinks /tmp -> /private/tmp, so compare canonical paths.
        let got = std::fs::canonicalize(r.output.lines().nth(2).unwrap()).unwrap();
        assert_eq!(got, std::fs::canonicalize(&dir).unwrap());
    }

    #[tokio::test]
    async fn bash_workdir_overrides_session_cwd() {
        let session = std::env::current_dir().unwrap();
        let sub = std::env::temp_dir().join(format!("sakanacode_wd_{}", std::process::id()));
        std::fs::create_dir_all(&sub).unwrap();
        // workdir is absolute here; relative would resolve against `session`.
        let args = format!(
            r#"{{"command":"pwd","workdir":{:?}}}"#,
            sub.to_str().unwrap()
        );
        let r = bash(tool_args(
            &args,
            &session,
            &nopolicy(),
            &nocancel(),
            AgentState::test_default(LlmClient::new_null()),
        ))
        .await
        .unwrap();
        let got = std::fs::canonicalize(r.output.lines().nth(2).unwrap()).unwrap();
        assert_eq!(got, std::fs::canonicalize(&sub).unwrap());
        let _ = std::fs::remove_dir_all(&sub);
    }

    #[tokio::test]
    async fn bash_cancel_aborts_without_waiting() {
        let cancel = CancellationToken::new();
        cancel.cancel(); // pre-cancelled: must not block on the sleep
        let err = bash(tool_args(
            r#"{"command":"sleep 30"}"#,
            &cwd(),
            &nopolicy(),
            &cancel,
            AgentState::test_default(LlmClient::new_null()),
        ))
        .await
        .unwrap_err();
        assert!(err.to_string().contains("cancelled"));
    }

    /// Args for a command that starts a background `sleep`, writes its pid to
    /// `pidfile`, then runs `then`.
    fn background_sleep(pidfile: &Path, then: &str, timeout_ms: u64) -> String {
        let command = format!("sleep 300 & echo $! > '{}'{then}", pidfile.display());
        serde_json::json!({ "command": command, "timeout_ms": timeout_ms }).to_string()
    }

    async fn read_pid(pidfile: &Path) -> u32 {
        for _ in 0..500 {
            if let Some(pid) = std::fs::read_to_string(pidfile)
                .ok()
                .and_then(|text| text.trim().parse().ok())
            {
                return pid;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        panic!("{} never named a pid", pidfile.display());
    }

    #[tokio::test]
    async fn bash_cancel_kills_what_the_command_started() {
        let dir = tempfile::tempdir().unwrap();
        let pidfile = dir.path().join("pid");
        let cancel = CancellationToken::new();
        let args = background_sleep(&pidfile, "; wait", 600_000);
        let (result, pid) = tokio::join!(
            bash(tool_args(
                &args,
                &cwd(),
                &nopolicy(),
                &cancel,
                AgentState::test_default(LlmClient::new_null()),
            )),
            async {
                let pid = read_pid(&pidfile).await;
                cancel.cancel();
                pid
            },
        );
        assert!(result.unwrap_err().to_string().contains("cancelled"));
        assert!(stops_running(pid), "background sleep {pid} survived cancel");
    }

    /// The background `sleep` keeps bash's stdout open, so the call only ends
    /// at the timeout, after bash itself has exited.
    #[tokio::test]
    async fn bash_timeout_kills_what_the_command_started() {
        let dir = tempfile::tempdir().unwrap();
        let pidfile = dir.path().join("pid");
        let args = background_sleep(&pidfile, "", 2_000);
        let err = bash(tool_args(
            &args,
            &cwd(),
            &nopolicy(),
            &nocancel(),
            AgentState::test_default(LlmClient::new_null()),
        ))
        .await
        .unwrap_err();
        assert!(format!("{err:#}").contains("timed out after"), "{err:#}");
        let pid = read_pid(&pidfile).await;
        assert!(
            stops_running(pid),
            "background sleep {pid} survived timeout"
        );
    }

    /// A finished command keeps what it started on purpose, such as a dev
    /// server, running.
    #[tokio::test]
    async fn bash_keeps_a_detached_process_when_the_command_finishes() {
        let out = bash(tool_args(
            r#"{"command":"nohup sleep 300 >/dev/null 2>&1 & echo $!"}"#,
            &cwd(),
            &nopolicy(),
            &nocancel(),
            AgentState::test_default(LlmClient::new_null()),
        ))
        .await
        .unwrap();
        let pid: u32 = out.output.lines().nth(2).unwrap().trim().parse().unwrap();
        assert!(is_running(pid), "{}", out.output);
        let _ = std::process::Command::new("kill")
            .arg(pid.to_string())
            .status();
    }

    #[tokio::test]
    async fn missing_argument_errors() {
        assert!(bash(tool_args(
            "{}",
            &cwd(),
            &nopolicy(),
            &nocancel(),
            AgentState::test_default(LlmClient::new_null())
        ))
        .await
        .is_err());
    }
}
