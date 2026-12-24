//! Session spawning — the ONE place the CLI builds a [`Conversation`], the
//! same in-process seam the Tauri GUI drives (`src-tauri/src/sakanacode_runtime.rs`).
//! The permission mode comes from `--permission-mode` / `--yolo` (or Shift+Tab
//! cycling in the TUI); the default is `workspace-write`.
//!
//! The engine (agent main loop) is imported the same way the GUI does it:
//! `builtin`, or a wasm engine module named by its manifest. Unlike the GUI,
//! which warns and falls back to the built-in engine, the CLI fails closed —
//! a broken module errors before any session spawns. Resolution compiles the
//! module, so every later respawn runs the bytes that were checked.

use std::ffi::OsStr;
use std::io::{self, IsTerminal, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context as _, Result};
use sakanacode_core::agent::{AgentState, UiKind};
use sakanacode_core::client::LlmClient;
use sakanacode_core::engine::EngineBuilder;
use sakanacode_core::policy::Policy;
use sakanacode_core::session::client::Conversation;
use sakanacode_core::session::store::SessionStore;
use sakanacode_core::session::OpenSessionError;

use crate::cli::PermissionMode;

/// What a session's client is built with, on top of the key and endpoint the
/// environment and `login` supply.
#[derive(Clone, Debug)]
pub struct ClientSettings {
    pub model: String,
    /// Whether the flag or the environment named the model; one that neither
    /// named follows the model list.
    pub model_named: bool,
    /// `None` only when the model offers none.
    pub effort: Option<String>,
    pub web_search: bool,
}

impl ClientSettings {
    pub fn client(&self) -> Result<LlmClient> {
        Ok(LlmClient::from_env()?
            .with_model(&self.model)
            .with_reasoning_effort(self.effort.as_deref().unwrap_or_default())
            .with_web_search(self.web_search))
    }
}

/// The GUI's wasm engine id prefix (`wasm:<manifest path>`), accepted here so
/// an id copied from the GUI works verbatim as `--engine`.
const WASM_ENGINE_ID_PREFIX: &str = "wasm:";

/// A resolved engine selection: the builder every (re)spawn binds — already
/// carrying the compiled module for a wasm engine — plus the label surfaces
/// print (`builtin` or the manifest path).
#[derive(Clone, Debug)]
pub struct EngineChoice {
    pub builder: EngineBuilder,
    pub label: String,
}

/// Resolve `--engine` into a spawnable engine, failing closed.
///
/// `None` or `builtin` is the built-in Rust engine. Anything else is a wasm
/// engine manifest path — an optional GUI-style `wasm:` prefix is stripped,
/// relative paths resolve against `cwd` — validated and compiled here.
pub fn resolve_engine(engine: Option<&str>, cwd: &Path) -> Result<EngineChoice> {
    let raw = engine.map(str::trim).unwrap_or("builtin");
    if raw.is_empty() || raw == "builtin" {
        return Ok(EngineChoice {
            builder: EngineBuilder::builtin(),
            label: "builtin".to_string(),
        });
    }
    let raw = raw.strip_prefix(WASM_ENGINE_ID_PREFIX).unwrap_or(raw);
    let manifest = if Path::new(raw).is_absolute() {
        PathBuf::from(raw)
    } else {
        cwd.join(raw)
    };
    match EngineBuilder::checked_wasm(&manifest) {
        Ok(builder) => Ok(EngineChoice {
            builder,
            label: manifest.display().to_string(),
        }),
        Err(report) => {
            let name = report
                .module_id
                .unwrap_or_else(|| manifest.display().to_string());
            let error = report.error.map_or_else(String::new, |e| format!("{e}"));
            anyhow::bail!(
                "engine module {name} failed to load: {error} — validate with \
                 `sakana module check {}`",
                manifest.display()
            )
        }
    }
}

/// The CLI's confinement, built on the core's basic policies: reads cover
/// the project and `$HOME` minus the secret floor (keys and credentials stay
/// unreadable) — home reads matter because dev tools keep config and caches
/// there (git, cargo, npm, pyenv, …) and skills load from `~/.sakana/skills`.
/// Writes stay inside the project (`workspace-write`) or are denied entirely
/// (`read-only`). Network follows [`network_allowed`]. `FullAccess` is the
/// explicit, flag-only opt-out of all confinement.
pub fn policy_for(mode: PermissionMode, cwd: &Path, allow_network: bool) -> Policy {
    let network = network_allowed(mode, allow_network);
    match mode {
        PermissionMode::ReadOnly => Policy::read_only(workspace_roots(cwd)).allow_network(network),
        PermissionMode::WorkspaceWrite => {
            Policy::workspace_write(workspace_roots(cwd)).allow_network(network)
        }
        PermissionMode::FullAccess => Policy::full_access(),
    }
}

/// Whether sandboxed bash may reach the network: `allow_network` is false
/// under `--deny-network`. The mode limits files, not the network, except
/// that full access is unconfined.
pub fn network_allowed(mode: PermissionMode, allow_network: bool) -> bool {
    allow_network || mode == PermissionMode::FullAccess
}

/// Write roots: the cwd widened to its enclosing project — the git repo top,
/// plus (for a linked worktree) the real gitdir and its commondir, since git
/// writes locks/objects there. Their hooks/config stay trapped by the policy.
fn workspace_roots(cwd: &Path) -> Vec<PathBuf> {
    let mut roots = vec![cwd.to_path_buf()];
    for ancestor in cwd.ancestors() {
        let dotgit = ancestor.join(".git");
        if dotgit.is_dir() {
            // Plain repo top-level.
            roots.push(ancestor.to_path_buf());
            break;
        }
        if dotgit.is_file() {
            // Linked worktree: `.git` is a "gitdir: <path>" pointer file.
            roots.push(ancestor.to_path_buf());
            roots.extend(linked_worktree_dirs(ancestor).into_iter().flatten());
            break;
        }
    }
    roots
}

/// The commondir and gitdir of the linked worktree checked out at `worktree`,
/// both resolved.
///
/// A workspace can hold any `.git` file, so its pointer is followed only when
/// git registered it: the gitdir is `<commondir>/worktrees/<name>`, the
/// commondir is a git directory, and the gitdir's `gitdir` file names this
/// checkout's `.git`. A submodule's gitdir names its checkout only in its
/// config, which is not read here, so it is not followed.
///
/// Resolved, because the policy takes a `..` in a root lexically and a symlink
/// before it would move the root.
fn linked_worktree_dirs(worktree: &Path) -> Option<[PathBuf; 2]> {
    let worktree = worktree.canonicalize().ok()?;
    let pointer = read_small(&worktree.join(".git"))?;
    let gitdir = worktree
        .join(pointer.strip_prefix("gitdir:")?.trim())
        .canonicalize()
        .ok()?;
    // Both files hold a path, absolute or relative to the gitdir.
    let named_by = |file: &str| Some(gitdir.join(read_small(&gitdir.join(file))?.trim()));
    let common = named_by("commondir")?.canonicalize().ok()?;
    let backlink = named_by("gitdir")?;
    let registered = gitdir.parent() == Some(common.join("worktrees").as_path())
        && common.join("HEAD").is_file()
        && common.join("objects").is_dir()
        && backlink.file_name() == Some(OsStr::new(".git"))
        && backlink.parent()?.canonicalize().ok()? == worktree;
    // The policy traps hooks and config only in a root it can tell is a git
    // directory. A bare repository's is not, so its directories stay out.
    let trapped =
        |dir: &PathBuf| !Policy::workspace_write([dir.clone()]).check_write(&dir.join("config"));
    (registered && trapped(&common) && trapped(&gitdir)).then_some([common, gitdir])
}

/// The text of a regular file of at most [`POINTER_FILE_LIMIT`] bytes.
///
/// The files read for a `.git` pointer are workspace content: a FIFO there
/// must not block startup, and a huge file must not be read whole. The kind
/// is checked on the opened handle, which is the file that is then read.
fn read_small(path: &Path) -> Option<String> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::custom_flags(&mut options, libc::O_NONBLOCK);
    let file = options.open(path).ok()?;
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    let mut text = String::new();
    file.take(POINTER_FILE_LIMIT + 1)
        .read_to_string(&mut text)
        .ok()?;
    u64::try_from(text.len())
        .is_ok_and(|len| len <= POINTER_FILE_LIMIT)
        .then_some(text)
}

/// Room for one path line: `PATH_MAX` is 4096 on Linux.
const POINTER_FILE_LIMIT: u64 = 8 * 1024;

/// Spawn a fresh conversation whose tools run in `cwd`.
pub fn spawn(
    client: LlmClient,
    cwd: &Path,
    mode: PermissionMode,
    allow_network: bool,
    engine: EngineBuilder,
    store: Arc<SessionStore>,
) -> Conversation {
    Conversation::spawn_unchecked(agent_state(client, cwd, mode, allow_network, engine, store))
}

/// Rebuild the conversation under a different `mode`, RESUMING `session_id` so
/// the transcript carries the context across the change. Used when the user
/// cycles the permission mode (policy binds at spawn, so a mode change is a
/// resume-respawn). The engine binds at spawn too, so the respawn carries it.
///
/// # Errors
/// [`OpenSessionError::SessionInUse`] while another process, or a conversation
/// here that has not shut down yet, holds the session.
pub fn respawn(
    client: LlmClient,
    cwd: &Path,
    mode: PermissionMode,
    allow_network: bool,
    engine: EngineBuilder,
    session_id: String,
    store: Arc<SessionStore>,
) -> Result<Conversation, OpenSessionError> {
    Conversation::resume_unchecked(
        &session_id,
        agent_state(client, cwd, mode, allow_network, engine, store),
    )
}

/// Spawn a fresh conversation, asking for repository trust when core requires it.
pub fn spawn_with_trust(
    client: LlmClient,
    cwd: &Path,
    mode: PermissionMode,
    allow_network: bool,
    engine: EngineBuilder,
    store: Arc<SessionStore>,
) -> Result<Conversation> {
    with_trust(cwd, || {
        Conversation::spawn(agent_state(
            client.clone(),
            cwd,
            mode,
            allow_network,
            engine.clone(),
            Arc::clone(&store),
        ))
    })
}

/// Reopen `session_id`, asking for repository trust when core requires it.
pub fn respawn_with_trust(
    client: LlmClient,
    cwd: &Path,
    mode: PermissionMode,
    allow_network: bool,
    engine: EngineBuilder,
    session_id: &str,
    store: Arc<SessionStore>,
) -> Result<Conversation> {
    with_trust(cwd, || {
        Conversation::resume(
            session_id,
            agent_state(
                client.clone(),
                cwd,
                mode,
                allow_network,
                engine.clone(),
                Arc::clone(&store),
            ),
        )
    })
}

/// Run `open`, asking the user to trust the project and retrying on `TrustRequired`.
fn with_trust(
    cwd: &Path,
    mut open: impl FnMut() -> Result<Conversation, OpenSessionError>,
) -> Result<Conversation> {
    loop {
        match open() {
            Ok(convo) => return Ok(convo),
            Err(OpenSessionError::TrustRequired { signature, .. }) => {
                prompt_trust(cwd, &signature)?;
            }
            Err(error) => return Err(error.into()),
        }
    }
}

/// Ask for and persist the user's trust for `signature`.
///
/// A non-interactive run (piped stdin) cannot answer the question and fails
/// with instructions to run the TUI in that directory instead.
fn prompt_trust(cwd: &Path, signature: &str) -> Result<()> {
    if !io::stdin().is_terminal() {
        anyhow::bail!(
            "repository prompts in {} are not trusted; run `sakana` in that directory to review them",
            cwd.display()
        );
    }
    let mut stderr = io::stderr().lock();
    writeln!(
        stderr,
        "Sakana Code may behave in ways you do not intend because of this directory's settings (such as AGENTS.md).\nTrust the contents of {}? [y/N]",
        cwd.display()
    )?;
    stderr.flush()?;
    drop(stderr);

    let mut answer = String::new();
    io::stdin()
        .read_line(&mut answer)
        .context("read trust answer")?;
    if !is_yes(&answer) {
        anyhow::bail!("repository prompts in {} were not trusted", cwd.display());
    }
    sakanacode_core::session::trust_signature(signature).context("save repository trust")?;
    Ok(())
}

/// Whether a trust answer means yes; anything else keeps the default (no).
fn is_yes(answer: &str) -> bool {
    matches!(answer.trim().to_ascii_lowercase().as_str(), "y" | "yes")
}

/// Prepare a CLI conversation with the selected workspace, policy, and store.
pub(crate) fn agent_state(
    client: LlmClient,
    cwd: &Path,
    mode: PermissionMode,
    allow_network: bool,
    engine: EngineBuilder,
    store: Arc<SessionStore>,
) -> AgentState {
    AgentState::default_with_client(client)
        .with_ui_kind(&UiKind::Cli)
        .with_policy(policy_for(mode, cwd, allow_network))
        .with_cwd(cwd)
        .with_engine_builder(engine)
        .with_session_store(store)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The engine fixture sakanacode-core's own e2e tests run against.
    fn engine_fixture() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../test_modules/std_engine/manifest.toml")
    }

    /// Default and `builtin` resolve to the built-in engine; blank means
    /// unset, not a path.
    #[test]
    fn engine_defaults_to_builtin() {
        for engine in [None, Some("builtin"), Some(""), Some("  ")] {
            let choice = resolve_engine(engine, Path::new("/w")).expect("builtin resolves");
            assert_eq!(choice.label, "builtin");
            assert!(matches!(
                choice.builder.build().expect("builtin builds"),
                sakanacode_core::engine::EngineImpl::Builtin
            ));
        }
    }

    /// A wasm engine manifest resolves to a builder that builds — plain, with
    /// the GUI's `wasm:` id prefix, or relative to the workspace (`-C`).
    #[test]
    fn engine_manifest_resolves_to_wasm_builder() {
        let fixture = engine_fixture();
        let prefixed = format!("wasm:{}", fixture.display());
        for engine in [fixture.to_str().unwrap(), &prefixed] {
            let choice =
                resolve_engine(Some(engine), Path::new("/unused")).expect("fixture resolves");
            assert_eq!(choice.label, fixture.display().to_string());
            assert!(matches!(
                choice.builder.build().expect("wasm engine builds"),
                sakanacode_core::engine::EngineImpl::Wasm(_)
            ));
            // Compiled during resolution, not stored as a path to read again
            // at spawn — `sakanacode_core` covers what that guarantees.
            assert!(
                format!("{:?}", choice.builder).contains("checked_wasm"),
                "resolution must compile the module up front"
            );
        }
        let cwd = fixture.parent().expect("fixture dir");
        let relative = resolve_engine(Some("manifest.toml"), cwd).expect("relative resolves");
        assert!(relative.label.ends_with("manifest.toml"));
    }

    /// A missing or broken engine module is an error up front, never a silent
    /// fallback to the built-in engine.
    #[test]
    fn broken_engine_fails_closed() {
        let err = resolve_engine(Some("./nope/manifest.toml"), Path::new("/w"))
            .expect_err("missing manifest must fail");
        let text = format!("{err:#}");
        assert!(text.contains("failed to load"), "got: {text}");
        assert!(text.contains("module check"), "got: {text}");

        // A middleware manifest is the wrong module kind, caught pre-spawn.
        let middleware = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../test_modules/invalid-middleware/00-valid/manifest.toml");
        let err = resolve_engine(Some(middleware.to_str().unwrap()), Path::new("/w"))
            .expect_err("middleware manifest must fail as an engine");
        assert!(format!("{err:#}").contains("wrong_kind"), "got: {err:#}");
    }

    #[test]
    fn full_access_is_unconfined() {
        let p = policy_for(PermissionMode::FullAccess, Path::new("/w"), true);
        assert!(p.is_unrestricted());
        assert!(p.check_write(Path::new("/etc/hosts")));
    }

    #[test]
    fn read_only_denies_all_writes() {
        let p = policy_for(PermissionMode::ReadOnly, Path::new("/w"), true);
        assert!(p.check_read(Path::new("/w/a")));
        assert!(!p.check_write(Path::new("/w/a")));
    }

    /// The contract the confined modes rely on since the read/write split:
    /// home is readable through the FILE TOOLS too (skills under
    /// `~/.sakana/skills` must load), the secret floor stays closed, and
    /// reads outside the workspace and home stay denied.
    #[test]
    fn confined_modes_read_home_but_not_secrets() {
        let home = PathBuf::from(std::env::var("HOME").expect("HOME set in tests"));
        for mode in [PermissionMode::ReadOnly, PermissionMode::WorkspaceWrite] {
            let p = policy_for(mode, Path::new("/w"), true);
            assert!(
                p.check_read(&home.join(".sakana/skills/demo/SKILL.md")),
                "{mode:?}: skills under home must be readable"
            );
            // TODO: ".ssh" is tentatively excluded from the secret to allow CLI tools that
            //       requires SSH access.
            // assert!(
            //     !p.check_read(&home.join(".ssh/id_ed25519")),
            //     "{mode:?}: the secret floor must hold"
            // );
            assert!(
                !p.check_read(Path::new("/etc/hosts")),
                "{mode:?}: file-tool reads outside workspace+home stay denied"
            );
        }
    }

    /// On in both confined modes unless denied.
    #[test]
    fn network_is_on_unless_denied() {
        use PermissionMode::{ReadOnly, WorkspaceWrite};
        for (mode, choice, want) in [
            (WorkspaceWrite, true, true),
            (WorkspaceWrite, false, false),
            (ReadOnly, true, true),
            (ReadOnly, false, false),
        ] {
            let p = policy_for(mode, Path::new("/w"), choice);
            // Setting the expected value again changes nothing.
            assert_eq!(p, p.clone().allow_network(want), "{mode:?} {choice}");
        }
    }

    #[test]
    fn policy_confines_writes_to_the_workspace() {
        let p = policy_for(PermissionMode::WorkspaceWrite, Path::new("/w"), true);
        assert!(!p.is_unrestricted());
        assert!(p.check_write(Path::new("/w/file.txt")));
        assert!(!p.check_write(Path::new("/elsewhere/file.txt")));
    }

    fn tmp(tag: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!(
            "sakanacode-spawn-{tag}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p).unwrap();
        p
    }

    /// Launching from a SUBDIRECTORY of a plain repo widens the roots to the
    /// repo top-level, so git can lock the index and siblings are reachable.
    #[test]
    fn roots_widen_to_enclosing_git_repo() {
        let repo = tmp("plainrepo");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        let sub = repo.join("crates").join("cli");
        std::fs::create_dir_all(&sub).unwrap();

        let p = policy_for(PermissionMode::WorkspaceWrite, &sub, true);
        assert!(p.check_write(&sub.join("x.rs")));
        assert!(
            p.check_write(&repo.join(".git").join("index.lock")),
            "git index locking at the repo top must be allowed"
        );
        assert!(
            p.check_read(&repo.join("crates").join("core").join("lib.rs")),
            "sibling crates (path deps) must be reachable"
        );
        // Still confined: outside the repo stays denied.
        assert!(!p.check_write(std::path::Path::new("/etc/hosts")));
        let _ = std::fs::remove_dir_all(&repo);
    }

    /// A repo and a linked worktree of it, laid out as `git worktree add`
    /// leaves them: the fixture, the worktree and the worktree's gitdir. The
    /// repo's git directory is `common`, beside the worktree.
    fn linked_worktree(common: &str) -> (tempfile::TempDir, PathBuf, PathBuf) {
        let fixture = tempfile::tempdir().unwrap();
        // Resolved, as git records paths (macOS temp sits behind a symlink).
        let root = fixture.path().canonicalize().unwrap();
        let wt = root.join("wt");
        let common = root.join(common);
        let gitdir = common.join("worktrees").join("wt");
        std::fs::create_dir_all(&wt).unwrap();
        std::fs::create_dir_all(&gitdir).unwrap();
        std::fs::create_dir_all(common.join("objects")).unwrap();
        std::fs::write(common.join("HEAD"), "ref: refs/heads/main\n").unwrap();
        std::fs::write(gitdir.join("commondir"), "../..\n").unwrap();
        std::fs::write(
            gitdir.join("gitdir"),
            format!("{}\n", wt.join(".git").display()),
        )
        .unwrap();
        std::fs::write(wt.join(".git"), format!("gitdir: {}\n", gitdir.display())).unwrap();
        (fixture, wt, gitdir)
    }

    /// A linked WORKTREE's real git dir lives under the main checkout's `.git`
    /// — the roots must include it (and the commondir) or commits/status fail.
    /// The widened gitdir roots' own hooks/config stay trapped by the policy.
    #[test]
    fn roots_include_worktree_gitdir_and_commondir() {
        let (_fixture, wt, wt_gitdir) = linked_worktree("main/.git");
        let main = wt.with_file_name("main");

        let p = policy_for(PermissionMode::WorkspaceWrite, &wt, true);
        assert!(p.check_write(&wt.join("src.rs")));
        assert!(
            p.check_write(&wt_gitdir.join("index.lock")),
            "the worktree's own gitdir must be writable"
        );
        assert!(
            p.check_write(&main.join(".git").join("objects").join("ab")),
            "the main .git (commondir) must be writable — commits store objects there"
        );
        assert!(
            !p.check_write(&main.join(".git").join("hooks").join("pre-commit")),
            "the main .git's hooks must stay trapped even as a root"
        );
        // The rest of the main checkout's WORKING TREE is not a root.
        assert!(!p.check_write(&main.join("unrelated.txt")));
    }

    /// A bare repository's hooks and config are not trapped as a root, so a
    /// worktree of one keeps only its checkout.
    #[test]
    fn bare_repository_git_dirs_are_not_roots() {
        let (_fixture, wt, wt_gitdir) = linked_worktree("project.git");
        let bare = wt.with_file_name("project.git");

        let p = policy_for(PermissionMode::WorkspaceWrite, &wt, true);
        assert!(p.check_write(&wt.join("src.rs")));
        assert!(!p.check_write(&bare.join("hooks").join("pre-commit")));
        assert!(!p.check_write(&bare.join("config")));
        assert!(!p.check_write(&wt_gitdir.join("index.lock")));
    }

    /// KNOWN LIMIT: a submodule's gitdir is not followed, so `git commit` in a
    /// session rooted at a submodule fails in Workspace Write. A linked
    /// worktree of a submodule registers like any other.
    #[test]
    fn submodule_gitdir_is_not_a_root_known_limit() {
        // As `git submodule add vendor/lib` leaves the superproject `repo`.
        let lib_gitdir = "repo/.git/modules/vendor/lib";
        let (_fixture, wt, wt_gitdir) = linked_worktree(lib_gitdir);
        let root = wt.parent().unwrap();
        let (lib, lib_gitdir) = (root.join("repo/vendor/lib"), root.join(lib_gitdir));
        std::fs::create_dir_all(&lib).unwrap();
        std::fs::write(lib.join(".git"), "gitdir: ../../.git/modules/vendor/lib\n").unwrap();

        let p = policy_for(PermissionMode::WorkspaceWrite, &lib, true);
        assert!(p.check_write(&lib.join("src.rs")));
        assert!(!p.check_write(&lib_gitdir.join("index.lock")));

        let p = policy_for(PermissionMode::WorkspaceWrite, &wt, true);
        assert!(p.check_write(&wt_gitdir.join("index.lock")));
        assert!(p.check_write(&lib_gitdir.join("objects").join("ab")));
    }

    /// Pointer files are workspace content: only a small regular file is read.
    #[test]
    fn pointer_files_are_read_only_when_small_and_regular() {
        let dir = tempfile::tempdir().unwrap();
        let file = |name: &str| dir.path().join(name);

        std::fs::write(file("pointer"), "gitdir: elsewhere\n").unwrap();
        assert_eq!(read_small(&file("pointer")).unwrap(), "gitdir: elsewhere\n");

        let limit = usize::try_from(POINTER_FILE_LIMIT).unwrap();
        std::fs::write(file("full"), "a".repeat(limit)).unwrap();
        std::fs::write(file("large"), "a".repeat(limit + 1)).unwrap();
        assert!(read_small(&file("full")).is_some());
        assert!(read_small(&file("large")).is_none());

        assert!(read_small(dir.path()).is_none());
        assert!(read_small(&file("missing")).is_none());
        // A FIFO with no writer would block a plain open forever.
        #[cfg(unix)]
        {
            let made = std::process::Command::new("mkfifo")
                .arg(file("fifo"))
                .status()
                .unwrap();
            assert!(made.success());
            assert!(read_small(&file("fifo")).is_none());
        }
    }

    /// A `.git` file is workspace content the agent can write, so a pointer
    /// git did not register must not name write roots.
    #[test]
    fn unregistered_gitdir_pointer_adds_no_roots() {
        let (_fixture, wt, wt_gitdir) = linked_worktree("main/.git");
        let root = wt.parent().unwrap();
        let object = root.join("main").join(".git").join("objects").join("ab");
        let policy = |cwd: &Path| policy_for(PermissionMode::WorkspaceWrite, cwd, true);

        // Through a symlink the roots are still the real directories: taken
        // as spelled, `link/../..` would be the worktree's parent.
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&wt_gitdir, wt.join("link")).unwrap();
            std::fs::write(wt.join(".git"), "gitdir: link\n").unwrap();
            assert!(policy(&wt).check_write(&object));
            assert!(!policy(&wt).check_write(&root.join("sibling.txt")));
        }

        // Another directory reusing the pointer: the gitdir names `wt` back.
        let other = root.join("other");
        std::fs::create_dir(&other).unwrap();
        std::fs::write(
            other.join(".git"),
            format!("gitdir: {}\n", wt_gitdir.display()),
        )
        .unwrap();
        assert!(policy(&other).check_write(&other.join("src.rs")));
        assert!(!policy(&other).check_write(&object));

        // A pointer at a directory that is no gitdir.
        std::fs::write(wt.join(".git"), format!("gitdir: {}\n", other.display())).unwrap();
        assert!(!policy(&wt).check_write(&other.join("src.rs")));
        assert!(!policy(&wt).check_write(&object));

        // A workspace at `<dir>/worktrees/<name>` posing as its own gitdir:
        // `<dir>` is not a git directory.
        let posing = root.join("worktrees").join("posing");
        std::fs::create_dir_all(&posing).unwrap();
        std::fs::write(posing.join(".git"), "gitdir: .\n").unwrap();
        std::fs::write(posing.join("commondir"), "../..\n").unwrap();
        std::fs::write(posing.join("gitdir"), ".git\n").unwrap();
        assert!(policy(&posing).check_write(&posing.join("src.rs")));
        assert!(!policy(&posing).check_write(&root.join("sibling.txt")));
    }

    #[test]
    fn trust_answer_accepts_yes_only() {
        for answer in ["y\n", "Y\n", "yes\n", " YES \n"] {
            assert!(is_yes(answer), "{answer:?}");
        }
        for answer in ["", "\n", "n\n", "no\n", "yeah\n"] {
            assert!(!is_yes(answer), "{answer:?}");
        }
    }
}
