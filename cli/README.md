# sakana

The terminal frontend for [sakanacode-core](../core/README.md). The core
library runs in-process and owns the agent logic.

See the **[CLI user guide](../docs/USER_GUIDE.md#2-interactive-cli-sakana-tui)**
for a walkthrough or [Support](../SUPPORT.md) for help and bug reports.

```bash
sakana                        # launch the interactive terminal UI (TUI)
sakana -i "fix the tests"     # launch the TUI and submit a first prompt
sakana resume                 # pick a past session in this workspace to reopen
sakana resume --last          # reopen the most recently active session
sakana resume "flaky hunt"    # reopen a session by its /rename name or short ID
sakana resume --last --fork   # continue in a copy of a session, leaving the original as it is
sakana exec "fix the tests"   # run one prompt headlessly and exit
echo "prompt" | sakana -p     # pipe a prompt in from stdin
sakana exec … --json          # emit machine-readable JSONL event stream
sakana exec … -o out.md       # write the final assistant message to a file
sakana login                  # browser sign-in; stores the key on this machine
sakana login --manual         # paste a key instead (default over SSH / headless)
sakana login --browser        # force the browser flow
sakana logout                 # remove the stored key
sakana doctor                 # report effective config, auth, and sandbox state
sakana update                 # install the latest release (release builds)
sakana module list            # list middleware modules + load status
sakana module check <path>    # validate one module (middleware or engine)
sakana module new @me/guard --kind middleware --language go --hooks tool.before_execute
sakana module build guard/manifest.toml
```

## Interactive TUI (`sakana` & `sakana resume`)

Running `sakana` (or `sakana resume`) opens the interactive terminal UI in the
current workspace (`-C` / `--cwd <DIR>` overrides the workspace directory).

### Slash commands

Type `/` in the composer to open the command palette (`Up`/`Down` to select,
`Tab` to complete, `Enter` to run):

| Command | Description |
| --- | --- |
| `/help` | List the commands and keyboard shortcuts |
| `/status` | Show the session, model, reasoning effort, workspace, permissions, network, and web search state |
| `/usage` | Show plan usage percentages and when limits reset |
| `/model [name]` | Switch the model and reasoning effort |
| `/effort [level]` | Switch the reasoning effort (`high`, `xhigh`) |
| `/compact` | Compact the conversation to free up context |
| `/copy` | Copy the last response to the clipboard |
| `/edit [seed]` | Edit the prompt in `$VISUAL` or `$EDITOR` |
| `/clear` | Clear the screen and start a new chat |
| `/resume` | Reopen a past session in this workspace |
| `/fork` | Continue in a copy of this session |
| `/rename <name>` | Name this session so `/resume` can find it |
| `/login` | Sign in and store an API key on this machine |
| `/logout` | Sign out and remove the stored API key |
| `/exit` (alias: `/quit`) | Quit Sakana Code |

### Keyboard shortcuts

| Key | Action |
| --- | --- |
| `Enter` | Submit prompt (or insert newline if the line ends with `\`) |
| `Shift+Enter` / `Alt+Enter` / `Ctrl+Enter` / `Ctrl+J` | Insert a newline without sending |
| `Up` / `Down` | Move across lines in a multi-line draft, or recall previous / next prompt at the top/bottom edge |
| `Ctrl+R` | Search earlier prompts for the text you type (`Ctrl+R` again for an older match, `Enter` to edit it in the composer, `Esc` to go back to your draft) |
| `Shift+Tab` | Switch permission mode between `workspace-write` and `read-only` (from `full-access`, back to `workspace-write`) |
| `Ctrl+G` | Edit the current prompt in `$VISUAL` or `$EDITOR` |
| `Ctrl+O` | Open the tool call view: every tool call this session, the selected one with its full command and output (`Esc` returns to the chat; the turn keeps running) |
| `Ctrl+Z` | Undo the last composer edit |
| `Alt+Left` / `Alt+Right` (or `Alt+B` / `Alt+F`) | Move cursor by word |
| `Ctrl+A` / `Ctrl+E` (or `Home` / `End`) | Jump to the start / end of the line |
| `Ctrl+W` / `Alt+Backspace` | Delete the word before the cursor |
| `Ctrl+U` / `Ctrl+K` | Delete to the start / end of the line |
| `Esc` | Stop the running response, close an open modal, or press twice to clear what you typed |
| `Ctrl+C` | Stop a running turn, clear non-empty input, or press twice on empty input to quit |
| `Ctrl+D` | Stop a running turn, or quit when the composer is empty |

## Headless & scripting (`sakana exec` / `-p`)

Use `sakana exec [PROMPT]` or `-p` / `--prompt [PROMPT]` for non-interactive
automation and shell pipelines. Omit `PROMPT` (or pass `-`) to read the prompt
from `stdin`:

Headless runs load repository instructions without a trust prompt. Only run
them on code you trust. For untrusted code, use an isolated CI runner without
access to sensitive credentials and with restricted network access.
`--deny-network` limits shell commands, not Sakana Code's own model connection.

```sh
# Direct prompt
sakana exec "run cargo test and summarize any failures"

# Stdin pipeline
echo "review the current git diff for bugs" | sakana -p
cat prompt.txt | sakana exec -

# Machine-readable JSONL event stream on stdout + save final message
sakana exec "generate release notes" --json -o RELEASE_NOTES.md
```

### Global & headless flags

| Flag | Description |
| --- | --- |
| `-p, --prompt [PROMPT]` | Run one prompt headlessly and exit (shorthand for `exec`) |
| `-i, --prompt-interactive <PROMPT>` | Start the TUI on a new session and submit `PROMPT` first (not with `-p` or a subcommand) |
| `-C, --cwd <DIR>` (alias: `--cd`) | Working directory for the session |
| `--model <NAME>` | Override the model for this run (over `SAKANA_MODEL`) |
| `--effort <NAME>` | Override reasoning effort (`high`, `xhigh`; over `SAKANA_REASONING_EFFORT`) |
| `--permission-mode <MODE>` | Sandbox mode: `read-only`, `workspace-write` (default), or `full-access` |
| `--yolo` | Shorthand for `--permission-mode full-access` |
| `--deny-network` | Block network access in sandboxed shell commands |
| `--no-web-search` | Disable the provider's `web_search` tool for this run |
| `--json` | Emit JSONL events (`exec` / `-p`) |
| `-o, --output-last-message <PATH>` | Write the final assistant message to `<PATH>` (`exec` / `-p`) |

## Auth & environment

- Signed macOS release builds use the system Keychain (service `sakanacode`).
  Linux builds and default source builds use `$SAKANA_HOME/credentials.json`
  (owner-only, plain text; `SAKANA_HOME` defaults to `~/.sakana`).
- Env: `SAKANA_API_KEY`, `SAKANA_MODEL`, and `SAKANA_REASONING_EFFORT` override the defaults.
- Theme: the terminal UI asks the terminal for its background and paints a
  dark or a light palette to match; `SAKANA_THEME=dark` or `light` forces one.
- Web search: the provider's `web_search` tool is on by default. Switch it
  off for one run with `--no-web-search`, or persistently with
  `[runtime.client] web_search = false` in `$SAKANA_HOME/config.toml`.
  `doctor` reports the effective setting.
- Configuration reference: see [Configuration Reference (`config.toml`)](../docs/USER_GUIDE.md#4-configuration-reference-configtoml) for supported keys, types, precedence, and working examples.
- `doctor` exits non-zero when no key is configured, so it works as a
  preflight check in scripts.

## Updates

Install Sakana Code CLI with our auto-installer:

```bash
curl -fsSL https://dl.code.sakana.ai/cli/install.sh | sh
```

Each version lives in `$SAKANA_HOME/cli/versions/<version>`; `current` points
at the one `~/.local/bin/sakana` runs. The terminal UI checks for a new
release channel shortly after launch and every six hours, installs it in the 
background, and shows
`✓ updated to <version> · restart to apply` at the bottom right. Open sessions
keep their version; the next launch runs the new one.

- `sakana update` installs the latest release now.
- `SAKANA_DISABLE_AUTOUPDATE=1` stops the background install.
- `sakana install` adopts the running release binary and repairs the link.
  When `~/.local/bin` is not on your PATH, it adds one line to your shell's
  profile (`.zshrc`, bash's login profile on macOS or `.bashrc`, or fish's
  `conf.d`); `SAKANA_NO_MODIFY_PATH=1` skips that.
- `doctor` reports the install line.
- `sakana show-third-party-licenses` pages the dependency license texts the
  release binary embeds (in `less`); source builds do not carry the command.
- Source builds (`cargo build`) never update themselves.

## Build

```bash
cd cli
cargo build --release
cargo test
```
