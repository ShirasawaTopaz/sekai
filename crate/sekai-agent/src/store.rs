use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};

use cordis::BoxError;
use rusqlite::{Connection, OptionalExtension, params};
use sekai_router::agent::ConversationTurn;
use serde::Serialize;

type Result<T> = rusqlite::Result<T>;

pub(crate) struct Store {
    db: Mutex<Connection>,
    _lock: File,
}

#[derive(Serialize)]
pub(crate) struct Workspace {
    pub id: i64,
    pub path: String,
}

#[derive(Serialize)]
pub(crate) struct Session {
    pub id: i64,
    pub workspace_id: i64,
    pub title: String,
}

#[derive(Serialize)]
pub(crate) struct Run {
    pub id: i64,
    pub status: String,
    pub error: Option<String>,
}

#[derive(Serialize)]
pub(crate) struct Message {
    pub run_id: i64,
    pub role: String,
    pub text: String,
}

#[derive(Serialize)]
pub(crate) struct Snapshot {
    pub session: Session,
    pub messages: Vec<Message>,
    pub runs: Vec<Run>,
    pub cursor: i64,
}

#[derive(Serialize)]
pub(crate) struct RunRecord {
    pub id: i64,
    pub session_id: i64,
    pub workspace_id: i64,
    pub title: String,
    pub status: String,
}

#[derive(Serialize)]
pub(crate) struct Evidence {
    pub kind: String,
    pub label: String,
    pub detail: serde_json::Value,
    pub time: i64,
}

#[derive(Serialize)]
pub(crate) struct Event {
    seq: i64,
    run_id: i64,
    status: String,
}

#[derive(Serialize)]
pub(crate) struct Events {
    reset: bool,
    events: Vec<Event>,
}

#[derive(Serialize)]
pub(crate) struct DeviceTask {
    pub cmd_id: String,
    pub worker_id: String,
    #[serde(skip)]
    pub boot: String,
    pub status: String,
    pub cancel_requested: bool,
    pub result: Option<serde_json::Value>,
    pub name: Option<String>,
    pub updated_at: Option<i64>,
}

pub(crate) enum Start {
    Existing(Run),
    Running,
    Created {
        run: Run,
        path: PathBuf,
        workspace_id: i64,
        history: Vec<ConversationTurn>,
    },
}

impl Store {
    pub fn open(path: &Path) -> std::result::Result<Self, BoxError> {
        // A second process would otherwise mark the first one's live runs interrupted.
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path.with_extension("lock"))?;
        lock.try_lock()?;
        let mut db = Connection::open(path)?;
        db.execute_batch(
            "PRAGMA foreign_keys = ON; PRAGMA journal_mode = WAL; PRAGMA synchronous = FULL;",
        )?;
        let tx = db.transaction()?;
        tx.execute_batch(
            "
            CREATE TABLE IF NOT EXISTS workspaces (
                id INTEGER PRIMARY KEY, path TEXT NOT NULL UNIQUE
            );
            CREATE TABLE IF NOT EXISTS imported_worker (
                id INTEGER PRIMARY KEY CHECK(id = 1), config TEXT NOT NULL
            );
            CREATE TABLE IF NOT EXISTS device_tasks (
                request_id TEXT PRIMARY KEY,
                worker_id TEXT NOT NULL,
                boot TEXT NOT NULL,
                cmd_id TEXT NOT NULL DEFAULT '0',
                status TEXT NOT NULL DEFAULT 'running',
                cancel_requested INTEGER NOT NULL DEFAULT 0,
                result TEXT
            );
            CREATE INDEX IF NOT EXISTS device_tasks_running ON device_tasks(status)
                WHERE status = 'running';
            CREATE TABLE IF NOT EXISTS device_task_details (
                request_id TEXT PRIMARY KEY REFERENCES device_tasks(request_id),
                name TEXT NOT NULL, updated_at INTEGER NOT NULL DEFAULT (unixepoch())
            );
            UPDATE device_tasks SET status = 'unknown' WHERE status = 'running';
            CREATE TABLE IF NOT EXISTS sessions (
                id INTEGER PRIMARY KEY,
                workspace_id INTEGER NOT NULL REFERENCES workspaces(id),
                title TEXT NOT NULL
            );
            CREATE TABLE IF NOT EXISTS runs (
                id INTEGER PRIMARY KEY,
                session_id INTEGER NOT NULL REFERENCES sessions(id),
                request_id TEXT NOT NULL,
                status TEXT NOT NULL,
                error TEXT,
                UNIQUE(session_id, request_id)
            );
            CREATE UNIQUE INDEX IF NOT EXISTS one_active_run ON runs(session_id)
                WHERE status IN ('running', 'cancel_requested');
            CREATE TABLE IF NOT EXISTS messages (
                id INTEGER PRIMARY KEY,
                run_id INTEGER NOT NULL REFERENCES runs(id),
                role TEXT NOT NULL,
                text TEXT NOT NULL,
                UNIQUE(run_id, role)
            );
            CREATE TABLE IF NOT EXISTS events (
                seq INTEGER PRIMARY KEY AUTOINCREMENT,
                session_id INTEGER NOT NULL REFERENCES sessions(id),
                run_id INTEGER NOT NULL REFERENCES runs(id),
                status TEXT NOT NULL
            );
            CREATE INDEX IF NOT EXISTS events_session_seq ON events(session_id, seq);
            CREATE TABLE IF NOT EXISTS run_evidence (
                id INTEGER PRIMARY KEY, run_id INTEGER NOT NULL REFERENCES runs(id),
                kind TEXT NOT NULL, label TEXT NOT NULL, detail TEXT NOT NULL,
                time INTEGER NOT NULL DEFAULT (unixepoch())
            );
            CREATE INDEX IF NOT EXISTS evidence_run ON run_evidence(run_id, id);
            CREATE TABLE IF NOT EXISTS plugin_changes (
                id INTEGER PRIMARY KEY, action TEXT NOT NULL, target TEXT NOT NULL,
                grants TEXT NOT NULL, time INTEGER NOT NULL DEFAULT (unixepoch())
            );
            INSERT INTO events(session_id, run_id, status)
                SELECT session_id, id, 'interrupted' FROM runs
                WHERE status IN ('running', 'cancel_requested');
            UPDATE runs SET status = 'interrupted' WHERE status IN ('running', 'cancel_requested');
        ",
        )?;
        tx.commit()?;
        Ok(Self {
            db: Mutex::new(db),
            _lock: lock,
        })
    }

    fn db(&self) -> MutexGuard<'_, Connection> {
        self.db.lock().expect("session store mutex poisoned")
    }

    pub(crate) fn device_task(&self, id: &str) -> Result<Option<DeviceTask>> {
        self.db()
            .query_row(
                "SELECT t.cmd_id, t.worker_id, t.boot, t.status, t.cancel_requested, t.result, d.name, d.updated_at
                 FROM device_tasks t LEFT JOIN device_task_details d USING(request_id) WHERE t.request_id = ?",
                [id],
                |row| {
                    let result: Option<String> = row.get(5)?;
                    let result = result
                        .map(|text| serde_json::from_str(&text))
                        .transpose()
                        .map_err(|error| {
                            rusqlite::Error::FromSqlConversionFailure(
                                5,
                                rusqlite::types::Type::Text,
                                Box::new(error),
                            )
                        })?;
                    Ok(DeviceTask {
                        cmd_id: row.get(0)?,
                        worker_id: row.get(1)?,
                        boot: row.get(2)?,
                        status: row.get(3)?,
                        cancel_requested: row.get(4)?,
                        result,
                        name: row.get(6)?,
                        updated_at: row.get(7)?,
                    })
                },
            )
            .optional()
    }

    pub(crate) fn reserve_device_task(
        &self,
        id: &str,
        worker: &str,
        boot: &str,
        name: &str,
    ) -> Result<bool> {
        let mut db = self.db();
        let tx = db.transaction()?;
        let inserted = tx.execute(
            "INSERT INTO device_tasks (request_id, worker_id, boot)
             SELECT ?, ?, ? WHERE (SELECT COUNT(*) FROM device_tasks WHERE status = 'running') < 4096",
            params![id, worker, boot],
        )? == 1;
        if inserted {
            tx.execute(
                "INSERT INTO device_task_details(request_id, name) VALUES (?, ?)",
                params![id, name],
            )?;
        }
        tx.commit()?;
        Ok(inserted)
    }

    pub(crate) fn accept_device_task(&self, id: &str, cmd_id: u64) -> Result<()> {
        let mut db = self.db();
        let tx = db.transaction()?;
        tx.execute(
            "UPDATE device_tasks SET cmd_id = ? WHERE request_id = ?",
            params![cmd_id.to_string(), id],
        )?;
        touch_device(&tx, id)?;
        tx.commit()
    }

    pub(crate) fn cancel_device_task(&self, id: &str) -> Result<()> {
        let mut db = self.db();
        let tx = db.transaction()?;
        tx.execute(
            "UPDATE device_tasks SET cancel_requested = 1 WHERE request_id = ?",
            [id],
        )?;
        touch_device(&tx, id)?;
        tx.commit()
    }

    pub(crate) fn finish_device_task(
        &self,
        id: &str,
        status: &str,
        result: Option<serde_json::Value>,
    ) -> Result<()> {
        let mut db = self.db();
        let tx = db.transaction()?;
        tx.execute(
            "UPDATE device_tasks SET status = ?, result = ? WHERE request_id = ?",
            params![status, result.map(|value| value.to_string()), id],
        )?;
        touch_device(&tx, id)?;
        tx.commit()
    }

    pub(crate) fn import_worker(&self, config: &str) -> Result<bool> {
        Ok(self.db().execute(
            "INSERT OR IGNORE INTO imported_worker(id, config) VALUES (1, ?)",
            [config],
        )? == 1)
    }

    pub(crate) fn imported_worker(
        &self,
    ) -> std::result::Result<Option<crate::migration::ImportedWorker>, BoxError> {
        let config: Option<String> = self
            .db()
            .query_row(
                "SELECT config FROM imported_worker WHERE id = 1",
                [],
                |row| row.get(0),
            )
            .optional()?;
        Ok(config.map(|json| serde_json::from_str(&json)).transpose()?)
    }

    pub fn workspaces(&self) -> Result<Vec<Workspace>> {
        self.db()
            .prepare("SELECT id, path FROM workspaces ORDER BY id")?
            .query_map([], workspace_row)?
            .collect()
    }

    pub fn add_workspace(&self, path: &str) -> Result<Workspace> {
        let db = self.db();
        db.execute("INSERT OR IGNORE INTO workspaces(path) VALUES (?)", [path])?;
        db.query_row(
            "SELECT id, path FROM workspaces WHERE path = ?",
            [path],
            workspace_row,
        )
    }

    pub fn sessions(&self, workspace: i64) -> Result<Vec<Session>> {
        self.db().prepare("SELECT id, workspace_id, title FROM sessions WHERE workspace_id = ? ORDER BY id DESC")?
            .query_map([workspace], session_row)?.collect()
    }

    pub(crate) fn registered_run(&self, session: i64, request: &str) -> Result<Option<Run>> {
        self.db()
            .query_row(
                "SELECT id, status, error FROM runs WHERE session_id = ? AND request_id = ?",
                params![session, request],
                run_row,
            )
            .optional()
    }

    pub(crate) fn recent_runs(&self, limit: u32) -> Result<Vec<RunRecord>> {
        self.db()
            .prepare(
                "SELECT r.id, s.id, s.workspace_id, s.title, r.status
             FROM runs r JOIN sessions s ON s.id = r.session_id
             ORDER BY (r.status IN ('running', 'cancel_requested')) DESC, r.id DESC LIMIT ?",
            )?
            .query_map([limit], |row| {
                Ok(RunRecord {
                    id: row.get(0)?,
                    session_id: row.get(1)?,
                    workspace_id: row.get(2)?,
                    title: row.get(3)?,
                    status: row.get(4)?,
                })
            })?
            .collect()
    }

    pub(crate) fn rename_session(&self, id: i64, title: &str) -> Result<bool> {
        Ok(self.db().execute(
            "UPDATE sessions SET title = ? WHERE id = ?",
            params![title, id],
        )? > 0)
    }

    pub(crate) fn relocate_workspace(&self, id: i64, path: &str) -> Result<bool> {
        Ok(self.db().execute(
            "UPDATE workspaces SET path = ? WHERE id = ?",
            params![path, id],
        )? > 0)
    }

    pub(crate) fn record(
        &self,
        run: i64,
        kind: &str,
        label: &str,
        detail: serde_json::Value,
    ) -> Result<()> {
        self.db().execute(
            "INSERT INTO run_evidence(run_id, kind, label, detail) VALUES (?, ?, ?, ?)",
            params![run, kind, label, detail.to_string()],
        )?;
        Ok(())
    }

    pub(crate) fn evidence(&self, run: i64) -> Result<Vec<Evidence>> {
        let db = self.db();
        db.prepare(
            "SELECT kind, label, detail, time FROM run_evidence WHERE run_id = ? ORDER BY id",
        )?
        .query_map([run], |row| {
            let detail: String = row.get(2)?;
            Ok(Evidence {
                kind: row.get(0)?,
                label: row.get(1)?,
                detail: serde_json::from_str(&detail).unwrap_or(serde_json::Value::Null),
                time: row.get(3)?,
            })
        })?
        .collect()
    }

    pub(crate) fn record_plugin_change(
        &self,
        action: &str,
        target: &str,
        grants: &str,
    ) -> Result<()> {
        self.db().execute(
            "INSERT INTO plugin_changes(action, target, grants) VALUES (?, ?, ?)",
            params![action, target, grants],
        )?;
        Ok(())
    }

    pub(crate) fn plugin_changes(&self) -> Result<Vec<Evidence>> {
        self.db()
            .prepare(
                "SELECT action, target, grants, time FROM plugin_changes ORDER BY id DESC LIMIT 50",
            )?
            .query_map([], |row| {
                let grants: String = row.get(2)?;
                Ok(Evidence {
                    kind: row.get(0)?,
                    label: row.get(1)?,
                    detail: serde_json::from_str(&grants).unwrap_or(serde_json::Value::Null),
                    time: row.get(3)?,
                })
            })?
            .collect()
    }

    pub(crate) fn recent_device_tasks(&self, limit: u32) -> Result<Vec<(String, DeviceTask)>> {
        let db = self.db();
        db.prepare(
            "SELECT t.request_id, t.cmd_id, t.worker_id, t.boot, t.status, t.cancel_requested,
                           t.result, d.name, d.updated_at
                    FROM device_tasks t LEFT JOIN device_task_details d USING(request_id)
                    ORDER BY (t.status = 'running') DESC, t.rowid DESC LIMIT ?",
        )?
        .query_map([limit], |row| {
            let detail: Option<String> = row.get(6)?;
            Ok((
                row.get(0)?,
                DeviceTask {
                    cmd_id: row.get(1)?,
                    worker_id: row.get(2)?,
                    boot: row.get(3)?,
                    status: row.get(4)?,
                    cancel_requested: row.get(5)?,
                    result: detail.and_then(|value| serde_json::from_str(&value).ok()),
                    name: row.get(7)?,
                    updated_at: row.get(8)?,
                },
            ))
        })?
        .collect()
    }

    pub fn session(&self, id: i64) -> Result<Option<Session>> {
        self.db()
            .query_row(
                "SELECT id, workspace_id, title FROM sessions WHERE id = ?",
                [id],
                session_row,
            )
            .optional()
    }

    pub fn add_session(&self, workspace: i64, title: String) -> Result<Option<Session>> {
        let db = self.db();
        let added = db.execute(
            "INSERT INTO sessions(workspace_id, title) SELECT id, ? FROM workspaces WHERE id = ?",
            params![title, workspace],
        )?;
        Ok((added > 0).then(|| Session {
            id: db.last_insert_rowid(),
            workspace_id: workspace,
            title,
        }))
    }

    pub fn snapshot(&self, id: i64) -> Result<Option<Snapshot>> {
        let db = self.db();
        let session = db
            .query_row(
                "SELECT id, workspace_id, title FROM sessions WHERE id = ?",
                [id],
                session_row,
            )
            .optional()?;
        let Some(session) = session else {
            return Ok(None);
        };
        let runs = db
            .prepare("SELECT id, status, error FROM runs WHERE session_id = ? ORDER BY id")?
            .query_map([id], run_row)?
            .collect::<Result<Vec<_>>>()?;
        let messages = db
            .prepare(
                "
            SELECT m.run_id, m.role, m.text FROM messages m JOIN runs r ON r.id = m.run_id
            WHERE r.session_id = ? ORDER BY m.id
        ",
            )?
            .query_map([id], |row| {
                Ok(Message {
                    run_id: row.get(0)?,
                    role: row.get(1)?,
                    text: row.get(2)?,
                })
            })?
            .collect::<Result<Vec<_>>>()?;
        let cursor = db.query_row(
            "SELECT COALESCE(MAX(seq), 0) FROM events WHERE session_id = ?",
            [id],
            |row| row.get(0),
        )?;
        Ok(Some(Snapshot {
            session,
            messages,
            runs,
            cursor,
        }))
    }

    pub fn events(&self, id: i64, after: i64) -> Result<Events> {
        let db = self.db();
        let latest: i64 = db.query_row(
            "SELECT COALESCE(MAX(seq), 0) FROM events WHERE session_id = ?",
            [id],
            |row| row.get(0),
        )?;
        let known = after == 0
            || db.query_row(
                "SELECT EXISTS(SELECT 1 FROM events WHERE session_id = ? AND seq = ?)",
                params![id, after],
                |row| row.get(0),
            )?;
        if !known || after > latest {
            return Ok(Events {
                reset: true,
                events: Vec::new(),
            });
        }
        let events = db.prepare(
            "SELECT seq, run_id, status FROM events WHERE session_id = ? AND seq > ? ORDER BY seq LIMIT 100",
        )?.query_map(params![id, after], |row| Ok(Event { seq: row.get(0)?, run_id: row.get(1)?, status: row.get(2)? }))?
            .collect::<Result<Vec<_>>>()?;
        Ok(Events {
            reset: false,
            events,
        })
    }

    pub fn start(&self, session: i64, request_id: &str, prompt: &str) -> Result<Option<Start>> {
        let mut db = self.db();
        let tx = db.transaction()?;
        let workspace: Option<(String, i64)> = tx
            .query_row(
                "
            SELECT w.path, w.id FROM sessions s JOIN workspaces w ON s.workspace_id = w.id WHERE s.id = ?
        ",
                [session],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        let Some((path, workspace_id)) = workspace else {
            return Ok(None);
        };
        if let Some(run) = tx
            .query_row(
                "SELECT id, status, error FROM runs WHERE session_id = ? AND request_id = ?",
                params![session, request_id],
                run_row,
            )
            .optional()?
        {
            return Ok(Some(Start::Existing(run)));
        }
        let running: bool = tx.query_row("
            SELECT EXISTS (SELECT 1 FROM runs WHERE session_id = ? AND status IN ('running', 'cancel_requested'))
        ", [session], |row| row.get(0))?;
        if running {
            return Ok(Some(Start::Running));
        }
        let mut history = tx
            .prepare(
                "
            SELECT u.text, a.text FROM runs r
            JOIN messages u ON u.run_id = r.id AND u.role = 'user'
            JOIN messages a ON a.run_id = r.id AND a.role = 'assistant'
            WHERE r.session_id = ? AND r.status = 'completed' ORDER BY r.id DESC LIMIT 8
        ",
            )?
            .query_map([session], |row| {
                Ok(ConversationTurn {
                    user: row.get(0)?,
                    assistant: row.get(1)?,
                })
            })?
            .collect::<Result<Vec<_>>>()?;
        history.reverse();
        tx.execute(
            "INSERT INTO runs(session_id, request_id, status) VALUES (?, ?, 'running')",
            params![session, request_id],
        )?;
        let id = tx.last_insert_rowid();
        tx.execute(
            "INSERT INTO messages(run_id, role, text) VALUES (?, 'user', ?)",
            params![id, prompt],
        )?;
        append_event(&tx, session, id, "running")?;
        tx.commit()?;
        Ok(Some(Start::Created {
            run: Run {
                id,
                status: "running".into(),
                error: None,
            },
            path: path.into(),
            workspace_id,
            history,
        }))
    }

    pub fn request_cancel(&self, id: i64) -> Result<()> {
        let mut db = self.db();
        let tx = db.transaction()?;
        if tx.execute(
            "UPDATE runs SET status = 'cancel_requested' WHERE id = ? AND status = 'running'",
            [id],
        )? > 0
        {
            let session =
                tx.query_row("SELECT session_id FROM runs WHERE id = ?", [id], |row| {
                    row.get(0)
                })?;
            append_event(&tx, session, id, "cancel_requested")?;
        }
        tx.commit()
    }

    pub fn finish(
        &self,
        session: i64,
        id: i64,
        cancelled: bool,
        result: std::result::Result<String, String>,
    ) -> Result<()> {
        let mut db = self.db();
        let tx = db.transaction()?;
        let (status, error, answer) = match (cancelled, result) {
            (true, _) => ("cancelled", None, None),
            (false, Ok(answer)) => ("completed", None, Some(answer)),
            (false, Err(error)) => ("failed", Some(error), None),
        };
        if tx.execute(
            "UPDATE runs SET status = ?, error = ? WHERE id = ? AND session_id = ? AND status IN ('running', 'cancel_requested')",
            params![status, error, id, session],
        )? > 0 {
            if let Some(answer) = answer {
                tx.execute("INSERT INTO messages(run_id, role, text) VALUES (?, 'assistant', ?)", params![id, answer])?;
            }
            append_event(&tx, session, id, status)?;
        }
        tx.commit()
    }
}

fn append_event(db: &Connection, session: i64, run: i64, status: &str) -> Result<()> {
    db.execute(
        "INSERT INTO events(session_id, run_id, status) VALUES (?, ?, ?)",
        params![session, run, status],
    )?;
    Ok(())
}

fn touch_device(db: &Connection, id: &str) -> Result<()> {
    db.execute(
        "UPDATE device_task_details SET updated_at = unixepoch() WHERE request_id = ?",
        [id],
    )?;
    Ok(())
}

fn workspace_row(row: &rusqlite::Row<'_>) -> Result<Workspace> {
    Ok(Workspace {
        id: row.get(0)?,
        path: row.get(1)?,
    })
}

fn session_row(row: &rusqlite::Row<'_>) -> Result<Session> {
    Ok(Session {
        id: row.get(0)?,
        workspace_id: row.get(1)?,
        title: row.get(2)?,
    })
}

fn run_row(row: &rusqlite::Row<'_>) -> Result<Run> {
    Ok(Run {
        id: row.get(0)?,
        status: row.get(1)?,
        error: row.get(2)?,
    })
}
