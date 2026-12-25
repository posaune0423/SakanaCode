//! sakana entrypoint — a THIN surface over sakanacode-core; this crate owns no
//! agent logic. Current surface:
//!   (none)             → interactive terminal UI (chat).
//!   resume [ID]        → reopen a past session; no id opens the picker.
//!                        `--fork` opens a copy of it instead.
//!   exec [PROMPT] / -p → one headless turn; prompt from stdin when piped.
//!   acp               → serve the Agent Client Protocol over stdio.
//!   login [--manual]   → store an API key on this machine.
//!   logout             → remove the stored API key.
//!   module list|check  → inspect middleware / validate Wasm (middleware + engine).
//!   module new|build   → scaffold / build Wasm plugins.
//!   doctor             → report the effective config + auth state.
//!   update / install   → self-update a release build / adopt one as the
//!                        self-updating install.
//!   show-third-party-licenses → page the license texts the release build
//!                        embedded (absent from other builds).
//!   show-license       → print the license texts to stdout.
//!   --engine <engine>  → agent loop: `builtin` or a wasm engine manifest,
//!                        imported exactly like the GUI's engine selector.

mod acp;
mod cli;
mod doctor;
mod headless;
mod history;
mod licenses;
mod logger;
mod module;
mod prefs;
mod promotion_credit;
mod sessions;
mod spawn;
mod tui;
mod update;
mod web_search;

pub(crate) mod build_constants {
    include!(concat!(env!("OUT_DIR"), "/build_constants.rs"));
}

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result};

use sakanacode_core::client::DEFAULT_MODEL;
use sakanacode_core::project_config::{global_config_path, load_runtime_section};
use sakanacode_core::session::store::SessionStore;
use sakanacode_core::{model_catalog, providers};

use cli::{Cli, Command, ModuleCmd};

fn main() -> Result<()> {
    // First: the sandbox may have started this run to become a command.
    sakanacode_core::sandbox::enter()?;
    // Before the runtime below starts its threads.
    tui::program_resume::take_token();
    // Parsed first: `--help` and `--version` exit here and leave no log line.
    let args = Cli::parse_args();
    logger::init();
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(run(args))
        .inspect_err(|error| log::error!("{error:#}"))
}

async fn run(args: Cli) -> Result<()> {
    providers::check()?;

    // Web search is on unless the flag or `[runtime.client] web_search =
    // false` in the user config turns it off.
    #[derive(Default, serde::Deserialize)]
    struct ClientConfig {
        web_search: Option<bool>,
    }
    let web_search = !args.no_web_search
        && global_config_path()
            .and_then(|path| load_runtime_section::<ClientConfig>(&path, "client").ok()?)
            .and_then(|config| config.web_search)
            .unwrap_or(true);
    let saved = prefs::load();
    let (model, effort, model_named) = resolve_model(
        [
            args.model.clone(),
            std::env::var("SAKANA_MODEL").ok(),
            saved.model,
        ],
        [
            args.effort.clone().filter(|e| !e.is_empty()),
            std::env::var("SAKANA_REASONING_EFFORT").ok(),
            saved.reasoning_effort.filter(|e| !e.trim().is_empty()),
        ],
        &model_catalog::model_ids(),
    );
    let client = spawn::ClientSettings {
        model,
        model_named,
        effort,
        web_search,
    };

    let mode = args.sandbox_mode();
    let allow_network = !args.deny_network;
    let engine = args.engine.clone();
    // `-p [PROMPT]` is the exec shorthand; clap rejects combining it with a
    // subcommand, so it never replaces one.
    let command = match args.prompt {
        Some(prompt) => Some(Command::Exec {
            prompt: Some(prompt),
        }),
        None => args.command,
    };
    let cwd = working_dir(args.cwd.as_deref()).map_err(|e| match command {
        Some(Command::Exec { .. }) => headless::fail(e, args.json),
        _ => e,
    })?;

    match command {
        Some(Command::Acp) => {
            acp::run(client, mode, allow_network, engine, open_store(false)).await
        }
        Some(Command::Exec { prompt }) => {
            headless::run(
                cwd,
                prompt,
                mode,
                allow_network,
                client,
                engine,
                headless::Options {
                    json: args.json,
                    output_last_message: args.output_last_message,
                    store: open_store(args.json),
                },
            )
            .await
        }
        Some(Command::Login { manual, browser }) => {
            // Browser flow by default; paste-a-key on `--manual`, when the
            // provider has no browser flow, or when no local browser can reach
            // this host and `--browser` does not force it.
            let no_browser_flow =
                !manual && !browser && providers::active().sakana_console_url().is_none();
            let no_browser_here = !manual && !browser && !no_browser_flow && browser_unavailable();
            if no_browser_here {
                eprintln!(
                    "No local browser here (SSH session or no display); using the paste-a-key flow.\n\
                     Pass `--browser` to use the browser flow anyway.\n"
                );
            }
            let extra =
                sakanacode_core::login::login(manual || no_browser_flow || no_browser_here).await?;
            if let Some(credit) = promotion_credit::PromotionCredit::from_callback(&extra) {
                eprintln!("{}", credit.grant_message(&jiff::tz::TimeZone::system()));
            }
            Ok(())
        }
        Some(Command::Logout) => logout(),
        Some(Command::Module { cmd }) => match cmd {
            ModuleCmd::List { verbose } => module::list(&cwd, verbose, args.json),
            ModuleCmd::Check { manifest } => module::check(&cwd, &manifest),
            ModuleCmd::New {
                name,
                kind,
                language,
                hooks,
                actions,
                rust_sdk_path,
            } => module::new_plugin(
                &cwd,
                &name,
                kind,
                language,
                &hooks,
                &actions,
                rust_sdk_path.as_deref(),
            ),
            ModuleCmd::Build {
                manifests,
                all,
                check,
            } => module::build_plugins(&cwd, &manifests, all, check),
        },
        Some(Command::Doctor) => {
            if let Some(path) = global_config_path() {
                load_runtime_section::<ClientConfig>(&path, "client").map_err(|error| {
                    anyhow::anyhow!("{} [runtime.client]: {error}", path.display())
                })?;
            }
            doctor::run(&cwd, mode, allow_network, &client, engine.as_deref()).await
        }
        Some(Command::Update) => update::update().await,
        Some(Command::Install) => update::install(),
        Some(Command::ShowLicense) => licenses::print().map_err(Into::into),
        #[cfg(has_third_party_licenses)]
        Some(Command::ShowThirdPartyLicenses) => licenses::show(),
        Some(Command::Resume {
            session,
            last,
            fork,
        }) => {
            let store = open_store(args.json);
            let resume = match resolve_resume(&store, &cwd, session.as_deref(), last)? {
                tui::Resume::Session(id) if fork => tui::Resume::Fork(id),
                resume => resume,
            };
            tui::run(cwd, mode, allow_network, client, engine, resume, store).await
        }
        // Default: the interactive terminal UI (chat), on a new session.
        None => {
            tui::run(
                cwd,
                mode,
                allow_network,
                client,
                engine,
                tui::Resume::Fresh,
                open_store(args.json),
            )
            .await
        }
    }
}

/// The folder to work in: `-C DIR`, else the current one.
///
/// Fails when `DIR` is missing, is not a folder, or cannot be read.
fn working_dir(dir: Option<&Path>) -> Result<PathBuf> {
    // Absolute either way: the sandbox changes root before it enters the
    // folder, where a relative `-C project` would name `/project`.
    let Some(dir) = dir else {
        let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        return Ok(std::path::absolute(&cwd).unwrap_or(cwd));
    };
    std::fs::read_dir(dir)
        .and_then(|_| {
            // On Windows `canonicalize` gives a `\\?\` path, and `cmd.exe`
            // cannot start in one.
            if cfg!(windows) {
                std::path::absolute(dir)
            } else {
                dir.canonicalize()
            }
        })
        .with_context(|| format!("cannot use folder {}", dir.display()))
}

/// The shared session index, opened only for a run that lists or records
/// sessions. A store that will not open must not stop the run, but a name or
/// listing kept only in memory should not pass for saved, so the fallback is
/// logged and said once on stderr (`--json` keeps stderr silent).
fn open_store(json: bool) -> Arc<SessionStore> {
    let store = SessionStore::default_path()
        .ok_or_else(|| anyhow::anyhow!("no home folder for $SAKANA_HOME"))
        .and_then(|path| SessionStore::open(&path))
        .unwrap_or_else(|e| {
            log::warn!("session index unavailable: {e:#}");
            if !json {
                eprintln!(
                    "session index unavailable ({e:#}); this run is not kept in the session list"
                );
            }
            SessionStore::in_memory()
        });
    Arc::new(store)
}

/// Turn `resume`'s arguments into the session the UI opens on.
///
/// Resolution happens HERE, before any screen setup, so an id that names
/// nothing fails in the shell with a message the user can read — rather than
/// inside a UI that would silently start a new session instead.
fn resolve_resume(
    store: &SessionStore,
    cwd: &Path,
    needle: Option<&str>,
    last: bool,
) -> Result<tui::Resume> {
    if let Some(needle) = needle {
        let session = sessions::resolve_session(store, cwd, needle).ok_or_else(|| {
            anyhow::anyhow!(
                "no session in {} matches {needle:?} \
                 (an ambiguous prefix counts as no match; `sakana resume` lists them)",
                cwd.display()
            )
        })?;
        return Ok(tui::Resume::Session(resumable(session)?));
    }
    if last {
        let latest = sessions::latest_session(store, cwd)
            .ok_or_else(|| anyhow::anyhow!("no past sessions in {} to resume", cwd.display()))?;
        return Ok(tui::Resume::Session(resumable(latest)?));
    }
    Ok(tui::Resume::Pick)
}

/// The session's id, or an error naming why it cannot be reopened.
///
/// The core's transcript reader is strict: one line it cannot parse and a
/// resume starts over with an empty context under the same id, appending to
/// the broken log. Better to say so and let the caller choose another than to
/// reopen a conversation that has quietly lost its memory.
fn resumable(session: sessions::SessionSummary) -> Result<String> {
    anyhow::ensure!(
        !session.transcript.damaged,
        "session {} has a damaged transcript: a line of \
         .sakana/sessions/{}.jsonl will not parse, so resuming it would start \
         over with an empty context. Run `sakana resume` to pick another.",
        session.label(),
        session.transcript.id
    );
    Ok(session.transcript.id)
}

/// Remove the stored API key and point at the console for server-side revocation.
/// True when the browser sign-in cannot finish on this machine: over SSH the
/// browser runs elsewhere, so the console page's loopback POST never reaches
/// this host; on Linux with no display there is no browser to open.
fn browser_unavailable() -> bool {
    no_local_browser(cfg!(target_os = "linux"), |key| {
        std::env::var_os(key).is_some_and(|v| !v.is_empty())
    })
}

fn no_local_browser(linux: bool, is_set: impl Fn(&str) -> bool) -> bool {
    is_set("SSH_CONNECTION")
        || is_set("SSH_TTY")
        || (linux && !is_set("DISPLAY") && !is_set("WAYLAND_DISPLAY"))
}

fn logout() -> Result<()> {
    if sakanacode_core::credentials::delete_api_key()? {
        eprintln!("Logged out. Key removed from this machine.");
        if let Some(console) = providers::active().sakana_console_url() {
            eprintln!("To revoke the key server-side, delete it at {console}/api-keys");
        }
    } else {
        eprintln!("Not logged in.");
    }
    Ok(())
}

/// The model for a run that neither the flag nor the environment names: the
/// saved `/model` pick, else the built-in default, each only while `listed`
/// offers it or is empty; else that list's first entry.
pub(crate) fn unnamed_model(saved: Option<&str>, listed: &[String]) -> String {
    let offered = |m: &&str| listed.is_empty() || listed.iter().any(|l| l == m);
    let model = [saved, Some(DEFAULT_MODEL)]
        .into_iter()
        .flatten()
        .find(offered);
    // An empty list offers the default, so `listed` has a first entry here.
    model.unwrap_or_else(|| &listed[0]).to_string()
}

/// The model, its reasoning effort, and whether the flag or the environment
/// named the model. Each comes from the first of the flag, the environment
/// and the saved `/model` pick to name one. No model falls back to
/// [`unnamed_model`] over `listed`, the cached model list; no effort to the
/// model's first offered level.
fn resolve_model(
    model: [Option<String>; 3],
    effort: [Option<String>; 3],
    listed: &[String],
) -> (String, Option<String>, bool) {
    let [flag, env, saved] = model.map(|m| m.filter(|m| !m.trim().is_empty()));
    let named = flag.or(env);
    let model_named = named.is_some();
    // The cached list can be older than the saved pick, so it never drops one.
    let model = named
        .or(saved)
        .unwrap_or_else(|| unnamed_model(None, listed));
    let offered = model_catalog::reasoning_efforts(&model);
    let effort = effort.into_iter().flatten().find(|e| !e.trim().is_empty());
    // An effort the model doesn't accept would fail every request, as a saved
    // pick can after switching providers; drop it for the model's first level.
    let effort = effort.filter(|effort| {
        let accepted = offered.contains(effort);
        if !accepted {
            let fallback = offered.first().map_or("none", String::as_str);
            let _ = writeln!(
                std::io::stderr(),
                "sakana: {model} doesn't take reasoning effort {effort}; using {fallback}"
            );
        }
        accepted
    });
    // Always explicit: `None` only for a model that offers no efforts.
    let effort = effort.or_else(|| offered.first().cloned());
    (model, effort, model_named)
}

#[cfg(test)]
mod tests {
    use super::{no_local_browser, resolve_model, unnamed_model, DEFAULT_MODEL};

    fn some(s: &str) -> Option<String> {
        Some(s.to_string())
    }

    /// Flag, then environment, then the saved pick; blanks are skipped.
    #[test]
    fn the_model_comes_from_the_first_source_that_names_one() {
        let model = |sources| resolve_model(sources, [None, None, None], &[]).0;
        assert_eq!(model([some("flag"), some("env"), some("saved")]), "flag");
        assert_eq!(model([None, some("env"), some("saved")]), "env");
        assert_eq!(model([some(""), some("  "), some("saved")]), "saved");
        assert_eq!(model([None, None, None]), DEFAULT_MODEL);
    }

    #[test]
    fn no_named_model_takes_the_default_the_list_offers_else_its_first() {
        let model = |named, listed: [&str; 2]| {
            let listed = listed.map(String::from);
            resolve_model([named, None, None], [None, None, None], &listed).0
        };
        assert_eq!(model(None, ["first", DEFAULT_MODEL]), DEFAULT_MODEL);
        assert_eq!(model(None, ["first", "second"]), "first");
        // The list never overrides a named model.
        assert_eq!(model(some("flag"), ["first", "second"]), "flag");
    }

    #[test]
    fn a_cached_list_never_drops_a_saved_model() {
        let listed = ["first".to_string()];
        let model = |sources| resolve_model(sources, [None, None, None], &listed).0;
        assert_eq!(model([None, None, some("saved")]), "saved");
        assert_eq!(model([None, some("env"), some("saved")]), "env");
    }

    #[test]
    fn an_unnamed_model_is_one_the_list_offers() {
        let model = |saved, listed: &[&str]| {
            let listed = listed.iter().map(|m| m.to_string()).collect::<Vec<_>>();
            unnamed_model(saved, &listed)
        };
        assert_eq!(model(Some("saved"), &[]), "saved");
        assert_eq!(model(Some("saved"), &["first", "saved"]), "saved");
        assert_eq!(model(Some("saved"), &["first", "second"]), "first");
        assert_eq!(
            model(Some("saved"), &["first", DEFAULT_MODEL]),
            DEFAULT_MODEL
        );
        assert_eq!(model(None, &[]), DEFAULT_MODEL);
    }

    #[test]
    fn only_the_flag_and_the_environment_name_a_model() {
        let named = |sources| resolve_model(sources, [None, None, None], &[]).2;
        assert!(named([some("flag"), None, None]));
        assert!(named([some(" "), some("env"), None]));
        assert!(!named([None, some(""), some("saved")]));
    }

    #[test]
    fn the_effort_follows_the_same_order_and_must_suit_the_model() {
        let model = "fugu-ultra";
        let offered = sakanacode_core::model_catalog::reasoning_efforts(model);
        let (first, last) = (offered[0].as_str(), offered[offered.len() - 1].as_str());
        let effort = |sources| resolve_model([some(model), None, None], sources, &[]).1;
        assert_eq!(
            effort([some(first), some(last), None]).as_deref(),
            Some(first)
        );
        assert_eq!(effort([None, None, some(last)]).as_deref(), Some(last));
        // No source names one: the model's first level, never an omitted field.
        assert_eq!(effort([None, None, None]).as_deref(), Some(first));
        // Blanks are skipped like an unset source.
        assert_eq!(effort([None, some(""), some(last)]).as_deref(), Some(last));
        // One the model does not take falls back to the first level.
        assert_eq!(
            effort([some("no-such-effort"), None, None]).as_deref(),
            Some(first)
        );
    }

    #[test]
    fn ssh_or_displayless_linux_has_no_local_browser() {
        let env = |set: &'static [&'static str]| move |key: &str| set.contains(&key);
        assert!(no_local_browser(false, env(&["SSH_CONNECTION"])));
        assert!(no_local_browser(true, env(&["SSH_TTY", "DISPLAY"])));
        assert!(no_local_browser(true, env(&[])));
        assert!(!no_local_browser(true, env(&["WAYLAND_DISPLAY"])));
        assert!(!no_local_browser(true, env(&["DISPLAY"])));
        // macOS and Windows have no display variable to check.
        assert!(!no_local_browser(false, env(&[])));
    }
}
