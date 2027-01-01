//! The one SQLite file (ADR 0052 A4). It is the truth; labels and comments are a view of it. It holds no secret (A5).

use std::fs::OpenOptions;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use agents_forge::{Issue, IssueId};
use rusqlite::{Connection, OptionalExtension, Row, TransactionBehavior, params};
use sha2::{Digest, Sha256};

use crate::state::TaskState;
use crate::text::clip;

/// Raise it with every change of the tables, and add the step from the older number in `migrate`.
const SCHEMA: i64 = 1;
/// GitHub's own limit of an issue body. A longer text is not cut: the session would get half a task.
pub(crate) const MAX_BODY: usize = 65_536;
pub(crate) const MAX_TITLE: usize = 512;

const TABLES: &str = "
CREATE TABLE worker (
  id INTEGER PRIMARY KEY, name TEXT NOT NULL, look INTEGER NOT NULL
);
CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
CREATE TABLE task (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  forge TEXT NOT NULL, repository TEXT NOT NULL, issue INTEGER NOT NULL,
  state TEXT NOT NULL, state_since INTEGER NOT NULL,
  priority INTEGER NOT NULL, vacation INTEGER NOT NULL, dependencies TEXT NOT NULL, scope TEXT NOT NULL,
  title TEXT NOT NULL, body TEXT NOT NULL, text_hash TEXT NOT NULL,
  base_commit TEXT, worker INTEGER, branch TEXT NOT NULL DEFAULT '', pr INTEGER,
  attempts INTEGER NOT NULL DEFAULT 0, fix_rounds INTEGER NOT NULL DEFAULT 0,
  created_at INTEGER NOT NULL, started_at INTEGER, finished_at INTEGER,
  active_seconds INTEGER NOT NULL DEFAULT 0, seen_at INTEGER,
  checked_at INTEGER NOT NULL DEFAULT 0, fingerprint TEXT, asked INTEGER NOT NULL DEFAULT 0,
  -- a message the next resume delivers, and the last piece of work of the pull request that was taken
  tell_id TEXT, tell_text TEXT, work_id TEXT, released TEXT,
  wanted TEXT, paused_for TEXT, resume_at INTEGER, note TEXT NOT NULL DEFAULT '',
  label_shown TEXT, cleaned INTEGER NOT NULL DEFAULT 0
);
-- one task that is not over per issue (A4)
CREATE UNIQUE INDEX one_live_task ON task (forge, repository, issue) WHERE state NOT IN ('done', 'cancelled');
CREATE TABLE session (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  task_id INTEGER NOT NULL REFERENCES task (id),
  runtime TEXT NOT NULL, runtime_id TEXT NOT NULL UNIQUE, vm TEXT NOT NULL,
  started INTEGER NOT NULL DEFAULT 0, ended INTEGER NOT NULL DEFAULT 0, started_at INTEGER NOT NULL, last_event_at INTEGER,
  event_offset INTEGER NOT NULL DEFAULT 0, handoff TEXT NOT NULL DEFAULT '',
  activity TEXT, activity_at INTEGER, subagent TEXT
);
CREATE TABLE question (
  task_id INTEGER NOT NULL REFERENCES task (id),
  n INTEGER NOT NULL, id TEXT NOT NULL, session_id INTEGER NOT NULL REFERENCES session (id),
  text TEXT NOT NULL, options TEXT NOT NULL, comment_id INTEGER, asked_at INTEGER NOT NULL,
  answer TEXT, answered_by INTEGER, delivered_at INTEGER,
  -- set when the answer releases the held paths of this head
  releases TEXT,
  PRIMARY KEY (task_id, n)
);
-- what a person is told about (`question-asked`, `pr-opened`, `waiting-limit`, `task-failed`), until it is sent
CREATE TABLE notice (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  task_id INTEGER REFERENCES task (id), at INTEGER NOT NULL, kind TEXT NOT NULL, sent INTEGER NOT NULL DEFAULT 0
);
CREATE TABLE event (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  task_id INTEGER REFERENCES task (id), at INTEGER NOT NULL, kind TEXT NOT NULL, detail TEXT NOT NULL
);
";

#[derive(Debug)]
pub enum Error {
    Sql(rusqlite::Error),
    Io(std::io::Error),
    /// The file was written by a newer program (A4).
    NewerSchema(i64),
    NoSuchTask(i64),
    NotAllowed {
        from: TaskState,
        to: TaskState,
    },
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Sql(e) => write!(f, "task store: {e}"),
            Self::Io(e) => write!(f, "task store: {e}"),
            Self::NewerSchema(n) => write!(
                f,
                "task store: schema {n} is newer than this program knows ({SCHEMA})"
            ),
            Self::NoSuchTask(id) => write!(f, "no task {id}"),
            Self::NotAllowed { from, to } => {
                write!(f, "a task cannot go from {} to {}", from.name(), to.name())
            }
        }
    }
}

impl std::error::Error for Error {}

impl From<rusqlite::Error> for Error {
    fn from(e: rusqlite::Error) -> Self {
        Self::Sql(e)
    }
}

impl From<std::io::Error> for Error {
    fn from(e: std::io::Error) -> Self {
        Self::Io(e)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Task {
    pub id: i64,
    pub issue: IssueId,
    pub state: TaskState,
    pub title: String,
    pub body: String,
    pub text_hash: String,
    pub branch: String,
    pub pr: Option<u64>,
    pub note: String,
    pub priority: i64,
    pub vacation: bool,
    pub scope: Vec<String>,
    pub(crate) created_at: i64,
    pub(crate) active_seconds: i64,
    pub(crate) seen_at: Option<i64>,
    pub(crate) checked_at: i64,
    pub(crate) fingerprint: Option<String>,
    pub(crate) asked: bool,
    pub(crate) tell: Option<(String, String)>,
    pub(crate) work_id: Option<String>,
    pub fix_rounds: u32,
    pub(crate) released: Option<String>,
    /// The commit the current session started from.
    pub(crate) base: Option<String>,
    pub(crate) paused_for: Option<String>,
    pub(crate) resume_at: Option<i64>,
    pub(crate) label_shown: Option<String>,
}

impl Task {
    pub(crate) fn vm(&self) -> String {
        format!("agent-t{}", self.id)
    }
}

/// What a person asked for (A2); the next tick acts on it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Wanted {
    Pause,
    Resume,
    Cancel,
    Retry,
}

impl Wanted {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Pause => "pause",
            Self::Resume => "resume",
            Self::Cancel => "cancel",
            Self::Retry => "retry",
        }
    }

    fn from_name(name: &str) -> Option<Self> {
        [Self::Pause, Self::Resume, Self::Cancel, Self::Retry]
            .into_iter()
            .find(|w| w.name() == name)
    }
}

#[derive(Debug, Clone)]
pub(crate) struct Session {
    pub id: i64,
    pub runtime_id: String,
    pub started: bool,
    pub offset: u64,
    pub handoff: String,
}

#[derive(Debug, Clone)]
pub(crate) struct OpenQuestion {
    pub n: i64,
    pub id: String,
    pub text: String,
    pub options: Vec<String>,
    pub comment: Option<u64>,
    pub answer: Option<String>,
    pub releases: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Notice {
    pub id: i64,
    pub task: Option<i64>,
    pub at: i64,
    pub kind: String,
}

/// A task as a read shows it (A17 to A22).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskView {
    pub task: i64,
    pub issue: IssueId,
    pub state: TaskState,
    pub state_since: i64,
    /// `-` when unknown or the session is not running (A19).
    pub activity: String,
    pub activity_at: Option<i64>,
    pub subagent: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NeedsPerson {
    Answer(i64),
    Review(i64),
    Failed(i64),
    SignIn,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Overview {
    pub node_id: String,
    pub orchestrator_id: String,
    /// `managed`: nothing here produces `observed` (A18).
    pub kind: &'static str,
    /// The end of the last completed tick (A21).
    pub as_of: Option<i64>,
    pub tasks: Vec<TaskView>,
    pub needs_person: Vec<NeedsPerson>,
}

pub struct Store {
    pub(crate) db: Connection,
    pub(crate) path: PathBuf,
}

const TASK_COLUMNS: &str = "id, forge, repository, issue, state, title, body, text_hash, branch, pr, note, paused_for, resume_at, label_shown, priority, vacation, scope, \
     created_at, active_seconds, seen_at, checked_at, fingerprint, asked, tell_id, tell_text, work_id, fix_rounds, released, base_commit";

fn task_of(row: &Row<'_>) -> rusqlite::Result<Task> {
    let state: String = row.get(4)?;
    Ok(Task {
        id: row.get(0)?,
        issue: IssueId {
            forge: row.get(1)?,
            repository: row.get(2)?,
            number: row.get::<_, i64>(3)?.cast_unsigned(),
        },
        // a name the program does not know can only be damage: it stops as failed, never as something that runs
        state: TaskState::from_name(&state).unwrap_or(TaskState::Failed),
        title: row.get(5)?,
        body: row.get(6)?,
        text_hash: row.get(7)?,
        branch: row.get(8)?,
        pr: row.get::<_, Option<i64>>(9)?.map(i64::cast_unsigned),
        note: row.get(10)?,
        paused_for: row.get(11)?,
        resume_at: row.get(12)?,
        label_shown: row.get(13)?,
        priority: row.get(14)?,
        vacation: row.get(15)?,
        scope: row
            .get::<_, String>(16)?
            .lines()
            .map(str::to_string)
            .collect(),
        created_at: row.get(17)?,
        active_seconds: row.get(18)?,
        seen_at: row.get(19)?,
        checked_at: row.get(20)?,
        fingerprint: row.get(21)?,
        asked: row.get(22)?,
        tell: row
            .get::<_, Option<String>>(23)?
            .zip(row.get::<_, Option<String>>(24)?),
        work_id: row.get(25)?,
        fix_rounds: row.get(26)?,
        released: row.get(27)?,
        base: row.get(28)?,
    })
}

pub(crate) fn text_hash(title: &str, body: &str) -> String {
    let mut hash = Sha256::new();
    hash.update((title.len() as u64).to_le_bytes());
    hash.update(title.as_bytes());
    hash.update(body.as_bytes());
    hash.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

fn branch_of(issue: u64, title: &str) -> String {
    let slug: String = title
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect();
    let words: Vec<&str> = slug.split('-').filter(|w| !w.is_empty()).collect();
    let mut slug = words.join("-");
    slug.truncate(40);
    let slug = slug.trim_end_matches('-');
    if slug.is_empty() {
        format!("agent/{issue}")
    } else {
        format!("agent/{issue}-{slug}")
    }
}

impl Store {
    /// Opens or creates the file, readable by its owner only.
    pub fn open(path: &Path) -> Result<Self, Error> {
        OpenOptions::new()
            .create(true)
            .append(true)
            .mode(0o600)
            .open(path)?;
        let mut db = Connection::open(path)?;
        db.busy_timeout(Duration::from_secs(10))?;
        let _: String = db.query_row("PRAGMA journal_mode = WAL", [], |r| r.get(0))?;
        db.execute_batch("PRAGMA synchronous = FULL; PRAGMA foreign_keys = ON;")?;
        Self::migrate(&mut db)?;
        Ok(Self {
            db,
            path: path.to_path_buf(),
        })
    }

    fn migrate(db: &mut Connection) -> Result<(), Error> {
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let found: i64 = tx.query_row("PRAGMA user_version", [], |r| r.get(0))?;
        if found > SCHEMA {
            return Err(Error::NewerSchema(found));
        }
        if found == 0 {
            tx.execute_batch(TABLES)?;
            // random, not derived from the host or the account (A17)
            tx.execute_batch(
                "INSERT INTO meta VALUES ('node_id', lower(hex(randomblob(16))));
                 INSERT INTO meta VALUES ('orchestrator_id', lower(hex(randomblob(16))));",
            )?;
            tx.pragma_update(None, "user_version", SCHEMA)?;
        }
        tx.commit()?;
        Ok(())
    }

    fn meta(&self, key: &str) -> Result<Option<String>, Error> {
        Ok(self
            .db
            .query_row("SELECT value FROM meta WHERE key = ?1", [key], |r| r.get(0))
            .optional()?)
    }

    pub(crate) fn set_as_of(&self, now: i64) -> Result<(), Error> {
        self.db.execute(
            "INSERT INTO meta VALUES ('as_of', ?1) ON CONFLICT (key) DO UPDATE SET value = ?1",
            [now.to_string()],
        )?;
        Ok(())
    }

    pub fn task(&self, id: i64) -> Result<Task, Error> {
        self.db
            .query_row(
                &format!("SELECT {TASK_COLUMNS} FROM task WHERE id = ?1"),
                [id],
                task_of,
            )
            .optional()?
            .ok_or(Error::NoSuchTask(id))
    }

    /// Every task, oldest first.
    pub fn tasks(&self) -> Result<Vec<Task>, Error> {
        let mut q = self.db.prepare(&format!(
            "SELECT {TASK_COLUMNS} FROM task ORDER BY created_at, id"
        ))?;
        let rows = q.query_map([], task_of)?.collect::<Result<_, _>>()?;
        Ok(rows)
    }

    /// Queues an issue unless it has a task that is not over, or its last one ended after the mark was set.
    pub(crate) fn queue(&mut self, issue: &Issue, now: i64) -> Result<Option<i64>, Error> {
        if issue.body.len() > MAX_BODY || issue.title.len() > MAX_TITLE {
            return Ok(None);
        }
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let id = &issue.id;
        let (live, ended): (i64, Option<i64>) = tx.query_row(
            "SELECT count(*) FILTER (WHERE state NOT IN ('done', 'cancelled')), max(finished_at)
             FROM task WHERE forge = ?1 AND repository = ?2 AND issue = ?3",
            params![id.forge, id.repository, id.number.cast_signed()],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        let dependencies = issue
            .dependencies
            .iter()
            .map(u64::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        let scope = issue
            .scope
            .iter()
            .map(|s| clip(s, 200).replace('\n', " "))
            .collect::<Vec<_>>()
            .join("\n");
        if live > 0 {
            // a mark or a field set while it waits counts
            tx.execute(
                "UPDATE task SET priority = ?4, vacation = ?5, dependencies = ?6, scope = ?7
                 WHERE forge = ?1 AND repository = ?2 AND issue = ?3 AND state = 'queued'",
                params![
                    id.forge,
                    id.repository,
                    id.number.cast_signed(),
                    issue.priority,
                    issue.vacation,
                    dependencies,
                    scope
                ],
            )?;
            tx.commit()?;
            return Ok(None);
        }
        if ended.is_some_and(|end| issue.ready_since <= end) {
            return Ok(None);
        }
        tx.execute(
            "INSERT INTO task (forge, repository, issue, state, state_since, priority, vacation, dependencies, scope,
                               title, body, text_hash, branch, created_at)
             VALUES (?1, ?2, ?3, 'queued', ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?4)",
            params![
                id.forge,
                id.repository,
                id.number.cast_signed(),
                now,
                issue.priority,
                issue.vacation,
                dependencies,
                scope,
                issue.title,
                issue.body,
                text_hash(&issue.title, &issue.body),
                branch_of(id.number, &issue.title),
            ],
        )?;
        let task = tx.last_insert_rowid();
        event(&tx, Some(task), now, "state", "queued")?;
        tx.commit()?;
        Ok(Some(task))
    }

    /// Takes a queued task if a slot is free. One transaction: two callers cannot both get it, or the last slot.
    pub(crate) fn claim(&mut self, task: i64, max_active: u32, now: i64) -> Result<bool, Error> {
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let held: u32 = tx.query_row(
            "SELECT count(*) FROM task WHERE state IN ('claimed', 'preparing', 'running')",
            [],
            |r| r.get(0),
        )?;
        if held >= max_active {
            return Ok(false);
        }
        let changed = tx.execute(
            "UPDATE task SET state = 'claimed', state_since = ?2 WHERE id = ?1 AND state = 'queued'",
            params![task, now],
        )?;
        if changed == 0 {
            return Ok(false);
        }
        event(&tx, Some(task), now, "state", "claimed")?;
        tx.commit()?;
        self.seat(task)?;
        Ok(true)
    }

    /// The one way a state changes: the move is checked, written and recorded as one event (A7).
    pub(crate) fn transition(
        &mut self,
        task: i64,
        to: TaskState,
        now: i64,
        note: &str,
    ) -> Result<(), Error> {
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let name: String = tx
            .query_row("SELECT state FROM task WHERE id = ?1", [task], |r| r.get(0))
            .optional()?
            .ok_or(Error::NoSuchTask(task))?;
        let from = TaskState::from_name(&name).unwrap_or(TaskState::Failed);
        if !from.can_become(to) {
            return Err(Error::NotAllowed { from, to });
        }
        let note = clip(note, 500);
        tx.execute(
            "UPDATE task SET state = ?2, state_since = ?3, note = ?4, paused_for = NULL, resume_at = NULL,
               started_at = CASE WHEN ?2 = 'running' THEN coalesce(started_at, ?3) ELSE started_at END,
               seen_at = CASE WHEN ?2 = 'running' THEN ?3 ELSE NULL END,
               finished_at = CASE WHEN ?2 IN ('done', 'cancelled') THEN ?3 ELSE NULL END
             WHERE id = ?1",
            params![task, to.name(), now, note],
        )?;
        if to != TaskState::Running {
            tx.execute(
                "UPDATE session SET activity = NULL, activity_at = NULL, subagent = NULL WHERE task_id = ?1",
                [task],
            )?;
        }
        let detail = if note.is_empty() {
            to.name().to_string()
        } else {
            format!("{}: {note}", to.name())
        };
        event(&tx, Some(task), now, "state", &detail)?;
        if to == TaskState::Failed {
            notice(&tx, Some(task), now, "task-failed")?;
        }
        tx.commit()?;
        if matches!(
            to,
            TaskState::Claimed | TaskState::Preparing | TaskState::Running
        ) {
            self.seat(task)?;
        }
        Ok(())
    }

    /// Records what a person wants; the next tick acts on it.
    pub fn request(&self, task: i64, wanted: Wanted, now: i64) -> Result<(), Error> {
        let changed = self.db.execute(
            "UPDATE task SET wanted = ?2 WHERE id = ?1",
            params![task, wanted.name()],
        )?;
        if changed == 0 {
            return Err(Error::NoSuchTask(task));
        }
        event(&self.db, Some(task), now, "request", wanted.name())
    }

    pub(crate) fn take_wanted(&self, task: i64) -> Result<Option<Wanted>, Error> {
        let name: Option<String> =
            self.db
                .query_row("SELECT wanted FROM task WHERE id = ?1", [task], |r| {
                    r.get(0)
                })?;
        Ok(name.as_deref().and_then(Wanted::from_name))
    }

    pub(crate) fn clear_wanted(&self, task: i64) -> Result<(), Error> {
        self.db
            .execute("UPDATE task SET wanted = NULL WHERE id = ?1", [task])?;
        Ok(())
    }

    pub(crate) fn set_paused_for(&self, task: i64, why: &str) -> Result<(), Error> {
        self.db.execute(
            "UPDATE task SET paused_for = ?2 WHERE id = ?1",
            params![task, why],
        )?;
        Ok(())
    }

    pub(crate) fn set_resume_at(&self, task: i64, at: i64) -> Result<(), Error> {
        self.db.execute(
            "UPDATE task SET resume_at = ?2 WHERE id = ?1",
            params![task, at],
        )?;
        Ok(())
    }

    pub(crate) fn set_pr(&self, task: i64, pr: u64) -> Result<(), Error> {
        self.db.execute(
            "UPDATE task SET pr = ?2 WHERE id = ?1",
            params![task, pr.cast_signed()],
        )?;
        Ok(())
    }

    pub(crate) fn set_label_shown(&self, task: i64, label: &str) -> Result<(), Error> {
        self.db.execute(
            "UPDATE task SET label_shown = ?2 WHERE id = ?1",
            params![task, label],
        )?;
        Ok(())
    }

    /// Finished tasks whose VM was not removed yet.
    pub(crate) fn to_clean(&self) -> Result<Vec<Task>, Error> {
        let mut q = self.db.prepare(&format!(
            "SELECT {TASK_COLUMNS} FROM task WHERE state IN ('done', 'cancelled') AND cleaned = 0 ORDER BY id"
        ))?;
        let rows = q.query_map([], task_of)?.collect::<Result<_, _>>()?;
        Ok(rows)
    }

    pub(crate) fn set_cleaned(&self, task: i64) -> Result<(), Error> {
        self.db
            .execute("UPDATE task SET cleaned = 1 WHERE id = ?1", [task])?;
        Ok(())
    }

    pub(crate) fn event(
        &self,
        task: Option<i64>,
        now: i64,
        kind: &str,
        detail: &str,
    ) -> Result<(), Error> {
        event(&self.db, task, now, kind, detail)
    }

    /// Writes the event unless one of the last twenty of the task says the same: faults that stay are not a line per tick.
    pub(crate) fn event_once(
        &self,
        task: Option<i64>,
        now: i64,
        kind: &str,
        detail: &str,
    ) -> Result<(), Error> {
        let there: bool = self.db.query_row(
            "SELECT EXISTS (SELECT 1 FROM (SELECT kind, detail FROM event WHERE task_id IS ?1 ORDER BY id DESC LIMIT 20)
                            WHERE kind = ?2 AND detail = ?3)",
            params![task, kind, clip(detail, 500)],
            |r| r.get(0),
        )?;
        if there {
            return Ok(());
        }
        event(&self.db, task, now, kind, detail)
    }

    /// The history of a task, oldest first, as `kind detail`.
    pub fn history(&self, task: i64) -> Result<Vec<(String, String)>, Error> {
        let mut q = self
            .db
            .prepare("SELECT kind, detail FROM event WHERE task_id = ?1 ORDER BY id")?;
        let rows = q
            .query_map([task], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<Result<_, _>>()?;
        Ok(rows)
    }

    /// The session of a task that has not ended.
    pub(crate) fn session(&self, task: i64) -> Result<Option<Session>, Error> {
        Ok(self
            .db
            .query_row(
                "SELECT id, runtime_id, event_offset, handoff, started FROM session WHERE task_id = ?1 AND ended = 0
                 ORDER BY id DESC LIMIT 1",
                [task],
                |r| {
                    Ok(Session {
                        id: r.get(0)?,
                        runtime_id: r.get(1)?,
                        offset: r.get::<_, i64>(2)?.cast_unsigned(),
                        handoff: r.get(3)?,
                        started: r.get(4)?,
                    })
                },
            )
            .optional()?)
    }

    /// Adds the time since the task was last seen running, at most `gap`: a server that was off did no work.
    pub(crate) fn count_active(&self, task: i64, now: i64, gap: i64) -> Result<(), Error> {
        self.db.execute(
            "UPDATE task SET active_seconds = active_seconds + max(0, min(?2 - coalesce(seen_at, ?2), ?3)), seen_at = ?2
             WHERE id = ?1",
            params![task, now, gap],
        )?;
        Ok(())
    }

    pub(crate) fn set_check_in(&self, task: i64, at: i64, fingerprint: &str) -> Result<(), Error> {
        self.db.execute(
            "UPDATE task SET checked_at = ?2, fingerprint = ?3 WHERE id = ?1",
            params![task, at, clip(fingerprint, 200)],
        )?;
        Ok(())
    }

    pub(crate) fn set_asked(&self, task: i64) -> Result<(), Error> {
        self.db
            .execute("UPDATE task SET asked = 1 WHERE id = ?1", [task])?;
        Ok(())
    }

    /// What the next resume delivers. The id makes a delivery that is repeated count once.
    pub(crate) fn set_tell(&self, task: i64, id: &str, text: &str) -> Result<(), Error> {
        self.db.execute(
            "UPDATE task SET tell_id = ?2, tell_text = ?3 WHERE id = ?1",
            params![task, id, clip(text, 8000)],
        )?;
        Ok(())
    }

    pub(crate) fn clear_tell(&self, task: i64) -> Result<(), Error> {
        self.db.execute(
            "UPDATE task SET tell_id = NULL, tell_text = NULL WHERE id = ?1",
            [task],
        )?;
        Ok(())
    }

    /// Counts a fix round for this piece of work.
    pub(crate) fn take_work(&self, task: i64, work: &str) -> Result<(), Error> {
        self.db.execute(
            "UPDATE task SET work_id = ?2, fix_rounds = fix_rounds + 1 WHERE id = ?1",
            params![task, clip(work, 200)],
        )?;
        Ok(())
    }

    /// A retried task has its budgets again.
    pub(crate) fn reset_budgets(&self, task: i64) -> Result<(), Error> {
        self.db.execute(
            "UPDATE task SET attempts = 0, fix_rounds = 0, active_seconds = 0, checked_at = 0, fingerprint = NULL, asked = 0,
               tell_id = NULL, tell_text = NULL, work_id = NULL, released = NULL WHERE id = ?1",
            [task],
        )?;
        Ok(())
    }

    /// Until when the usage limit holds; it is the account's, so it holds for every task.
    pub(crate) fn limit_until(&self) -> Result<Option<i64>, Error> {
        Ok(self.meta("limit_until")?.and_then(|s| s.parse().ok()))
    }

    pub(crate) fn set_limit_until(&self, at: i64) -> Result<(), Error> {
        self.db.execute(
            "INSERT INTO meta VALUES ('limit_until', ?1) ON CONFLICT (key) DO UPDATE SET value = ?1",
            [at.to_string()],
        )?;
        Ok(())
    }

    pub(crate) fn notice(&self, task: Option<i64>, now: i64, kind: &str) -> Result<(), Error> {
        notice(&self.db, task, now, kind)
    }

    /// What was not sent yet, oldest first: the program sends each and says so with `sent`.
    pub fn notices(&self) -> Result<Vec<Notice>, Error> {
        let mut q = self
            .db
            .prepare("SELECT id, task_id, at, kind FROM notice WHERE sent = 0 ORDER BY id")?;
        let rows = q
            .query_map([], |r| {
                Ok(Notice {
                    id: r.get(0)?,
                    task: r.get(1)?,
                    at: r.get(2)?,
                    kind: r.get(3)?,
                })
            })?
            .collect::<Result<_, _>>()?;
        Ok(rows)
    }

    pub fn sent(&self, notice: i64) -> Result<(), Error> {
        self.db
            .execute("UPDATE notice SET sent = 1 WHERE id = ?1", [notice])?;
        Ok(())
    }

    pub(crate) fn set_started(&self, session: i64) -> Result<(), Error> {
        self.db
            .execute("UPDATE session SET started = 1 WHERE id = ?1", [session])?;
        Ok(())
    }

    /// How many sessions of the task were lost since it was queued.
    pub(crate) fn lost_sessions(&self, task: i64) -> Result<u32, Error> {
        Ok(self
            .db
            .query_row("SELECT attempts FROM task WHERE id = ?1", [task], |r| {
                r.get(0)
            })?)
    }

    pub(crate) fn count_lost_session(&self, task: i64) -> Result<(), Error> {
        self.db.execute(
            "UPDATE task SET attempts = attempts + 1 WHERE id = ?1",
            [task],
        )?;
        Ok(())
    }

    /// Records a new session before anything is started (ADR 0053 R11).
    pub(crate) fn new_session(
        &mut self,
        task: &Task,
        runtime: &str,
        now: i64,
    ) -> Result<Session, Error> {
        let hex: String = self
            .db
            .query_row("SELECT lower(hex(randomblob(16)))", [], |r| r.get(0))?;
        // the form of a version 4 UUID, which `claude --session-id` expects
        let runtime_id = format!(
            "{}-{}-4{}-a{}-{}",
            &hex[0..8],
            &hex[8..12],
            &hex[13..16],
            &hex[17..20],
            &hex[20..32]
        );
        self.db.execute(
            "INSERT INTO session (task_id, runtime, runtime_id, vm, started_at) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![task.id, runtime, runtime_id, task.vm(), now],
        )?;
        Ok(Session {
            id: self.db.last_insert_rowid(),
            runtime_id,
            started: false,
            offset: 0,
            handoff: String::new(),
        })
    }

    pub(crate) fn end_session(&self, session: i64) -> Result<(), Error> {
        self.db.execute(
            "UPDATE session SET ended = 1, activity = NULL, activity_at = NULL, subagent = NULL WHERE id = ?1",
            [session],
        )?;
        Ok(())
    }

    pub(crate) fn set_activity(
        &self,
        session: i64,
        offset: u64,
        latest: Option<(&str, Option<&str>)>,
        now: i64,
    ) -> Result<(), Error> {
        self.db.execute(
            "UPDATE session SET event_offset = ?2 WHERE id = ?1",
            params![session, offset.cast_signed()],
        )?;
        if let Some((activity, subagent)) = latest {
            self.db.execute(
                "UPDATE session SET activity = ?2, subagent = ?3, activity_at = ?4, last_event_at = ?4 WHERE id = ?1",
                params![session, activity, subagent, now],
            )?;
        }
        Ok(())
    }

    /// The last question of a task that is not delivered to its session.
    pub(crate) fn open_question(&self, task: i64) -> Result<Option<OpenQuestion>, Error> {
        Ok(self
            .db
            .query_row(
                "SELECT n, id, text, options, comment_id, answer, releases FROM question
                 WHERE task_id = ?1 AND delivered_at IS NULL ORDER BY n DESC LIMIT 1",
                [task],
                |r| {
                    let options: String = r.get(3)?;
                    Ok(OpenQuestion {
                        n: r.get(0)?,
                        id: r.get(1)?,
                        text: r.get(2)?,
                        options: options.lines().map(str::to_string).collect(),
                        comment: r.get::<_, Option<i64>>(4)?.map(i64::cast_unsigned),
                        answer: r.get(5)?,
                        releases: r.get(6)?,
                    })
                },
            )
            .optional()?)
    }

    /// Records a question once: while one is not delivered, the same session adds no other.
    pub(crate) fn add_question(
        &self,
        task: &Task,
        session: i64,
        text: &str,
        options: &[String],
        now: i64,
    ) -> Result<(), Error> {
        if self.open_question(task.id)?.is_some() {
            return Ok(());
        }
        let n: i64 = self.db.query_row(
            "SELECT coalesce(max(n), 0) + 1 FROM question WHERE task_id = ?1",
            [task.id],
            |r| r.get(0),
        )?;
        let options: Vec<String> = options
            .iter()
            .take(10)
            .map(|o| clip(o, 200).replace('\n', " "))
            .collect();
        self.db.execute(
            "INSERT INTO question (task_id, n, id, session_id, text, options, asked_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                task.id,
                n,
                format!("q-{}-{n}", task.issue.number),
                session,
                clip(text, 4000),
                options.join("\n"),
                now
            ],
        )?;
        Ok(())
    }

    /// Marks the open question of a task as the one that releases held paths.
    pub(crate) fn set_releases(&self, task: i64, head: &str) -> Result<(), Error> {
        self.db.execute(
            "UPDATE question SET releases = ?2 WHERE task_id = ?1 AND delivered_at IS NULL",
            params![task, clip(head, 100)],
        )?;
        Ok(())
    }

    pub(crate) fn set_base(&self, task: i64, base: &str) -> Result<(), Error> {
        self.db.execute(
            "UPDATE task SET base_commit = ?2 WHERE id = ?1",
            params![task, clip(base, 100)],
        )?;
        Ok(())
    }

    pub(crate) fn set_released(&self, task: i64, head: &str) -> Result<(), Error> {
        self.db.execute(
            "UPDATE task SET released = ?2 WHERE id = ?1",
            params![task, head],
        )?;
        Ok(())
    }

    pub(crate) fn set_comment(&self, task: i64, n: i64, comment: u64) -> Result<(), Error> {
        self.db.execute(
            "UPDATE question SET comment_id = ?3 WHERE task_id = ?1 AND n = ?2",
            params![task, n, comment.cast_signed()],
        )?;
        Ok(())
    }

    pub(crate) fn set_answer(&self, task: i64, n: i64, answer: &str, by: u64) -> Result<(), Error> {
        self.db.execute(
            "UPDATE question SET answer = ?3, answered_by = ?4 WHERE task_id = ?1 AND n = ?2",
            params![task, n, clip(answer, 4000), by.cast_signed()],
        )?;
        Ok(())
    }

    pub(crate) fn set_delivered(&self, task: i64, n: i64, now: i64) -> Result<(), Error> {
        self.db.execute(
            "UPDATE question SET delivered_at = ?3 WHERE task_id = ?1 AND n = ?2",
            params![task, n, now],
        )?;
        Ok(())
    }

    /// What one look shows (A17 to A22). Tasks that are over are left out.
    pub fn overview(&self) -> Result<Overview, Error> {
        let mut q = self.db.prepare(
            "SELECT t.id, t.forge, t.repository, t.issue, t.state, t.state_since, s.activity, s.activity_at, s.subagent,
                    t.paused_for
             FROM task t LEFT JOIN session s ON s.task_id = t.id AND s.ended = 0
             WHERE t.state NOT IN ('done', 'cancelled') ORDER BY t.created_at, t.id",
        )?;
        let rows: Vec<(TaskView, Option<String>)> = q
            .query_map([], |r| {
                let state: String = r.get(4)?;
                Ok((
                    TaskView {
                        task: r.get(0)?,
                        issue: IssueId {
                            forge: r.get(1)?,
                            repository: r.get(2)?,
                            number: r.get::<_, i64>(3)?.cast_unsigned(),
                        },
                        state: TaskState::from_name(&state).unwrap_or(TaskState::Failed),
                        state_since: r.get(5)?,
                        activity: r.get::<_, Option<String>>(6)?.unwrap_or_else(|| "-".into()),
                        activity_at: r.get(7)?,
                        subagent: r.get::<_, Option<String>>(8)?.unwrap_or_else(|| "-".into()),
                    },
                    r.get(9)?,
                ))
            })?
            .collect::<Result<_, _>>()?;
        let mut needs_person: Vec<NeedsPerson> = rows
            .iter()
            .filter_map(|(t, _)| match t.state {
                TaskState::WaitingInput => Some(NeedsPerson::Answer(t.task)),
                TaskState::PrOpen => Some(NeedsPerson::Review(t.task)),
                TaskState::Failed => Some(NeedsPerson::Failed(t.task)),
                _ => None,
            })
            .collect();
        if rows
            .iter()
            .any(|(_, why)| why.as_deref() == Some("sign-in"))
            || self.meta("sign_in")?.is_some()
        {
            needs_person.push(NeedsPerson::SignIn);
        }
        Ok(Overview {
            node_id: self.meta("node_id")?.unwrap_or_default(),
            orchestrator_id: self.meta("orchestrator_id")?.unwrap_or_default(),
            kind: "managed",
            as_of: self.meta("as_of")?.and_then(|s| s.parse().ok()),
            tasks: rows.into_iter().map(|(t, _)| t).collect(),
            needs_person,
        })
    }

    fn set_meta(&self, key: &str, value: Option<&str>) -> Result<(), Error> {
        match value {
            Some(value) => self.db.execute(
                "INSERT INTO meta VALUES (?1, ?2) ON CONFLICT (key) DO UPDATE SET value = ?2",
                [key, value],
            )?,
            None => self.db.execute("DELETE FROM meta WHERE key = ?1", [key])?,
        };
        Ok(())
    }

    pub(crate) fn sign_in_needed(&self) -> Result<bool, Error> {
        Ok(self.meta("sign_in")?.is_some())
    }

    /// When the sign-in was last checked, and since when that check fails.
    pub(crate) fn set_checked(&self, now: i64, ok: bool) -> Result<(), Error> {
        let now = now.to_string();
        self.set_meta("checked_at", Some(&now))?;
        self.set_meta("check_failed_at", (!ok).then_some(now.as_str()))
    }

    pub(crate) fn checked_at(&self) -> Result<Option<i64>, Error> {
        Ok(self.meta("checked_at")?.and_then(|v| v.parse().ok()))
    }

    pub(crate) fn check_failed_at(&self) -> Result<Option<i64>, Error> {
        Ok(self.meta("check_failed_at")?.and_then(|v| v.parse().ok()))
    }

    /// The issues with the mark that the last look did not take, and why.
    pub fn set_skipped(&self, lines: &[String]) -> Result<(), Error> {
        let text = lines.join("; ");
        self.set_meta("skipped", (!text.is_empty()).then_some(text.as_str()))
    }

    pub fn skipped(&self) -> Result<Option<String>, Error> {
        self.meta("skipped")
    }

    /// What failed at the last run and is tried again.
    pub fn set_problems(&self, lines: &[String]) -> Result<(), Error> {
        let text = lines.join("; ");
        self.set_meta("problems", (!text.is_empty()).then_some(text.as_str()))
    }

    pub fn problems(&self) -> Result<Option<String>, Error> {
        self.meta("problems")
    }

    pub fn last_run(&self) -> Result<Option<i64>, Error> {
        Ok(self.meta("as_of")?.and_then(|v| v.parse().ok()))
    }

    pub(crate) fn set_sign_in_needed(&self, needed: bool) -> Result<(), Error> {
        if needed {
            self.db
                .execute("INSERT OR IGNORE INTO meta VALUES ('sign_in', '1')", [])?;
        } else {
            self.db
                .execute("DELETE FROM meta WHERE key = 'sign_in'", [])?;
        }
        Ok(())
    }
}

fn notice(db: &Connection, task: Option<i64>, now: i64, kind: &str) -> Result<(), Error> {
    db.execute(
        "INSERT INTO notice (task_id, at, kind) VALUES (?1, ?2, ?3)",
        params![task, now, kind],
    )?;
    Ok(())
}

fn event(
    db: &Connection,
    task: Option<i64>,
    now: i64,
    kind: &str,
    detail: &str,
) -> Result<(), Error> {
    db.execute(
        "INSERT INTO event (task_id, at, kind, detail) VALUES (?1, ?2, ?3, ?4)",
        params![task, now, kind, clip(detail, 500)],
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use agents_forge::fake::FakeForge;

    use super::*;
    use crate::tick::tests::Dir;

    fn issue(number: u64) -> Issue {
        let mut forge = FakeForge::default();
        let id = forge.add(number, "Add a thing: the Second!", "text");
        forge.issues.remove(&id).expect("added")
    }

    #[test]
    fn the_file_is_private_and_keeps_its_ids() {
        let dir = Dir::new();
        let path = dir.0.join("state.db");
        let first = Store::open(&path).expect("open").overview().expect("read");
        assert_eq!(
            std::fs::metadata(&path)
                .expect("there")
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
        let second = Store::open(&path).expect("open").overview().expect("read");
        assert_eq!(first.node_id, second.node_id);
        assert_eq!(first.node_id.len(), 32);
        assert_ne!(first.node_id, first.orchestrator_id);
    }

    #[test]
    fn a_newer_file_is_refused() {
        let dir = Dir::new();
        let path = dir.0.join("state.db");
        let store = Store::open(&path).expect("open");
        store
            .db
            .pragma_update(None, "user_version", SCHEMA + 1)
            .expect("set");
        drop(store);
        assert!(matches!(Store::open(&path), Err(Error::NewerSchema(_))));
    }

    #[test]
    fn an_issue_has_one_live_task() {
        let dir = Dir::new();
        let mut store = Store::open(&dir.0.join("state.db")).expect("open");
        let task = store.queue(&issue(7), 1).expect("queue").expect("new");
        assert_eq!(store.queue(&issue(7), 2).expect("queue"), None);
        assert_eq!(
            store.task(task).expect("there").branch,
            "agent/7-add-a-thing-the-second"
        );
    }

    #[test]
    fn a_finished_task_is_taken_again_only_for_a_newer_mark() {
        let dir = Dir::new();
        let mut store = Store::open(&dir.0.join("state.db")).expect("open");
        let task = store.queue(&issue(7), 1).expect("queue").expect("new");
        store
            .transition(task, TaskState::Cancelled, 10, "")
            .expect("cancel");
        assert_eq!(store.queue(&issue(7), 11).expect("queue"), None);
        let mut again = issue(7);
        again.ready_since = 20;
        assert!(store.queue(&again, 21).expect("queue").is_some());
    }

    #[test]
    fn a_move_that_is_not_in_the_table_writes_nothing() {
        let dir = Dir::new();
        let mut store = Store::open(&dir.0.join("state.db")).expect("open");
        let task = store.queue(&issue(7), 1).expect("queue").expect("new");
        let refused = store.transition(task, TaskState::Done, 2, "");
        assert!(matches!(refused, Err(Error::NotAllowed { .. })));
        assert_eq!(store.task(task).expect("there").state, TaskState::Queued);
        assert_eq!(store.history(task).expect("read").len(), 1);
    }

    #[test]
    fn callers_that_race_get_one_claim_per_slot() {
        let dir = Dir::new();
        let path = dir.0.join("state.db");
        let mut store = Store::open(&path).expect("open");
        let tasks: Vec<i64> = (1..=8)
            .map(|n| store.queue(&issue(n), 1).expect("queue").expect("new"))
            .collect();
        let won: usize = std::thread::scope(|scope| {
            let callers: Vec<_> = (0..4)
                .map(|_| {
                    scope.spawn(|| {
                        let mut own = Store::open(&path).expect("open");
                        tasks
                            .iter()
                            .filter(|t| own.claim(**t, 2, 2).expect("claim"))
                            .count()
                    })
                })
                .collect();
            callers.into_iter().map(|c| c.join().expect("thread")).sum()
        });
        assert_eq!(won, 2);
    }
}
