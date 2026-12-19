//! Tunable constants that define Sakana Code's default behavior.
//!
//! Change a value here to adjust a default. Constants tightly coupled to their
//! implementation stay next to that logic, because changing them alone would
//! break the code.

#![cfg_attr(windows, allow(dead_code))]

/// Defaults and limits for the LLM API client.
pub mod llm_api {
    use std::time::Duration;

    /// Id of Sakana AI's entry in the bundled `core/providers.json`.
    pub const DEFAULT_PROVIDER_ID: &str = "sakana";

    /// Default model ID for the CLI client.
    ///
    /// Used when `SAKANA_MODEL` is not set.
    /// the GUI defaults to the first entry of the model list as a default.
    pub const DEFAULT_MODEL: &str = "fugu-max";

    /// Fallback model list when no cached or live list is available.
    ///
    /// Model discovery normally fetches `/models` and caches its response.
    pub const FALLBACK_MODEL_LIST: &[&str] = &["fugu-max"];

    /// Maximum time to establish a connection (DNS, TCP, and TLS).
    ///
    /// Makes an unreachable network fail quickly enough for the retry loop.
    /// Despite its name, this applies to every HTTP version.
    pub const HTTP2_CONNECT_TIMEOUT: Duration = Duration::from_secs(15);

    /// Maximum time to wait for response headers after sending a request.
    ///
    /// Bounds a connection that dies mid-request. The streamed body is covered
    /// separately by [`STREAM_IDLE_TIMEOUT`].
    pub const HTTP2_RESPONSE_HEADERS_TIMEOUT: Duration = Duration::from_secs(300);

    /// Interval between keepalive probes on an open connection.
    ///
    /// Used for TCP keepalive and HTTP/2 PING frames; a dead connection under
    /// an open stream is detected within roughly this interval plus
    /// [`HTTP2_KEEPALIVE_TIMEOUT`].
    pub const HTTP2_KEEPALIVE_INTERVAL: Duration = Duration::from_secs(15);

    /// Maximum time to await an HTTP/2 PING acknowledgement.
    pub const HTTP2_KEEPALIVE_TIMEOUT: Duration = Duration::from_secs(10);

    /// Maximum silence tolerated between lines of a streamed SSE response.
    ///
    /// A stalled stream fails with a retryable error instead of hanging the turn.
    pub const STREAM_IDLE_TIMEOUT: Duration = Duration::from_secs(300);

    /// Overall timeout for fetching the model list from the `/models` endpoint.
    ///
    /// Discovery populates UI choices, so a hung endpoint must not delay
    /// startup for long.
    pub const LIST_MODELS_TIMEOUT: Duration = Duration::from_secs(20);

    /// Overall timeout for fetching the user's quota from the `/usage` endpoint.
    pub const QUERY_QUOTA_TIMEOUT: Duration = Duration::from_secs(20);

    /// Default number of retries after an initial request fails.
    ///
    /// `SAKANA_MAX_RETRIES` overrides it.
    pub const DEFAULT_MAX_RETRIES: usize = 10;

    /// Maximum delay between retries, before jitter is applied.
    pub const MAX_RETRY_BACKOFF: Duration = Duration::from_secs(32);

    /// `User-Agent` sent when the frontend sets no client name.
    pub const DEFAULT_CLIENT_NAME: &str = "sakana-code";
}

/// Defaults for agents, turns, and context compaction.
pub(crate) mod agent {
    use std::time::Duration;

    /// Assumed context window, in tokens, for models absent from the catalog.
    ///
    /// Deliberately conservative so unknown models are compacted early.
    pub const FALLBACK_CONTEXT_WINDOW: u64 = 272_000;

    /// Auto-compaction threshold for uncataloged models, at 95% of the
    /// [`FALLBACK_CONTEXT_WINDOW`].
    pub const FALLBACK_AUTO_COMPACT_TOKEN_LIMIT: u64 = FALLBACK_CONTEXT_WINDOW * 95 / 100;

    /// Share of a model's context window, in percent, at which auto-compaction
    /// triggers.
    pub const AUTO_COMPACT_WINDOW_PERCENT: u64 = 85;

    /// Initial system prompt of a root agent.
    ///
    /// The `base_system_prompt` middleware replaces it before a model call
    /// when active. This text reaches the model when the middleware is disabled
    /// or produces no replacement. Sub-agents use their caller's prompt.
    pub const DEFAULT_SYSTEM_PROMPT: &str = "You are SakanaCode, a coding agent. \
Use the provided tools to inspect and modify the workspace. \
Keep working until the task is done, then give a short final answer.";

    /// Soft limit on concurrent tasks, including the root agent.
    ///
    /// At most `MAX_PARALLEL_TASKS - 1` sub-tasks can run simultaneously.
    /// The check is not atomic, so concurrent spawn requests can exceed it.
    pub const MAX_PARALLEL_TASKS: usize = 16;

    /// Maximum time an interrupted task may take to stop before being aborted.
    pub const TASK_STOP_GRACE: Duration = Duration::from_secs(5);

    /// Ask the model to summarize the conversation during context compaction.
    ///
    /// Appended as the last user message of the current history when compaction
    /// runs.
    pub const SUMMARIZATION_PROMPT: &str = "You are performing a CONTEXT CHECKPOINT COMPACTION. Create a handoff summary for another LLM that will resume the task.

Include:
- Current progress and key decisions made
- Important context, constraints, or user preferences
- What remains to be done (clear next steps)
- Any critical data, examples, or references needed to continue

Be concise, structured, and focused on helping the next LLM seamlessly continue the work.";

    /// Prefix the compaction summary in the replacement history.
    ///
    /// The prefixed summary is the final **user** message (codex's resume
    /// format). The first-person phrasing makes it read as a recap the model
    /// continues from; the prefix also identifies summaries so they are not
    /// included as user input during a later compaction.
    pub const SUMMARY_PREFIX: &str = "Context was compacted to stay within the model's window. The following is a summary of the conversation and the work I have completed so far, including the state of the tools I used. I will continue from this summary without redoing finished work:";

    /// Token budget for recent user messages kept verbatim in the compacted
    /// history. Matches codex's `COMPACT_USER_MESSAGE_MAX_TOKENS`.
    pub const COMPACT_USER_MESSAGE_MAX_TOKENS: u64 = 20_000;

    /// Default interval at which `wait_sub_tasks` checks sub-task status.
    ///
    /// Used when `poll_interval_ms` is omitted.
    pub const DEFAULT_SUB_TASK_POLL_INTERVAL: Duration = Duration::from_millis(250);

    /// Default time `wait_sub_tasks` waits for sub-tasks to finish.
    ///
    /// Used when `timeout_ms` is omitted. Unfinished tasks are reported as
    /// `pending` when this timeout expires.
    pub const DEFAULT_SUB_TASK_WAIT_TIMEOUT: Duration = Duration::from_secs(10);

    /// Default limit on consecutive middleware-initiated turns without real
    /// user input.
    ///
    /// Override it with `SAKANA_AUTO_CONTINUATION_LIMIT`; `0` removes the limit.
    pub const DEFAULT_AUTO_CONTINUATION_LIMIT: u32 = 50;

    /// Globs to the paths that determines repository-specific prompts.
    pub const GLOBS_REPO_SPECIFIC_PROMPTS: &[&str] = &[
        "AGENTS.md",
        "CLAUDE.md",
        ".agents/skills/*/SKILL.md",
        ".claude/skills/*/SKILL.md",
        ".codex/skills/*/SKILL.md",
        ".sakana/skills/*/SKILL.md",
    ];
}

/// Names of files and directories used for persistent state.
pub(crate) mod path {
    /// Directory under the workspace that holds Sakana Code's project-local
    /// state.
    pub const SAKANA_DIR: &str = ".sakana";

    /// Subdirectory of [`SAKANA_DIR`] holding `<id>.jsonl` transcripts.
    pub const SESSIONS_SUBDIR: &str = "sessions";

    /// Extension of the `<id>.files` directory that holds a session's attachments.
    pub const SESSION_FILES_SUFFIX: &str = "files";

    /// File name of the SQLite session index.
    ///
    /// This file lives in the global configuration directory (`$SAKANA_HOME`,
    /// or `~/.sakana` by default), not in the workspace.
    pub const SESSION_STORE_DB_FILE: &str = "sessions.db";

    /// User-edited provider list in the global configuration directory; the
    /// first entry is used.
    pub const PROVIDERS_FILE: &str = "providers.json";

    /// App-written cache of each provider's model list in the global
    /// configuration directory.
    pub const MODELS_CACHE_FILE: &str = "models.json";

    /// User-approved repository prompt signatures in the global configuration
    /// directory.
    pub const TRUSTED_REPOS_FILE: &str = "trusted_repos.json";

    /// The credentials file; only builds without the `keychain` feature use it.
    #[cfg(not(feature = "keychain"))]
    pub const CREDENTIALS_FILE: &str = "credentials.json";

    /// File name of the journal that records an in-progress session relocation.
    pub const RELOCATION_JOURNAL: &str = "relocation.json";

    /// File name of the lock that keeps a relocation destination single-owner.
    pub const RELOCATION_LOCK: &str = "relocation.lock";

    /// File name of the completed journal kept beside a relocated session.
    pub const RELOCATED_FROM: &str = "relocated-from.json";
}

/// Limits for the session index and in-memory history.
pub(crate) mod session_store {
    use std::time::Duration;

    /// Maximum time a database operation waits for a lock.
    ///
    /// A longer wait returns an error; session-index updates are best-effort,
    /// so they do not stall a turn indefinitely.
    pub const BUSY_TIMEOUT: Duration = Duration::from_secs(1);

    /// Extension of the `<id>.name` file the CLI kept beside a transcript
    /// before names lived in the session index. Nothing writes it any more;
    /// `backfill` imports it when creating a missing entry.
    pub const NAME_SIDECAR: &str = "name";

    /// Number of trailing user and assistant lines kept in a transcript
    /// summary's preview.
    ///
    /// The preview is not stored in the SQLite index.
    pub const PREVIEW_LINES: usize = 6;

    /// Maximum number of characters kept when a message is flattened to one
    /// line for a session title or transcript preview.
    pub const SUMMARY_CHARS: usize = 200;

    /// Byte budget for tool images kept in a session's in-memory history.
    ///
    /// Older images are dropped when the budget is exceeded, retaining their
    /// text and metadata. This bounds the retained `data:` URLs to about
    /// 24 MiB. User-attached images are not affected.
    pub const LIVE_TOOL_IMAGE_BUDGET: usize = 24 * 1024 * 1024;
}

/// Default resource limits for Wasm tools and middleware.
///
/// Each value applies when the module manifest omits the corresponding limit.
pub(crate) mod wasm_runtime {
    /// Default memory limit of one Wasm instance, in MiB.
    pub const MEMORY_MB: u64 = 32;

    /// Default maximum size, in bytes, of one Wasm module's returned output.
    pub const MAX_OUTPUT_BYTES: u64 = 65_536;

    /// Default time limit of one Wasm call, in milliseconds.
    pub const TIMEOUT_MS: u64 = 5000;
}

/// Names of environment variables read by Sakana Code.
pub mod envkey {
    /// Environment variable listing extra standard-tool directories,
    /// separated like `PATH`.
    ///
    /// Used for externally built modules during development and tests.
    /// Shipped modules are compiled into the binary (`std_modules::TOOLS`).
    pub const STD_TOOLS_DIR: &str = "SAKANA_STD_TOOLS_DIR";

    /// Environment variable specifying the directory of helper binaries.
    ///
    /// Defaults to the directory of the running executable, where app bundles
    /// place their sidecars. Development builds and tests may override it.
    pub const SIDECAR_DIR: &str = "SAKANA_SIDECAR_DIR";

    /// Environment variable overriding the consecutive auto-continuation limit.
    pub const AUTO_CONTINUATION_LIMIT: &str = "SAKANA_AUTO_CONTINUATION_LIMIT";

    /// Environment variable overriding the auto-compaction token limit.
    ///
    /// The override may lower the model's limit but cannot raise it; zero and
    /// invalid values are ignored.
    pub const AUTO_COMPACT_TOKEN_LIMIT: &str = "SAKANA_AUTO_COMPACT_TOKEN_LIMIT";
}

/// Login-shell variables copied to `bash` tool commands.
pub(crate) mod shell_env {
    /// Import these toolchain variables, but not arbitrary profile exports.
    ///
    /// This setting is used only when a GUI app is launched via a launcher,
    /// i.e. without inheriting the variables from the login shell.
    /// Variables that directly preload code, such as `LD_PRELOAD` and
    /// `DYLD_INSERT_LIBRARIES`, are intentionally excluded.
    pub const IMPORT_VARS: &[&str] = &[
        // Executable and dynamic-library lookup.
        "PATH",
        "LD_LIBRARY_PATH",
        "LD_RUN_PATH",
        "DYLD_LIBRARY_PATH",
        "DYLD_FALLBACK_LIBRARY_PATH",
        "DYLD_FRAMEWORK_PATH",
        "DYLD_FALLBACK_FRAMEWORK_PATH",
        // Native compilers and build tools.
        "CC",
        "CXX",
        "LIBRARY_PATH",
        "CPATH",
        "C_INCLUDE_PATH",
        "CPLUS_INCLUDE_PATH",
        "OBJC_INCLUDE_PATH",
        "PKG_CONFIG_PATH",
        "PKG_CONFIG_LIBDIR",
        "PKG_CONFIG_SYSROOT_DIR",
        "CMAKE_PREFIX_PATH",
        "SDKROOT",
        "DEVELOPER_DIR",
        // Common language toolchains and version managers.
        "CARGO_HOME",
        "RUSTUP_HOME",
        "GOPATH",
        "GOBIN",
        "GOROOT",
        "JAVA_HOME",
        "JDK_HOME",
        "ANDROID_HOME",
        "ANDROID_SDK_ROOT",
        "PYENV_ROOT",
        "PYENV_VERSION",
        "NVM_DIR",
        "NVM_BIN",
        "VOLTA_HOME",
        "PNPM_HOME",
        "BUN_INSTALL",
        "VIRTUAL_ENV",
        "CONDA_PREFIX",
        "CONDA_DEFAULT_ENV",
    ];
}

/// Limits applied by the host to middleware modules.
pub(crate) mod middleware {
    /// Maximum size, in serialized JSON bytes, of one module's persistent state.
    ///
    /// Larger writes are ignored with a warning.
    pub const MAX_STATE_BYTES: usize = 64 * 1024;

    /// Bytes of a replaced tool result kept in the audit record.
    ///
    /// Every shortened result is audited, so keeping the whole original would
    /// grow the transcript by up to the result's full size each time.
    pub const AUDIT_RESULT_MAX_BYTES: usize = 64 * 1024;

    /// Maximum size, in bytes, of a middleware rewrite or injection payload.
    ///
    /// Applies to prompts, messages, tool arguments, and short-circuit
    /// results. A rewritten tool result is bounded by the tool-output hard
    /// limit instead.
    /// Oversized actions are rejected and recorded in the audit log.
    pub const MAX_REWRITE_BYTES: usize = 256 * 1024;
}

/// Limits and defaults for built-in and Wasm tools.
pub(crate) mod tool {
    /// Exit code for a tool call that failed before producing a process status.
    ///
    /// Frontends use nonzero tool exit codes to distinguish failed calls from
    /// successful tools that do not have a process exit status.
    pub const FAILURE_EXIT_CODE: i32 = 1;

    /// Regex for checking whether the tool name is allowed in Sakana Code.
    ///
    /// This is a subset of OpenAI API (responses API) specification where
    /// dot "." is discouraged but allowed.
    pub const VALID_TOOL_NAME_REGEX: &str = r"\A[A-Za-z0-9_-]{1,128}\z";

    /// Maximum number of bytes retained from a tool's raw output.
    ///
    /// `bash` applies it to stdout and stderr separately; `read_file` applies
    /// it to its whole result. Not every tool captures raw output this way.
    pub const CAPTURE_MAX_BYTES: usize = 1024 * 1024;

    /// How the `powershell` tool starts a confined command on Windows, before
    /// its script; `sandbox::backend` proves the sandbox with the same line.
    ///
    /// A container cannot read the execution policy from the registry, and
    /// PowerShell then refuses every `.ps1` (`npm`, `pnpm`, project scripts),
    /// so it gets Windows' usual one for developers.
    #[cfg(windows)]
    pub const CONFINED_POWERSHELL: &str = "powershell.exe -ExecutionPolicy RemoteSigned -NoLogo \
         -NoProfile -NonInteractive -OutputFormat Text";

    /// Limits on images returned by tools, not images attached by users.
    pub mod image {
        /// Maximum number of images one tool result may carry into model history.
        ///
        /// Extra images are dropped and reported in the tool result's text.
        pub const MAX_TOOL_IMAGES: usize = 8;

        /// Maximum size of one image's base64 payload (5 MiB of encoded text).
        pub const MAX_ENCODED_BYTES: usize = 5 * 1024 * 1024;

        /// Maximum size of one image after base64 decoding (4 MiB).
        ///
        /// The `read_image` tool also refuses files larger than this.
        pub const MAX_DECODED_BYTES: usize = 4 * 1024 * 1024;

        /// Maximum width or height, in pixels, of a tool image.
        pub const MAX_DIMENSION: u32 = 8192;

        /// Maximum total pixel count of a tool image.
        ///
        /// Bounds the *decoded* surface a renderer must allocate. A per-axis
        /// cap alone would allow an 8192x8192 PNG, or about 256 MiB at 4 bytes
        /// per pixel. This cap allows about 16 MB per image at that depth.
        pub const MAX_PIXELS: u64 = 4_000_000;

        /// Defaults for previews generated by `read_image` at high detail.
        pub mod preview {
            /// Target base64 size in bytes (4.5 MiB), excluding the data URL header.
            pub const TARGET_BYTES: usize = 4608 * 1024;

            /// Maximum length of the longer side in pixels.
            pub const MAX_SIDE: u32 = 2048;

            /// Side length of a square image patch in pixels.
            pub const PATCH_SIZE: u32 = 32;

            /// Maximum number of patches, counting partial patches at the edges.
            pub const PATCH_BUDGET: u32 = 2500;

            /// JPEG encoding quality on a scale of 1 to 100.
            pub const JPEG_QUALITY: u8 = 85;
        }
    }

    /// Limits for authentication host functions exposed to Wasm tools.
    pub mod auth {
        use std::time::Duration;

        /// Maximum size, in bytes, of one credential value stored by a module.
        ///
        /// Larger values are refused: the vault stores credentials, not module
        /// state. OAuth token sets are normally much smaller than this limit.
        pub const MAX_CREDENTIAL_BYTES: usize = 8 * 1024;

        /// Placeholder in an authorization URL template replaced by
        /// `authorize-interactive` with the percent-encoded loopback redirect URI.
        ///
        /// A template without this placeholder is rejected.
        pub const REDIRECT_URI_PLACEHOLDER: &str = "{{REDIRECT_URI}}";

        /// Maximum time to complete the browser authorization flow.
        pub const AUTHORIZE_TIMEOUT: Duration = Duration::from_secs(300);

        /// Maximum time to wait for an authentication lock before reporting
        /// contention.
        pub const LOCK_TIMEOUT: Duration = Duration::from_secs(30);

        /// Maximum size, in bytes, of the OAuth redirect request headers.
        ///
        /// Larger requests receive `400 Bad Request`.
        pub const MAX_REDIRECT_REQUEST_BYTES: usize = 16 * 1024;
    }

    /// Paging and line limits for the file-system tools.
    pub mod fs {
        /// Number of lines `read_file` returns when `limit` is omitted.
        ///
        /// The tool description mentions this value, so update it if the
        /// default changes.
        pub const READ_FILE_DEFAULT_LINES: u64 = 2000;

        /// Maximum number of bytes retained from a single line by `read_file`.
        ///
        /// The rest of a longer line is cut with an in-band notice. The tool
        /// description mentions this value, so update it if the cap changes.
        pub const READ_FILE_MAX_LINE_BYTES: usize = 2000;
    }
}

/// Settings for helper (sidecar) processes used by tool modules.
pub(crate) mod sidecar {
    use std::time::Duration;

    /// Maximum size, in bytes, of one response line from a sidecar process.
    ///
    /// Prevents a runaway child from exhausting host memory. A full-screen
    /// PNG encoded in base64 fits well within this limit.
    pub const MAX_RESPONSE_BYTES: usize = 32 * 1024 * 1024;

    /// Default timeout for a sidecar request when neither the call nor its
    /// manifest specifies one.
    pub const DEFAULT_CALL_TIMEOUT: Duration = Duration::from_secs(30);
}

/// Defaults and limits for interactive login.
pub mod login {
    use std::time::Duration;

    /// Maximum time to wait for the console to send back an API key.
    ///
    /// The timeout error says "5 minutes", so update it if this value changes.
    pub const LOGIN_TIMEOUT: Duration = Duration::from_secs(300);

    /// Maximum size, in bytes, of a request to the local login callback server.
    ///
    /// Requests exceeding this limit are dropped.
    pub const MAX_REQUEST_BYTES: usize = 64 * 1024;
}

/// File-system rules for the sandbox and file tools.
pub(crate) mod policy {
    /// Paths a sandboxed process may write even when writes are restricted.
    ///
    /// Temporary directories support ordinary process startup and IPC;
    /// `/dev` covers `/dev/null` and similar devices.
    pub const ALWAYS_WRITABLE: &[&str] = &["/tmp", "/private/tmp", "/private/var/folders", "/dev"];

    /// Home-relative credential paths denied in the restricted read modes.
    ///
    /// When a home directory is known, these paths are blocked even inside a
    /// workspace root for `Denied`, `Workspace`, and
    /// `WorkspaceAndConfinedHome` read modes. The rule does not apply to
    /// `WorkspaceAndHome` or `Full`.
    pub const SECRET_SUBPATHS: &[&str] = &[
        // TODO: ".ssh" protection is disabled because cloning a private
        //       repository may need it. An ssh-agent sidecar might be a
        //       better long-term solution.
        // ".ssh",
        ".aws",
        ".gnupg",
        ".netrc",
        ".config/gh",
        ".config/gcloud",
        ".cargo/credentials",
        ".cargo/credentials.toml",
        ".sakana/credentials.json",
        ".sakana/trusted_repos.json",
        "Library/Keychains",
        // Credentials stored next to common toolchain state: future read
        // exemptions or nearby workspace roots must not expose them.
        ".npmrc",                    // npm registry tokens
        ".pypirc",                   // PyPI upload credentials
        ".m2/settings.xml",          // Maven server passwords
        ".m2/settings-security.xml", // Maven master password
        ".gradle/gradle.properties", // Gradle repository credentials
        ".bundle/config",            // Bundler gem server credentials
        ".docker/config.json",       // Docker registry credentials
        ".kube",                     // Kubernetes cluster credentials
        ".terraform.d",              // Terraform Cloud tokens
    ];

    /// Workspace-relative trap files unwritable even inside a writable root.
    ///
    /// These files are executed or honored implicitly later, outside the
    /// sandbox; writing them would enable delayed code execution on the
    /// user's next command. Explicitly invoked files such as `Makefile` and
    /// `package.json` scripts are not listed: editing build files is the
    /// agent's job, and tool logs and `git diff` provide a review surface.
    /// Applies only in `Workspace` write mode.
    pub const PROTECTED_WRITE_SUBPATHS: &[&str] = &[
        ".git/hooks",         // run by git on the user's next commit or checkout
        ".git/config",        // core.hooksPath, fsmonitor, and shell aliases
        ".git/commondir",     // names the directory git takes hooks and config from
        ".cargo/config",      // extensionless Cargo config is preferred when present
        ".cargo/config.toml", // rustc-wrapper and runner hijacking
        ".sakana",            // the agent's own config and module manifests
        ".agents/skills",     // project skills are loaded as agent instructions
    ];

    pub const UNMOVABLE_DIR_SUBPATHS: &[&str] = &[".git", ".cargo", ".sakana"];

    /// Maximum number of symlink hops allowed while resolving a path.
    ///
    /// Resolution fails beyond this limit instead of following a loop or
    /// excessively long chain.
    pub const MAX_SYMLINK_HOPS: usize = 40;
}
