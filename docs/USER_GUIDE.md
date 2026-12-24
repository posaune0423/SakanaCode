# Sakana Code User Guide

[English](USER_GUIDE.md) | [日本語](USER_GUIDE_JA.md)

Sakana Code is an AI coding and knowledge agent available as a **macOS Desktop App (GUI)** and a **Terminal CLI (`sakana`)** for macOS and Linux. Both surfaces share the same Rust core (`sakanacode-core`), session store, credentials, skills, and WebAssembly plugin runtime.

---

## Contents

1. [Desktop App (GUI)](#1-desktop-app-gui)
   - [Installation & Sign-In](#installation--sign-in)
   - [Projects vs. Ad-Hoc Chats](#projects-vs-ad-hoc-chats)
   - [Composer, Attachments & Prompt History](#composer-attachments--prompt-history)
   - [Steering & Queuing Prompts](#steering--queuing-prompts)
   - [Models, Reasoning Effort & Permission Modes](#models-reasoning-effort--permission-modes)
   - [File Tree & Built-In Tools](#file-tree--built-in-tools)
   - [Settings, Quota Usage & Updates](#settings-quota-usage--updates)
   - [Desktop Keyboard Shortcuts](#desktop-keyboard-shortcuts)
2. [Interactive CLI (`sakana` TUI)](#2-interactive-cli-sakana-tui)
   - [Installation & Authentication](#installation--authentication)
   - [Starting & Resuming Sessions](#starting--resuming-sessions)
   - [Slash Commands](#slash-commands)
   - [CLI Keyboard Shortcuts](#cli-keyboard-shortcuts)
   - [Permission Modes & Sandboxing](#permission-modes--sandboxing)
3. [Headless & Scripting (`sakana exec` / `-p`)](#3-headless--scripting-sakana-exec---p)
   - [One-Shot Execution & Stdin Piping](#one-shot-execution--stdin-piping)
   - [JSON Event Streams & Output Files](#json-event-streams--output-files)
   - [CLI Flags Reference](#cli-flags-reference)
   - [Environment Variables & Storage Paths](#environment-variables--storage-paths)
   - [Editor Integration (ACP)](#editor-integration-acp)
4. [Configuration Reference (`config.toml`)](#4-configuration-reference-configtoml)
   - [Precedence Order](#precedence-order)
   - [Configuration Scopes & Paths](#configuration-scopes--paths)
   - [Supported Keys & Sections](#supported-keys--sections)
   - [Example Configurations](#example-configurations)

---

## 1. Desktop App (GUI)

### Installation & Sign-In

1. Download the macOS app from [sakana.ai/code](https://sakana.ai/code/) (Apple Silicon and Intel), extract `Sakana Code.app.tar.gz`, and move **`Sakana Code.app`** to `/Applications`.
2. Open **Sakana Code**.
3. Sign in with your Sakana AI account:
   - Open **Settings → Account** (`⌘,` / `Ctrl+,`) and click **Sign in** to authenticate in your browser, or
   - Paste an API key directly into the **API Key** field on the Account page.
   - On signed macOS builds, your credential is stored in the macOS Keychain (`sakanacode`) and shared automatically with the `sakana` CLI.

### Projects vs. Ad-Hoc Chats

The left sidebar organizes conversations into two areas:

- **Projects (`⌘O` / `Ctrl+O` or `+` next to Projects):** Bound to a local directory on disk (such as a Git repository). The agent operates with that directory as its working directory, loads project-specific instructions (`AGENTS.md`) and skills (`<project>/.sakana/skills/` and `<project>/.agents/skills/`), and displays the workspace file tree on the right.
- **Chats (`⌘N` / `Ctrl+N`):** Standalone conversations that run in an isolated scratch workspace without requiring you to pick a project folder first.

From any session row's context menu (`⋯`), you can **Rename** or **Delete** the session. In the conversation transcript, you can also **Branch** from an earlier message to explore an alternative approach without losing the original thread.

### Composer, Attachments & Prompt History

- **Sending & Newlines:** By default, `Enter` sends the message and `Shift+Enter` inserts a newline. You can swap this behavior under **Settings → General → Enter key behavior**.
- **File & Image Attachments:** Click the attachment button (`+`) in the composer, drag and drop files onto the window, or paste images directly from your clipboard (`⌘V` / `Ctrl+V`).
- **Prompt History:** Press `↑` / `↓` (at the top/bottom edge of the draft) or `Ctrl+P` / `Ctrl+N` in the composer to cycle through previously submitted prompts.

### Steering & Queuing Prompts

You can type and submit follow-up messages while the agent is still running a turn:

- **Steer (interrupt & redirect):** Injects your new instruction at the next boundary so the agent adjusts course immediately.
- **Queue (run after current turn):** Holds your message in the queue and starts it automatically as soon as the current turn completes.

### Models, Reasoning Effort & Permission Modes

The bottom composer toolbar provides per-session controls:

- **Model & Reasoning Effort:** Pick the active model (such as `Fugu Max`) and adjust its reasoning effort (`High`, `Extra High`).
- **Permission Mode:** Controls what the agent's file and shell tools are allowed to do:
  - **Read Only:** Can inspect files inside the workspace; cannot modify files. Shell commands can still reach the network.
  - **Workspace Write (Default):** Can read and edit files inside the active project directory (excluding `.git/hooks`, `.git/config`, `.cargo/config.toml`, and `.sakana`) and run sandboxed shell commands, which can reach the network.
  - **Full Access:** Unrestricted file, shell, and network access across the machine.

### File Tree & Built-In Tools

- **File Tree Panel:** When working inside a Project, toggle the right-hand file tree panel from the top bar to browse workspace files and open them in tabs beside the chat. Clicking a relative file path in an assistant reply opens that file directly in the side panel.

### Settings, Quota Usage & Updates

Open **Settings** with `⌘,` (`Ctrl+,` on Windows / Linux; press `Esc` or click the back button in the top bar to return to your chat):

- **General (`一般`):** Theme (`System`, `Light`, `Dark`), UI Language (`English`, `日本語`), Default Engine, Enter key behavior, and **Prevent sleep while running**.
- **Tools (`ツール`):** Configure built-in tools and external integrations.
- **Packages (`パッケージ`):** Inspect the built-in and user-provided Wasm middleware and UI plugins, and enable or disable UI plugins.
- **Update (`更新`):** Check for updates, view release notes, restart to apply a downloaded update, and view bundled open-source licenses.
- **Account (`アカウント`):** Manage sign-in, API keys, and view your current **plan usage / quota** and reset timers.
- **Contact us (`お問い合わせ`):** Send bug reports or feedback with optional diagnostic metadata and recent application logs attached.

### Desktop Keyboard Shortcuts

| Shortcut (macOS) | Shortcut (Windows / Linux) | Context | Action |
| --- | --- | --- | --- |
| `⌘N` | `Ctrl+N` | Global | Start a new chat |
| `⌘O` | `Ctrl+O` | Global | Open / add a project folder |
| `⌘⌥P` | `Ctrl+Alt+P` | Global | Pin or unpin the active chat |
| `⌘K` | `Ctrl+K` | Global | Search across sessions |
| `⌘,` | `Ctrl+,` | Global | Open Settings |
| `⌃⌘S` | `Ctrl+S` | Global | Toggle left sidebar |
| `⌘[` / `⌘]` | `Ctrl+[` / `Ctrl+]` | Global | Navigate back / forward in session history |
| `⇧⌘[` / `⇧⌘]` | `Ctrl+Shift+[` / `Ctrl+Shift+]` | Global | Select previous / next session in sidebar |
| `Esc` | `Esc` | Dialog / Settings | Close open dialog or Settings screen |
| `Esc` or `Ctrl+[` | `Esc` | Composer | Move focus from composer to transcript pane |
| `↑` / `↓` or `Ctrl+P` / `Ctrl+N` | `↑` / `↓` or `Ctrl+P` / `Ctrl+N` | Composer | Recall previous / next prompt from history |
| `j` / `k` | `j` / `k` | Transcript pane | Scroll down / up |
| `p` / `n` | `p` / `n` | Transcript pane | Jump to previous / next user message |
| `G` | `G` | Transcript pane | Jump to the bottom of the conversation |

---

## 2. Interactive CLI (`sakana` TUI)

### Installation & Authentication

Install the `sakana` CLI on macOS or Linux:

```sh
curl -fsSL https://dl.code.sakana.ai/cli/install.sh | sh
```

Sign in and verify your setup:

```sh
sakana login             # Opens browser sign-in (falls back to manual paste over SSH)
sakana login --manual    # Paste an API key directly in the terminal
sakana login --browser   # Force browser sign-in
sakana doctor            # Verify configuration, credentials, and sandbox support
sakana logout            # Remove stored API key
```

### Starting & Resuming Sessions

```sh
sakana                        # Launch interactive TUI in the current directory
sakana -C /path/to/repo       # Launch interactive TUI in a specific workspace
sakana resume                 # Open interactive picker of past sessions in this workspace
sakana resume --last          # Reopen the most recently active session immediately
sakana resume "auth refactor" # Reopen a session by its /rename title or short session ID
sakana resume --last --fork   # Continue in a copy of a session (by name, ID, or --last); the original is left as it is
```

Sessions created in a project directory store their transcripts under that project (`<project>/.sakana/sessions/`) and can be resumed across CLI and Desktop runs.

### Slash Commands

Type `/` in the composer to open the command palette (`↑`/`↓` to select, `Tab` to complete, `Enter` to run):

| Command | Description |
| --- | --- |
| `/help` | List all slash commands and keyboard shortcuts |
| `/status` | Show active session ID/name, model, effort, workspace, permission mode, network, and web search state |
| `/usage` | Show plan usage percentages and window/weekly reset times |
| `/model [name]` | Open the interactive model + reasoning effort picker (or switch directly) |
| `/effort [level]` | Switch reasoning effort (`high`, `xhigh`) |
| `/compact` | Compact conversation history to free up context window space |
| `/copy` | Copy the last response to the clipboard |
| `/edit [seed]` | Edit the current prompt draft in `$VISUAL` or `$EDITOR` |
| `/clear` | Clear the terminal screen and start a fresh chat session |
| `/resume` | Open the session picker to switch to a past session in this workspace |
| `/fork` | Copy the current session into a new one and continue there; the original stays in `/resume` |
| `/rename <name>` | Give the current session a memorable name for `/resume` (empty clears the name) |
| `/login` | Sign in and store an API key |
| `/logout` | Sign out and remove the stored API key |
| `/exit` (alias: `/quit`) | Quit Sakana Code |

### CLI Keyboard Shortcuts

| Key | Action |
| --- | --- |
| `Enter` | Submit prompt (or insert newline if the line ends with `\`) |
| `Shift+Enter` / `Alt+Enter` / `Ctrl+Enter` / `Ctrl+J` | Insert a newline without sending |
| `Up` / `Down` | Move cursor across lines in a multi-line draft, or recall previous / next prompt at the top/bottom edge |
| `Ctrl+R` | Search earlier prompts for the text you type (`Ctrl+R` again for an older match, `Enter` to edit it in the composer, `Esc` to go back to your draft) |
| `Shift+Tab` | Switch permission mode between `workspace-write` and `read-only` (from `full-access`, back to `workspace-write`) |
| `Ctrl+G` | Open the current draft in `$VISUAL` or `$EDITOR` |
| `Ctrl+O` | Open the tool call view: every tool call this session, the selected one with its full command and output (`Esc` returns to the chat; the turn keeps running) |
| `Ctrl+Z` | Undo the last composer edit |
| `Alt+Left` / `Alt+Right` (or `Alt+B` / `Alt+F`) | Move cursor backward / forward by word |
| `Ctrl+A` / `Ctrl+E` (or `Home` / `End`) | Jump to start / end of line |
| `Ctrl+W` / `Alt+Backspace` | Delete word before cursor |
| `Ctrl+U` / `Ctrl+K` | Delete to start / end of line |
| `Esc` | Interrupt a running turn, close an open modal panel, or press twice to clear the composer draft |
| `Ctrl+C` | Interrupt a running turn, clear non-empty input, or press twice on empty input to quit |
| `Ctrl+D` | Interrupt a running turn, or quit immediately when composer is empty |

### Permission Modes & Sandboxing

In the TUI, press `Shift+Tab` while idle to switch between `workspace-write` and `read-only`, or pass `--permission-mode` at startup:

- **`workspace-write` (Default):** File writes and shell commands are confined to the workspace directory and temporary directories; `.git/hooks`, `.git/config`, `.cargo/config.toml`, and `.sakana` are protected from modification by file tools. Outbound network access is enabled by default (disable with `--deny-network`).
- **`read-only`:** Tools can read files but cannot write to disk; outbound network access in shell commands stays enabled (disable with `--deny-network`).
- **`full-access` (or `--yolo`):** Disables OS sandboxing completely.

On macOS, shell sandboxing uses `/usr/bin/sandbox-exec`. On Linux 6.2+, Landlock and seccomp are always enforced.

Bubblewrap (`/usr/bin/bwrap`) is required to provide the workspace-write protections. Sakana Code does not bundle bubblewrap, so users must install it separately.

On non-WSL Linux hosts, if bubblewrap is unavailable or cannot run, Sakana Code falls back to Landlock and seccomp with reduced sandbox protection. In this mode, sensitive workspace paths such as `.git/hooks`, `.git/config`, `.cargo/config.toml`, and `.sakana` may be modified by shell commands. A warning is displayed in the TUI at startup.

On WSL, a Linux command can start Windows programs, which run outside the sandbox. Sakana Code therefore uses bubblewrap in every mode except `full-access` to hide WSL's interop sockets (`/run/WSL`) from shell commands, so they cannot start Windows programs such as `cmd.exe`. There is no fallback on WSL: if bubblewrap is unavailable or cannot run, shell commands are refused outside `full-access`.

Run `sakana doctor` to check the active sandbox configuration.

---

## 3. Headless & Scripting (`sakana exec` / `-p`)

Use `sakana exec` or the `-p` / `--prompt` shorthand to run one turn non-interactively in scripts, CI pipelines, or shell pipelines.

Headless runs load repository instructions without a trust prompt. Only run them on code you trust. For untrusted code, use an isolated CI runner without access to sensitive credentials and with restricted network access. `--deny-network` limits shell commands, not Sakana Code’s own model connection.

### One-Shot Execution & Stdin Piping

```sh
# Pass the prompt as an argument
sakana exec "run cargo test and fix any failing unit tests"
sakana -p "summarize the architecture of core/src/engine"

# Pipe input from stdin (omit the prompt argument or pass '-')
echo "review the current git diff for bugs" | sakana -p
cat prompt.txt | sakana exec -
```

In headless mode, progress and tool activity stream to `stderr` whether or not `stderr` is a terminal, and the final assistant response is printed to `stdout`.

### JSON Event Streams & Output Files

- **Structured JSONL stream (`--json`):** Emits one JSON event per line to `stdout` covering session startup, tool invocations, streaming deltas, token usage, and turn completion:
  ```sh
  sakana exec "list all public structs in core/src/lib.rs" --json
  ```
- **Save final response (`-o` / `--output-last-message <PATH>`):** Writes only the final assistant message text to `<PATH>`:
  ```sh
  sakana exec "draft release notes for the last 5 commits" -o RELEASE_NOTES.md
  ```

### CLI Flags Reference

All global flags can be used with interactive `sakana`, `sakana resume`, or headless `sakana exec` / `-p`:

| Flag | Description |
| --- | --- |
| `-p, --prompt [PROMPT]` | Run one prompt headlessly and exit (reads stdin when `PROMPT` is omitted or `-`) |
| `-C, --cwd <DIR>` (alias: `--cd`) | Set the working directory for the session |
| `--model <NAME>` | Override the model for this run (overrides `SAKANA_MODEL`) |
| `--effort <NAME>` | Override reasoning effort: `high` or `xhigh` (overrides `SAKANA_REASONING_EFFORT`) |
| `--permission-mode <MODE>` | Sandbox mode: `read-only`, `workspace-write`, or `full-access` |
| `--yolo` | Shorthand for `--permission-mode full-access` (no sandbox) |
| `--deny-network` | Block network access inside sandboxed shell commands (in `read-only` and `workspace-write`) |
| `--no-web-search` | Disable the provider's `web_search` tool for this run |
| `--engine <ENGINE>` | Agent loop engine: `builtin` (default) or path to a Wasm engine `manifest.toml` |
| `--json` | Emit machine-readable JSONL events (`exec` / `-p`) or JSON array (`module list`) |
| `-o, --output-last-message <PATH>` | Write the final assistant message to `<PATH>` (`exec` / `-p`) |

### Environment Variables & Storage Paths

#### Environment Variables

| Variable | Description |
| --- | --- |
| `SAKANA_API_KEY` | API key override for authenticating model requests |
| `SAKANA_BASE_URL` | API base URL override (default: `https://api.sakana.ai/v1`) |
| `SAKANA_MODEL` | Default model identifier |
| `SAKANA_REASONING_EFFORT` | Default reasoning effort (`high`, `xhigh`) |
| `SAKANA_HOME` | Base directory for config, sessions, and skills (default: `~/.sakana`) |
| `SAKANA_THEME` | Force CLI theme palette (`dark` or `light`) |
| `SAKANA_DISABLE_AUTOUPDATE` | Set to `1` to disable background CLI self-updates |
| `SAKANA_NO_MODIFY_PATH` | Set to `1` to prevent `sakana install` from editing shell RC files |

#### Files & Directories (`$SAKANA_HOME`, default `~/.sakana`)

| Path | Purpose |
| --- | --- |
| `~/.sakana/config.toml` | User configuration (default model, `[runtime.client] web_search`, registered Wasm tool manifests) |
| `~/.sakana/credentials.json` | Fallback credential file on Linux and unsigned source builds (`0600` permissions; signed macOS builds use macOS Keychain `sakanacode`) |
| `<project>/.sakana/sessions/<id>.jsonl` | Conversation transcripts and event trajectories |
| `~/.sakana/skills/<name>/SKILL.md` | User-level skills loaded across all workspaces |
| `~/.agents/skills/<name>/SKILL.md` | User-level skills shared with other agents |
| `<project>/.sakana/skills/<name>/SKILL.md` | Project-level skills (override user skills of the same name) |
| `<project>/.agents/skills/<name>/SKILL.md` | Project-level skills shared through the repository |
| `<project>/AGENTS.md` | Project instructions automatically loaded into the agent's context |
| `~/.sakana/custom.css` | Optional custom CSS overrides for the Desktop GUI |
| `~/.sakana/application-log.txt` | Application and runtime diagnostic logs |
| `~/.sakana/cli-log.txt` | CLI diagnostic log (log records and panic backtraces) |

For skills with the same name, project skills take priority over user skills; within each scope, `.agents/skills` takes priority over `.sakana/skills`.

### Editor Integration (ACP)

`sakana acp` lets an Agent Client Protocol (ACP) v1 client start Sakana Code over stdio and stream replies and tool activity. Use the CLI's saved login or set `SAKANA_API_KEY` in the client's environment. Configure the client to launch this command, using its own settings format. The following shows the command and argument values:

```json
{
  "command": "sakana",
  "args": ["acp", "--permission-mode", "workspace-write"]
}
```

The standard `sakana` permission flags also apply to `acp`. The default is `workspace-write`. The working directory comes from the client's session request.

If a workspace has unreviewed repository prompts, Sakana Code asks for approval when you send the first prompt. The decision is shared with the interactive CLI. If the client does not support trust forms, Sakana Code refuses the prompt and sends nothing to the model. Open the workspace in the interactive CLI to review the prompts, then restart the ACP agent.

Clients can resume a saved session in the same workspace after restarting the agent. The agent restores the model context without replaying the transcript to the client.

Client MCP servers stay disconnected. Sakana Code lists their names once at the start of the first reply in a new session. Interactive mode changes, client-selected additional directories, and client system prompts are unavailable.

---

## 4. Configuration Reference (`config.toml`)

Sakana Code supports declarative, hand-authored TOML configuration files at both the user level and project level. API keys and credentials are never stored in `config.toml`.

### Precedence Order

For settings available from more than one source, explicit CLI flags take precedence over environment variables, then the applicable config file, then built-in defaults. The config files cover different settings: the project file controls middleware activation and does not override global settings.

### Configuration Scopes & Paths

| Scope | Location | Purpose & Behavior |
| --- | --- | --- |
| **Global / User** | `~/.sakana/config.toml`<br>(or `$SAKANA_HOME/config.toml`) | Shared across all workspaces. Common settings include `[runtime.client]`, `[runtime.context]`, `[runtime.tool_activation]`, `[runtime.tool_services]`, and `[runtime.component_parameters]`. |
| **Project / Workspace** | `<workspace>/.sakana/config.toml` | Can be committed to version control. Controls `[runtime.middleware_activation]` for that workspace. Individual middleware modules are enabled unless explicitly disabled or the master switch is off. |

> **Security Note:** Do not put API keys or credentials in `config.toml`. Authentication tokens are stored securely in the macOS Keychain (`sakanacode`) or in `~/.sakana/credentials.json` with restricted `0600` permissions.

### Supported Keys & Sections

All configuration sections are organized under `[runtime.<section>]` tables. Saving one section preserves all sibling `[runtime.*]` sections.

| Section | Key | Type | Default | Scope | Description |
| --- | --- | --- | --- | --- | --- |
| `[runtime.client]` | `web_search` | boolean | `true` | Global | Controls whether the CLI enables the provider-side web search tool by default. Set to `false` to disable web search across CLI runs (can also be disabled per run with `--no-web-search`). |
| `[runtime.context]` | `auto_compact_tokens` | integer | Derived from model | Global | Threshold in tokens at which automatic conversation history compaction triggers. When unset, the threshold is automatically calculated from the active model's context window. |
| `[runtime.tool_activation.modules]` | `"<module-id>"` | boolean | Module default | Global | Explicitly enable (`true`) or disable (`false`) individual tool modules by ID (e.g., `"@std/fs"`, `"@std/shell"`, `"@std/continue"`). Omitted modules keep their own default. |
| `[runtime.tool_services."<module-id>"]` | `"<service-id>"` | boolean | Manifest default | Global | Granular service toggles for multi-service modules (e.g., enabling or disabling specific Google Workspace services). |
| `[runtime.component_parameters.components."<module-id>"]` | `<parameter-name>` | string / integer / boolean | Manifest default | Global | Overrides default parameters declared under `[parameters]` in an extension manifest (e.g. `max_bytes = 40000` for `@std/output-limit`). |
| `[runtime.middleware_activation]` | `enabled` | boolean | `true` | Project | Master switch for all middleware in the workspace. Setting `enabled = false` stops all middleware from executing in this project. |
| `[runtime.middleware_activation.modules]` | `"<module-id>"` | boolean | `true` (opt-out) | Project | Per-module middleware activation in the project. Projects are opt-out: any omitted module remains enabled. Set to `false` to disable a specific middleware for this project. |

### Example Configurations

#### Global Configuration (`~/.sakana/config.toml`)

```toml
# ~/.sakana/config.toml — Global User Configuration

[runtime.client]
# Enable or disable server-side web search by default in the CLI
web_search = true

[runtime.context]
# Explicitly set the token threshold for automatic conversation compaction
auto_compact_tokens = 272000

[runtime.tool_activation.modules]
# Explicit tool module overrides
"@std/fs" = true
"@std/shell" = true
"@std/continue" = false

[runtime.component_parameters.components."@std/output-limit"]
# Override max_bytes for @std/output-limit (values below 1024 are clamped to 1024)
max_bytes = 40000
```

#### Project-Level Configuration (`<workspace>/.sakana/config.toml`)

```toml
# .sakana/config.toml — Project Configuration (committed to git)

[runtime.middleware_activation]
# Master switch for middleware in this workspace
enabled = true

[runtime.middleware_activation.modules]
# Selectively disable specific middleware for this repository
"@std/agents-md-loader" = true
"@std/read-before-write" = true
"@std/output-limit" = false
```
