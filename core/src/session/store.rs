//! The index of sessions across workspaces.
//!
//! SQLite at `$SAKANA_HOME/sessions.db`, shared by every frontend. The
//! transcript stays the trajectory; a row is what a list needs, and
//! [`SessionStore::backfill`] rebuilds rows from transcripts.
//!
//! A frontend opens the store and hands it to `AgentState::with_session_store`;
//! core never opens one itself. Writes from a session are best-effort. Schema
//! changes append an `M::up` to [`migrations`]; shipped entries are never edited.

use std::collections::HashSet;
use std::fs::{self, File, OpenOptions};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use anyhow::{ensure, Context, Result};
use rusqlite::{params, Connection, OptionalExtension};
use rusqlite_migration::{Migrations, M};
use serde::{Deserialize, Serialize};

use crate::agent::UiKind;
use crate::constants::path::{
    RELOCATED_FROM, RELOCATION_JOURNAL, RELOCATION_LOCK, SESSION_STORE_DB_FILE as DB_FILE,
};
use crate::constants::session_store::{BUSY_TIMEOUT, NAME_SIDECAR};
use crate::pathutils::{copy_tree, flush_dir, remove_tree, same_tree};
use crate::transcript::{self, Record};

fn migrations() -> Migrations<'static> {
    Migrations::new(vec![M::up(SCHEMA_V1), M::up(SCHEMA_V2)])
}

const SCHEMA_V1: &str = r#"
CREATE TABLE sessions (
  id               TEXT PRIMARY KEY,
  project          TEXT NOT NULL,
  ui_kind          TEXT,
  title            TEXT NOT NULL DEFAULT '',
  name             TEXT,
  model            TEXT NOT NULL DEFAULT '',
  reasoning_effort TEXT NOT NULL DEFAULT '',
  turns            INTEGER NOT NULL DEFAULT 0,
  created_at       INTEGER NOT NULL,
  updated_at       INTEGER NOT NULL
);
CREATE INDEX idx_sessions_project_updated ON sessions(project, updated_at DESC);
"#;

// A NULL name means no title; existing non-NULL names were all chosen manually.
const SCHEMA_V2: &str = r#"
ALTER TABLE sessions ADD COLUMN name_is_manual INTEGER NOT NULL DEFAULT 0;
UPDATE sessions SET name_is_manual = 1 WHERE name IS NOT NULL;
"#;

const SELECT_SESSION: &str = "SELECT id, project, ui_kind, title, name, model, reasoning_effort, \
                              turns, created_at, updated_at, name_is_manual FROM sessions";

/// One session, as the index knows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionRow {
    /// The transcript's file stem.
    pub id: String,
    /// The workspace the transcript lives under.
    pub project: PathBuf,
    /// The frontend that last opened it (`UiKind`'s display form); `None` when
    /// rebuilt from a transcript.
    pub ui_kind: Option<String>,
    /// The first user message, one line; shown when no title has been set.
    pub title: String,
    /// The displayed title when set, whether chosen by a person or generated.
    pub name: Option<String>,
    /// Whether the set name is user-chosen, rather than automatically generated.
    pub name_is_manual: bool,
    pub model: String,
    pub reasoning_effort: String,
    /// User messages so far.
    pub turns: u64,
    /// Unix epoch millis.
    pub created_ms: u64,
    /// Unix epoch millis of the last record appended.
    pub updated_ms: u64,
}

impl SessionRow {
    /// What to call the session on screen: its set title, else the opening prompt.
    pub fn label(&self) -> &str {
        self.name.as_deref().unwrap_or(&self.title)
    }
}

#[derive(Debug)]
pub struct SessionStore {
    conn: Mutex<Connection>,
}

impl SessionStore {
    /// The default location, `$SAKANA_HOME/sessions.db`; `None` without a home.
    pub fn default_path() -> Option<PathBuf> {
        Some(crate::project_config::global_config_dir()?.join(DB_FILE))
    }

    /// Open (creating) the store at `path` and bring its schema up to date.
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir).with_context(|| format!("create {}", dir.display()))?;
        }
        let conn = Connection::open(path)
            .with_context(|| format!("open session store {}", path.display()))?;
        // WAL cannot be set inside a transaction, and each migration runs in one.
        conn.pragma_update(None, "journal_mode", "WAL").ok();
        conn.busy_timeout(BUSY_TIMEOUT)?;
        Self::prepared(conn)
    }

    /// The store at [`Self::default_path`], or an in-memory one when it cannot
    /// be opened, logged once.
    pub fn open_default() -> Self {
        let opened = Self::default_path()
            .ok_or_else(|| anyhow::anyhow!("no home folder for $SAKANA_HOME"))
            .and_then(|path| Self::open(&path));
        opened.unwrap_or_else(|e| {
            log::warn!("session index unavailable ({e:#}); indexing this run only");
            Self::in_memory()
        })
    }

    pub fn in_memory() -> Self {
        Self::prepared(Connection::open_in_memory().expect("an in-memory sqlite"))
            .expect("the schema applies to an empty database")
    }

    fn prepared(mut conn: Connection) -> Result<Self> {
        migrations()
            .to_latest(&mut conn)
            .context("migrate session store")?;
        Ok(Self {
            conn: Mutex::new(conn),
        })
    }

    fn with_conn<T>(&self, f: impl FnOnce(&Connection) -> rusqlite::Result<T>) -> Result<T> {
        let conn = self.conn.lock().expect("session store mutex poisoned");
        Ok(f(&conn)?)
    }

    /// Register a spawn or resume. A new row dates from the id's millis; a
    /// known row only learns its opener, model and effort.
    pub fn opened(
        &self,
        id: &str,
        project: &Path,
        ui_kind: &UiKind,
        model: Option<&str>,
        effort: Option<&str>,
    ) -> Result<()> {
        let created = transcript::id_millis(id).unwrap_or_else(transcript::now_millis);
        let ui_kind = (!matches!(ui_kind, UiKind::Unknown)).then(|| ui_kind.to_string());
        self.with_conn(|conn| {
            conn.execute(
                "INSERT INTO sessions
                   (id, project, ui_kind, model, reasoning_effort, created_at, updated_at)
                 VALUES (?1, ?2, ?3, COALESCE(?4, ''), COALESCE(?5, ''), ?6, ?6)
                 ON CONFLICT(id) DO UPDATE SET
                   project = excluded.project,
                   ui_kind = COALESCE(?3, ui_kind),
                   model = COALESCE(?4, model),
                   reasoning_effort = COALESCE(?5, reasoning_effort)",
                params![id, project_key(project), ui_kind, model, effort, created],
            )?;
            Ok(())
        })
    }

    /// Mirror an appended record: `updated_at`, a turn per user message, the
    /// first one as title. Reads a record as [`transcript::summarize`] does, so
    /// live and backfilled rows agree.
    pub fn touch(&self, id: &str, record: &Record) -> Result<()> {
        let (turn, title) = match record {
            Record::Message { message, .. } if message.is_user_input() => (
                1, // increment turn counter only after a user message.
                // suggest one-line title only from the user message.
                transcript::one_line(message.content.as_deref().unwrap_or_default()),
            ),
            Record::Message { .. }
            | Record::Compaction { .. }
            | Record::Middleware { .. }
            | Record::Queue { .. }
            | Record::Accepted { .. }
            | Record::TurnFailed { .. }
            | Record::TokenUsage { .. } => (0, String::new()),
        };
        self.with_conn(|conn| {
            conn.execute(
                "UPDATE sessions SET
                   updated_at = ?2,
                   turns = turns + ?3,
                   title = CASE WHEN title = '' THEN ?4 ELSE title END
                 WHERE id = ?1",
                params![id, record.ts(), turn, title],
            )?;
            Ok(())
        })
    }

    /// Set a manual title, or clear any title with an empty one.
    pub fn rename(&self, id: &str, name: &str) -> Result<()> {
        let name = name.trim();
        self.with_conn(|conn| {
            conn.execute(
                "UPDATE sessions SET name = ?2,
                   name_is_manual = ?2 IS NOT NULL
                 WHERE id = ?1",
                params![id, (!name.is_empty()).then_some(name)],
            )?;
            Ok(())
        })
    }

    /// Try to store a generated title and report if it changed.
    ///
    /// This function returns `Ok(false)` when `title` does not satisfy the format, or
    /// the previous title is identical to the new one. The database error is propagated
    /// as `anyhow::Error`.
    pub(crate) fn set_generated_title(&self, id: &str, title: &str) -> Result<bool> {
        let title = title.trim();
        if title.is_empty() || title.chars().count() > 120 {
            return Ok(false);
        }
        self.with_conn(|conn| {
            Ok(conn.execute(
                "UPDATE sessions SET name = ?2 WHERE id = ?1 AND name_is_manual = 0
                 AND name IS NOT ?2",
                params![id, title],
            )? > 0)
        })
    }

    pub fn get(&self, id: &str) -> Result<Option<SessionRow>> {
        self.with_conn(|conn| {
            conn.prepare(&format!("{SELECT_SESSION} WHERE id = ?1"))?
                .query_row([id], session_row)
                .optional()
        })
    }

    /// Sessions of `project`, or of every project, newest activity first.
    pub fn list(&self, project: Option<&Path>) -> Result<Vec<SessionRow>> {
        self.with_conn(|conn| {
            conn.prepare(&format!(
                "{SELECT_SESSION} WHERE ?1 IS NULL OR project = ?1
                 ORDER BY updated_at DESC, id DESC"
            ))?
            .query_map([project.map(project_key)], session_row)?
            .collect()
        })
    }

    /// Drop the row. The transcript is the caller's to remove.
    pub fn delete(&self, id: &str) -> Result<()> {
        self.with_conn(|conn| {
            conn.execute("DELETE FROM sessions WHERE id = ?1", [id])?;
            Ok(())
        })
    }

    /// Index every transcript under `project` that has no row there, with its
    /// `.name` sidecar. A `<id>.events.jsonl` log beside a headless transcript
    /// is not a session. A row the id already has follows the transcript to this
    /// project, so a moved folder lists again once it is opened at its new
    /// path. Unreadable files are skipped.
    pub fn backfill(&self, project: &Path) -> Result<()> {
        let Ok(entries) = fs::read_dir(transcript::sessions_dir(project)) else {
            return Ok(());
        };
        let key = project_key(project);
        let known: HashSet<String> = self.with_conn(|conn| {
            conn.prepare("SELECT id FROM sessions WHERE project = ?1")?
                .query_map([&key], |r| r.get(0))?
                .collect()
        })?;
        for path in entries.flatten().map(|entry| entry.path()) {
            // Headless exec writes `<id>.events.jsonl` beside the transcript.
            // That file is a native event log, not a second session.
            if path
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.ends_with(".events.jsonl"))
            {
                continue;
            }
            let indexed = path.extension().is_none_or(|ext| ext != "jsonl")
                || path
                    .file_stem()
                    .is_none_or(|stem| known.contains(&*stem.to_string_lossy()));
            if indexed {
                continue;
            }
            let Some(summary) = transcript::summarize(&path) else {
                continue;
            };
            let name = fs::read_to_string(path.with_extension(NAME_SIDECAR))
                .ok()
                .map(|name| name.trim().to_owned())
                .filter(|name| !name.is_empty());
            self.with_conn(|conn| {
                conn.execute(
                    "INSERT INTO sessions
                       (id, project, title, name, name_is_manual, turns, created_at, updated_at)
                     VALUES (?1, ?2, ?3, ?4, ?4 IS NOT NULL, ?5, ?6, ?7)
                     ON CONFLICT(id) DO UPDATE SET project = excluded.project",
                    params![
                        summary.id,
                        key,
                        summary.title,
                        name,
                        summary.turns as u64,
                        summary.created_ms,
                        summary.updated_ms,
                    ],
                )?;
                Ok(())
            })?;
        }
        Ok(())
    }

    /// Move an idle session and its companion files to a new workspace.
    ///
    /// The destination must not exist. Failed moves retain either the source
    /// or a complete destination and a journal for [`Self::recover_relocation`].
    /// The caller must close its conversation before calling this function.
    #[allow(
        clippy::create_dir,
        reason = "the destination must fail if it already exists"
    )]
    pub fn relocate_session(&self, id: &str, destination: &Path) -> Result<()> {
        ensure!(transcript::is_valid_session_id(id), "invalid session id");
        let row = self.get(id)?.context("session not found")?;
        let parent = destination
            .parent()
            .context("destination needs a parent directory")?
            .canonicalize()?;
        let resolved = parent.join(
            destination
                .file_name()
                .context("destination needs a name")?,
        );
        ensure!(
            !resolved.starts_with(transcript::sessions_dir(&row.project)),
            "destination cannot be inside session files"
        );
        let source = transcript::session_file_path(&row.project, id);
        let lock = OpenOptions::new().read(true).write(true).open(&source)?;
        lock.try_lock().context("session is in use")?;
        // Never merge with an existing workspace or overwrite another archive.
        fs::create_dir(destination).context("create relocation destination")?;
        let destination_lock = File::create(destination.join(RELOCATION_LOCK))?;
        destination_lock
            .try_lock()
            .context("relocation is in progress")?;
        let mut journal = Relocation {
            id: id.to_owned(),
            source: row.project,
            ready: false,
            moved_at_ms: transcript::now_millis(),
        };
        let result = (|| -> Result<()> {
            write_journal(destination, &journal)?;
            let target = transcript::sessions_dir(destination);
            fs::create_dir_all(&target)?;
            for entry in session_entries(&journal.source, id)? {
                copy_tree(&entry, &target.join(entry.file_name().unwrap()))?;
            }
            flush_dir(&target)?;
            flush_dir(target.parent().unwrap())?;
            flush_dir(&parent)?;
            journal.ready = true;
            write_journal(destination, &journal)?;
            self.finish_relocation(destination, &journal)
        })();
        // Before the ready journal is durable, the source has not been touched.
        // Keep failed cleanup harmless and discoverable on the next attempt.
        if result.is_err() && !journal.ready {
            let _ = fs::remove_dir_all(destination);
        }
        drop(lock);
        result
    }

    /// Copy an idle session back into an existing workspace and switch its index.
    ///
    /// Existing session files are never overwritten. The caller owns cleanup of
    /// the retired source workspace after the index has been switched.
    #[allow(
        clippy::create_dir,
        reason = "each level is checked apart so a symlinked session directory is refused"
    )]
    pub fn restore_session(&self, id: &str, source: &Path, destination: &Path) -> Result<()> {
        ensure!(transcript::is_valid_session_id(id), "invalid session id");
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .open(transcript::session_file_path(source, id))?;
        lock.try_lock().context("session is in use")?;
        let target = transcript::sessions_dir(destination);
        for dir in [target.parent().unwrap(), &target] {
            if !dir.try_exists()? {
                fs::create_dir(dir)?;
            }
            ensure!(
                fs::symlink_metadata(dir)?.is_dir(),
                "invalid session directory"
            );
        }
        let mut entries = session_entries(source, id)?;
        let transcript = transcript::session_file_path(source, id);
        // Publish the transcript last so backfill never sees a partial copy.
        entries.sort_by_key(|path| path == &transcript);
        ensure!(entries.last() == Some(&transcript), "missing transcript");
        let stage = target.join(format!(".restore-{}", transcript::new_session_id()));
        fs::create_dir(&stage)?;
        let mut published = Vec::new();
        let result = (|| -> Result<()> {
            for entry in entries {
                let name = entry.file_name().unwrap();
                let staged = stage.join(name);
                let path = target.join(name);
                ensure!(!path.try_exists()?, "session file already exists");
                copy_tree(&entry, &staged)?;
                if staged.is_dir() {
                    fs::rename(&staged, &path)?;
                } else {
                    fs::hard_link(&staged, &path)?;
                }
                published.push(path);
            }
            flush_dir(&target)?;
            let changed = self.with_conn(|conn| {
                conn.execute(
                    "UPDATE sessions SET project = ?2 WHERE id = ?1 AND project = ?3",
                    params![id, project_key(destination), project_key(source)],
                )
            })?;
            ensure!(changed == 1, "session moved during restore");
            Ok(())
        })();
        if result.is_err() {
            for path in published.iter().rev() {
                let _ = remove_tree(path);
            }
        }
        let _ = fs::remove_dir_all(stage);
        result
    }

    /// Finish an interrupted relocation, or discard its incomplete copy.
    ///
    /// Returns whether this workspace contained a relocation journal. A changed
    /// or in-use source is left intact and reported as an error.
    pub fn recover_relocation(&self, destination: &Path) -> Result<bool> {
        let path = destination.join(RELOCATION_JOURNAL);
        let destination_lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(destination.join(RELOCATION_LOCK))?;
        destination_lock
            .try_lock()
            .context("relocation is in progress")?;
        if !path.try_exists()? {
            return Ok(false);
        }
        let journal: Relocation = serde_json::from_slice(&fs::read(path)?)?;
        ensure!(
            transcript::is_valid_session_id(&journal.id),
            "invalid relocation session id"
        );
        ensure!(
            project_key(destination) != project_key(&journal.source),
            "relocation source and destination must differ"
        );
        let source = transcript::session_file_path(&journal.source, &journal.id);
        let lock = match OpenOptions::new().read(true).write(true).open(source) {
            Ok(file) => {
                file.try_lock().context("session is in use")?;
                Some(file)
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(e.into()),
        };
        if journal.ready {
            self.finish_relocation(destination, &journal)?;
        } else {
            ensure!(
                lock.is_some(),
                "incomplete relocation has no source transcript"
            );
            fs::remove_dir_all(destination)?;
        }
        Ok(true)
    }

    fn finish_relocation(&self, destination: &Path, journal: &Relocation) -> Result<()> {
        let target = transcript::sessions_dir(destination);
        ensure!(
            transcript::session_file_path(destination, &journal.id).is_file(),
            "relocated transcript missing"
        );
        let entries = session_entries(&journal.source, &journal.id)?;
        // A process may have resumed the source since a crash. Never discard
        // new records or attachments in favor of the older staged copy.
        for entry in &entries {
            ensure!(
                same_tree(entry, &target.join(entry.file_name().unwrap()))?,
                "source changed after relocation; both copies retained"
            );
        }
        // Keep the transcript until last, so its lock protects companion cleanup.
        let transcript = transcript::session_file_path(&journal.source, &journal.id);
        for entry in entries.iter().filter(|p| **p != transcript) {
            remove_tree(entry)?;
        }
        if transcript.try_exists()? {
            fs::remove_file(&transcript)?;
        }
        if transcript::sessions_dir(&journal.source).is_dir() {
            flush_dir(&transcript::sessions_dir(&journal.source))?;
        }
        // Preserve all index metadata, including generated titles and timestamps.
        // If the index was lost, rebuild it from the destination transcript.
        self.backfill(destination)?;
        self.with_conn(|conn| {
            conn.execute(
                "UPDATE sessions SET project = ?2 WHERE id = ?1",
                params![journal.id, project_key(destination)],
            )?;
            Ok(())
        })?;
        // Keep the origin even if the caller crashes before saving its metadata.
        fs::rename(
            destination.join(RELOCATION_JOURNAL),
            destination.join(RELOCATED_FROM),
        )?;
        flush_dir(destination)?;
        Ok(())
    }
}

/// One spelling per directory, so `-C .`, a symlinked path and the path a GUI
/// project was added with meet on the same rows.
fn project_key(project: &Path) -> String {
    let absolute = std::path::absolute(project).unwrap_or_else(|_| project.to_path_buf());
    absolute
        .canonicalize()
        .unwrap_or(absolute)
        .to_string_lossy()
        .into_owned()
}

fn session_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<SessionRow> {
    Ok(SessionRow {
        id: r.get(0)?,
        project: PathBuf::from(r.get::<_, String>(1)?),
        ui_kind: r.get(2)?,
        title: r.get(3)?,
        name: r.get(4)?,
        name_is_manual: r.get(10)?,
        model: r.get(5)?,
        reasoning_effort: r.get(6)?,
        turns: r.get(7)?,
        created_ms: r.get(8)?,
        updated_ms: r.get(9)?,
    })
}

/// The on-disk marker of a relocation, written before and after the copy.
#[derive(Serialize, Deserialize)]
struct Relocation {
    id: String,
    source: PathBuf,
    ready: bool,
    #[serde(default)]
    moved_at_ms: u64,
}

/// Every transcript and companion file a workspace holds under `id`.
fn session_entries(workspace: &Path, id: &str) -> Result<Vec<PathBuf>> {
    let entries = match fs::read_dir(transcript::sessions_dir(workspace)) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e.into()),
    };
    let mut paths = Vec::new();
    for entry in entries {
        let entry = entry?;
        if entry
            .file_name()
            .to_string_lossy()
            .starts_with(&format!("{id}."))
        {
            paths.push(entry.path());
        }
    }
    Ok(paths)
}

/// Replace the journal atomically, so a crash leaves either the old or new one.
fn write_journal(destination: &Path, journal: &Relocation) -> Result<()> {
    let tmp = destination.join(format!("{RELOCATION_JOURNAL}.tmp"));
    let mut file = File::create(&tmp)?;
    serde_json::to_writer(&mut file, journal)?;
    file.sync_all()?;
    fs::rename(tmp, destination.join(RELOCATION_JOURNAL))?;
    flush_dir(destination)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::message::Message;
    use crate::transcript::{session_file_path, Transcript};

    fn store(dir: &Path) -> SessionStore {
        SessionStore::open(&dir.join("sessions.db")).unwrap()
    }

    fn message_at(ts: u64, message: Message) -> Record {
        Record::Message { ts, message }
    }

    /// A row dates from its id; records set `updated_at`, user messages count
    /// as turns and the first becomes the title; reopening is not activity.
    #[test]
    fn opened_and_touch_build_the_row() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(dir.path());
        let project = dir.path().join("proj");
        let id = "0000000005000-abcd0000";

        store
            .opened(id, &project, &UiKind::Cli, Some("fugu"), Some("high"))
            .unwrap();
        let row = store.get(id).unwrap().unwrap();
        assert_eq!((row.created_ms, row.updated_ms, row.turns), (5000, 5000, 0));
        assert_eq!(row.ui_kind.as_deref(), Some("cli"));
        assert_eq!(row.model, "fugu");
        assert_eq!(row.project, project);

        let long = "x".repeat(400);
        store
            .touch(id, &message_at(5001, Message::system("be helpful")))
            .unwrap();
        store
            .touch(
                id,
                &message_at(5002, Message::user("fix the\n flaky  test")),
            )
            .unwrap();
        store
            .touch(id, &message_at(5003, Message::assistant("found it")))
            .unwrap();
        store
            .touch(id, &message_at(5004, Message::user(&long)))
            .unwrap();
        // Attachments alone are a turn too.
        store
            .touch(id, &message_at(5005, Message::user("")))
            .unwrap();
        store
            .touch(
                id,
                &message_at(
                    5006,
                    Message {
                        author: Some("agent-child".to_owned()),
                        ..Message::user("child report")
                    },
                ),
            )
            .unwrap();
        let row = store.get(id).unwrap().unwrap();
        assert_eq!((row.turns, row.updated_ms), (3, 5006));
        assert_eq!(row.title, "fix the flaky test");
        assert!(!row.name_is_manual);

        store
            .opened(id, &project, &UiKind::Gui, Some("fugu-max"), None)
            .unwrap();
        let row = store.get(id).unwrap().unwrap();
        assert_eq!(row.ui_kind.as_deref(), Some("gui"));
        assert_eq!(row.model, "fugu-max");
        assert_eq!(
            row.reasoning_effort, "high",
            "no effort given changes nothing"
        );
        assert_eq!((row.updated_ms, row.turns), (5006, 3));
        assert!(store.get("nope").unwrap().is_none());
    }

    /// The name is the label while set; clearing hands the label back.
    #[test]
    fn name_wins_over_title_until_cleared() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(dir.path());
        let id = "0000000001000-aaaaaaaa";
        store
            .opened(id, dir.path(), &UiKind::Cli, None, None)
            .unwrap();
        store
            .touch(id, &Record::message(Message::user("cat README.md for me")))
            .unwrap();
        assert_eq!(
            store.get(id).unwrap().unwrap().label(),
            "cat README.md for me"
        );

        store.rename(id, "  the readme spelunk ").unwrap();
        let row = store.get(id).unwrap().unwrap();
        assert_eq!(row.name.as_deref(), Some("the readme spelunk"));
        assert!(row.name_is_manual);
        assert_eq!(row.label(), "the readme spelunk");

        store.rename(id, "").unwrap();
        let row = store.get(id).unwrap().unwrap();
        assert_eq!(row.name, None);
        assert!(!row.name_is_manual);
        assert_eq!(row.label(), "cat README.md for me");
    }

    #[test]
    fn generated_titles_persist_without_overwriting_manual_names_or_activity() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(dir.path());
        let id = "0000000001000-aaaaaaaa";
        store
            .opened(id, dir.path(), &UiKind::Gui, None, None)
            .unwrap();
        store
            .touch(id, &Record::message(Message::user("How do I fix this?")))
            .unwrap();
        let updated_ms = store.get(id).unwrap().unwrap().updated_ms;

        assert!(store
            .set_generated_title(id, "  Rust build errors  ")
            .unwrap());
        let row = store.get(id).unwrap().unwrap();
        assert_eq!(row.label(), "Rust build errors");
        assert!(!row.name_is_manual);
        assert_eq!(row.updated_ms, updated_ms);
        assert!(!store.set_generated_title(id, "Rust build errors").unwrap());
        assert!(store
            .set_generated_title(id, "Rust dependency errors")
            .unwrap());

        store.rename(id, "My project").unwrap();
        assert!(!store.set_generated_title(id, "Ignored").unwrap());
        assert_eq!(store.get(id).unwrap().unwrap().label(), "My project");
        store.rename(id, "").unwrap();
        assert_eq!(
            store.get(id).unwrap().unwrap().label(),
            "How do I fix this?"
        );
        assert!(store.set_generated_title(id, "New topic").unwrap());
        assert!(!store.set_generated_title(id, "   ").unwrap());
        assert!(!store.set_generated_title(id, &"x".repeat(121)).unwrap());
        assert!(!store.set_generated_title("missing", "Title").unwrap());
    }

    /// Listing is newest activity first, by project or across all of them.
    #[test]
    fn list_orders_by_activity_and_filters_by_project() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(dir.path());
        let a = dir.path().join("a");
        let b = dir.path().join("b");
        for (id, project) in [
            ("0000000001000-aaaaaaaa", &a),
            ("0000000002000-bbbbbbbb", &a),
            ("0000000003000-cccccccc", &b),
        ] {
            store.opened(id, project, &UiKind::Cli, None, None).unwrap();
        }
        store
            .touch(
                "0000000001000-aaaaaaaa",
                &message_at(9000, Message::user("old but busy")),
            )
            .unwrap();

        let ids = |rows: Vec<SessionRow>| rows.into_iter().map(|r| r.id).collect::<Vec<_>>();
        assert_eq!(
            ids(store.list(Some(&a)).unwrap()),
            ["0000000001000-aaaaaaaa", "0000000002000-bbbbbbbb"]
        );
        assert_eq!(
            ids(store.list(None).unwrap()),
            [
                "0000000001000-aaaaaaaa",
                "0000000003000-cccccccc",
                "0000000002000-bbbbbbbb"
            ]
        );
        store.delete("0000000001000-aaaaaaaa").unwrap();
        assert_eq!(
            ids(store.list(Some(&a)).unwrap()),
            ["0000000002000-bbbbbbbb"]
        );
    }

    /// A transcript with no row is indexed from the log with its name sidecar
    /// and no opener; rows already present are left alone, names included.
    #[test]
    fn backfill_indexes_transcripts_and_imports_names() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(dir.path());
        let project = dir.path().join("proj");
        let old = "0000000004000-dddddddd";
        {
            let tx = Transcript::open(&project, old);
            tx.append(&message_at(4001, Message::system("be helpful")));
            tx.append(&message_at(4500, Message::user("port the picker")));
            tx.append(&message_at(4600, Message::assistant("on it")));
        }
        std::fs::write(
            session_file_path(&project, old).with_extension("name"),
            "the picker port\n",
        )
        .unwrap();
        let live = "0000000005000-eeeeeeee";
        Transcript::open(&project, live).append(&Record::message(Message::user("live")));
        store
            .opened(live, &project, &UiKind::Cli, None, None)
            .unwrap();
        store.rename(live, "chosen here").unwrap();
        std::fs::write(
            session_file_path(&project, live).with_extension("name"),
            "stale sidecar\n",
        )
        .unwrap();

        store.backfill(&project).unwrap();
        let row = store.get(old).unwrap().unwrap();
        assert_eq!(row.title, "port the picker");
        assert_eq!(row.name.as_deref(), Some("the picker port"));
        assert!(row.name_is_manual);
        assert_eq!(row.ui_kind, None);
        assert_eq!((row.turns, row.created_ms, row.updated_ms), (1, 4000, 4600));
        assert_eq!(row.project, project.canonicalize().unwrap());
        assert_eq!(
            store.get(live).unwrap().unwrap().name.as_deref(),
            Some("chosen here")
        );
        store.backfill(&project).unwrap();
        store.backfill(&dir.path().join("empty")).unwrap();
        assert_eq!(store.list(Some(&project)).unwrap().len(), 2);
    }

    /// A folder moved on disk lists again once it is indexed at its new path:
    /// its rows follow the transcripts, name and all.
    #[test]
    fn backfill_follows_a_moved_folder() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(dir.path());
        let before = dir.path().join("before");
        let id = "0000000006000-ffffffff";
        Transcript::open(&before, id).append(&Record::message(Message::user("hi")));
        store.opened(id, &before, &UiKind::Gui, None, None).unwrap();
        store.rename(id, "kept").unwrap();

        let after = dir.path().join("after");
        std::fs::rename(&before, &after).unwrap();
        store.backfill(&after).unwrap();

        let rows = store.list(Some(&after)).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].project, after.canonicalize().unwrap());
        assert_eq!(rows[0].name.as_deref(), Some("kept"));
        assert!(store.list(Some(&before)).unwrap().is_empty());
    }

    /// Headless runs write `<id>.events.jsonl` beside the transcript; that
    /// file is native events, not a second session.
    #[test]
    fn backfill_does_not_index_event_sidecar_files() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(dir.path());
        let project = dir.path().join("proj");
        let id = "0000000007000-gggggggg";
        Transcript::open(&project, id).append(&Record::message(Message::user("hi")));
        let events = session_file_path(&project, id).with_extension("events.jsonl");
        std::fs::write(&events, r#"{"id":"s","msg":{"type":"turn_started"}}"#).unwrap();

        store.backfill(&project).unwrap();
        assert_eq!(
            store.list(Some(&project)).unwrap().len(),
            1,
            "only the transcript row, not the events sidecar"
        );
    }

    const RELOCATION_ID: &str = "0000000001000-abcdef01";

    fn relocation_fixture(root: &Path) -> (SessionStore, PathBuf) {
        let source = root.join("source");
        fs::create_dir_all(transcript::sessions_dir(&source)).unwrap();
        fs::write(
            transcript::session_file_path(&source, RELOCATION_ID),
            "{\"type\":\"message\",\"ts\":1000,\"role\":\"user\",\"content\":\"hello\"}\n",
        )
        .unwrap();
        let files = transcript::sessions_dir(&source).join(format!("{RELOCATION_ID}.files"));
        fs::create_dir_all(&files).unwrap();
        fs::write(files.join("attached.txt"), "attachment").unwrap();
        fs::write(source.join("generated.txt"), "work product").unwrap();
        fs::write(source.join("existing.txt"), "project file").unwrap();
        let store = SessionStore::in_memory();
        store.backfill(&source).unwrap();
        store
            .opened(
                RELOCATION_ID,
                &source,
                &UiKind::Cli,
                Some("test-model"),
                Some("high"),
            )
            .unwrap();
        store.rename(RELOCATION_ID, "My session").unwrap();
        (store, source)
    }

    #[test]
    fn relocation_keeps_attachments_and_metadata_but_leaves_workspace_files() {
        let root = tempfile::tempdir().unwrap();
        let (store, source) = relocation_fixture(root.path());
        let before = store.get(RELOCATION_ID).unwrap().unwrap();
        let destination = root.path().join("destination");
        store.relocate_session(RELOCATION_ID, &destination).unwrap();
        let after = store.get(RELOCATION_ID).unwrap().unwrap();
        assert_eq!(
            after,
            SessionRow {
                project: destination.canonicalize().unwrap(),
                ..before
            }
        );
        assert!(!transcript::session_file_path(&source, RELOCATION_ID).exists());
        assert!(transcript::session_file_path(&destination, RELOCATION_ID).exists());
        assert_eq!(
            fs::read_to_string(
                transcript::sessions_dir(&destination)
                    .join(format!("{RELOCATION_ID}.files/attached.txt"))
            )
            .unwrap(),
            "attachment"
        );
        assert!(source.join("generated.txt").exists());
        assert!(source.join("existing.txt").exists());
        assert!(!destination.join("generated.txt").exists());
        store.backfill(&source).unwrap();
        assert!(store.list(Some(&source)).unwrap().is_empty());
        assert!(!store.recover_relocation(&destination).unwrap());
    }

    #[test]
    fn relocation_refuses_live_transcript_and_existing_destination() {
        let root = tempfile::tempdir().unwrap();
        let (store, source) = relocation_fixture(root.path());
        let destination = root.path().join("destination");
        let transcript = transcript::Transcript::open(&source, RELOCATION_ID);
        assert!(store.relocate_session(RELOCATION_ID, &destination).is_err());
        assert!(!destination.exists());
        drop(transcript);
        fs::create_dir_all(&destination).unwrap();
        assert!(store.relocate_session(RELOCATION_ID, &destination).is_err());
        assert!(transcript::session_file_path(&source, RELOCATION_ID).exists());
    }

    fn stage_relocation(source: &Path, destination: &Path) {
        fs::create_dir_all(destination).unwrap();
        fs::create_dir_all(transcript::sessions_dir(destination)).unwrap();
        for entry in session_entries(source, RELOCATION_ID).unwrap() {
            copy_tree(
                &entry,
                &transcript::sessions_dir(destination).join(entry.file_name().unwrap()),
            )
            .unwrap();
        }
        write_journal(
            destination,
            &Relocation {
                id: RELOCATION_ID.into(),
                source: source.into(),
                ready: true,
                moved_at_ms: 0,
            },
        )
        .unwrap();
    }

    #[test]
    fn recovery_finishes_after_files_moved_before_index_update() {
        let root = tempfile::tempdir().unwrap();
        let (store, source) = relocation_fixture(root.path());
        let destination = root.path().join("destination");
        stage_relocation(&source, &destination);
        transcript::remove_session_files(&source, RELOCATION_ID).unwrap();
        assert!(store.recover_relocation(&destination).unwrap());
        assert_eq!(
            store.get(RELOCATION_ID).unwrap().unwrap().project,
            destination.canonicalize().unwrap()
        );
        assert!(destination.join(RELOCATED_FROM).exists());
    }

    #[test]
    fn recovery_never_discards_new_source_records() {
        let root = tempfile::tempdir().unwrap();
        let (store, source) = relocation_fixture(root.path());
        let destination = root.path().join("destination");
        stage_relocation(&source, &destination);
        fs::write(
            transcript::session_file_path(&source, RELOCATION_ID),
            "new records",
        )
        .unwrap();
        assert!(store.recover_relocation(&destination).is_err());
        assert_eq!(
            fs::read_to_string(transcript::session_file_path(&source, RELOCATION_ID)).unwrap(),
            "new records"
        );
        assert!(destination.join(RELOCATION_JOURNAL).exists());
    }

    #[test]
    fn recovery_discards_only_incomplete_copy() {
        let root = tempfile::tempdir().unwrap();
        let (store, source) = relocation_fixture(root.path());
        let destination = root.path().join("destination");
        fs::create_dir_all(&destination).unwrap();
        write_journal(
            &destination,
            &Relocation {
                id: RELOCATION_ID.into(),
                source: source.clone(),
                ready: false,
                moved_at_ms: 0,
            },
        )
        .unwrap();
        assert!(store.recover_relocation(&destination).unwrap());
        assert!(!destination.exists());
        assert!(transcript::session_file_path(&source, RELOCATION_ID).exists());
    }

    #[test]
    fn relocation_refuses_destination_inside_attachments() {
        let root = tempfile::tempdir().unwrap();
        let (store, source) = relocation_fixture(root.path());
        let destination =
            transcript::sessions_dir(&source).join(format!("{RELOCATION_ID}.files/archive"));
        assert!(store.relocate_session(RELOCATION_ID, &destination).is_err());
        assert!(!destination.exists());
        assert!(transcript::session_file_path(&source, RELOCATION_ID).exists());
    }

    #[cfg(unix)]
    #[test]
    fn relocation_failure_keeps_source_and_does_not_follow_symlinks() {
        let root = tempfile::tempdir().unwrap();
        let (store, source) = relocation_fixture(root.path());
        std::os::unix::fs::symlink(
            source.join("existing.txt"),
            transcript::sessions_dir(&source).join(format!("{RELOCATION_ID}.files/link")),
        )
        .unwrap();
        let destination = root.path().join("destination");
        assert!(store.relocate_session(RELOCATION_ID, &destination).is_err());
        assert!(transcript::session_file_path(&source, RELOCATION_ID).exists());
        assert_eq!(
            store.get(RELOCATION_ID).unwrap().unwrap().project,
            source.canonicalize().unwrap()
        );
        assert!(!destination.exists());
        assert_eq!(
            fs::read_to_string(source.join("existing.txt")).unwrap(),
            "project file"
        );
    }
}
