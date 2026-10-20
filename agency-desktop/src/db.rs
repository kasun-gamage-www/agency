//! SQLite storage for per-project agile boards: columns, tickets, labels, checklists,
//! comments, activity and links to git refs. Lives beside the workspace file as
//! `agency.db`; boards are keyed by the stable `Project::id`.
//!
//! Callers keep a board in memory and write each change through here, so nothing in
//! this module should be called once per frame.


use rusqlite::types::{FromSql, FromSqlError, FromSqlResult, ToSqlOutput, ValueRef};
use rusqlite::{params, Connection, OptionalExtension, Row, ToSql};
use std::collections::HashMap;
use std::fmt;
use std::path::{Path, PathBuf};

// ---------------------------------------------------------------- errors

#[derive(Debug)]
pub enum Error {
    Sql(rusqlite::Error),
    Invalid(String),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Sql(e) => write!(f, "database error: {e}"),
            Error::Invalid(msg) => f.write_str(msg),
        }
    }
}

impl From<rusqlite::Error> for Error {
    fn from(e: rusqlite::Error) -> Self {
        Error::Sql(e)
    }
}

pub type Result<T> = std::result::Result<T, Error>;

// ---------------------------------------------------------------- schema

/// Applied in order; `PRAGMA user_version` records how many have run. Never edit a
/// shipped entry: append a new one instead.
const MIGRATIONS: &[&str] = &[r#"
CREATE TABLE boards (
    id              INTEGER PRIMARY KEY,
    project_id      TEXT    NOT NULL UNIQUE,
    key_prefix      TEXT    NOT NULL,
    next_ticket_no  INTEGER NOT NULL DEFAULT 1,
    created_at      INTEGER NOT NULL
);

CREATE TABLE board_columns (
    id          INTEGER PRIMARY KEY,
    board_id    INTEGER NOT NULL REFERENCES boards(id) ON DELETE CASCADE,
    name        TEXT    NOT NULL,
    color       INTEGER NOT NULL,
    rank        REAL    NOT NULL,
    wip_limit   INTEGER,
    is_done     INTEGER NOT NULL DEFAULT 0,
    archived    INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX board_columns_by_board ON board_columns(board_id, rank);

CREATE TABLE tickets (
    id          INTEGER PRIMARY KEY,
    board_id    INTEGER NOT NULL REFERENCES boards(id) ON DELETE CASCADE,
    column_id   INTEGER NOT NULL REFERENCES board_columns(id) ON DELETE CASCADE,
    number      INTEGER NOT NULL,
    title       TEXT    NOT NULL,
    description TEXT    NOT NULL DEFAULT '',
    kind        TEXT    NOT NULL DEFAULT 'task',
    priority    TEXT    NOT NULL DEFAULT 'medium',
    assignee    TEXT    NOT NULL DEFAULT '',
    estimate    REAL,
    due_date    TEXT,
    rank        REAL    NOT NULL,
    archived    INTEGER NOT NULL DEFAULT 0,
    created_at  INTEGER NOT NULL,
    updated_at  INTEGER NOT NULL,
    UNIQUE (board_id, number)
);
CREATE INDEX tickets_by_column ON tickets(column_id, rank);

CREATE TABLE labels (
    id          INTEGER PRIMARY KEY,
    board_id    INTEGER NOT NULL REFERENCES boards(id) ON DELETE CASCADE,
    name        TEXT    NOT NULL,
    color       INTEGER NOT NULL
);

CREATE TABLE ticket_labels (
    ticket_id   INTEGER NOT NULL REFERENCES tickets(id) ON DELETE CASCADE,
    label_id    INTEGER NOT NULL REFERENCES labels(id) ON DELETE CASCADE,
    PRIMARY KEY (ticket_id, label_id)
);

CREATE TABLE checklist_items (
    id          INTEGER PRIMARY KEY,
    ticket_id   INTEGER NOT NULL REFERENCES tickets(id) ON DELETE CASCADE,
    text        TEXT    NOT NULL,
    done        INTEGER NOT NULL DEFAULT 0,
    rank        REAL    NOT NULL
);
CREATE INDEX checklist_by_ticket ON checklist_items(ticket_id, rank);

CREATE TABLE comments (
    id          INTEGER PRIMARY KEY,
    ticket_id   INTEGER NOT NULL REFERENCES tickets(id) ON DELETE CASCADE,
    body        TEXT    NOT NULL,
    created_at  INTEGER NOT NULL,
    updated_at  INTEGER NOT NULL
);
CREATE INDEX comments_by_ticket ON comments(ticket_id, created_at);

CREATE TABLE activity (
    id          INTEGER PRIMARY KEY,
    ticket_id   INTEGER NOT NULL REFERENCES tickets(id) ON DELETE CASCADE,
    kind        TEXT    NOT NULL,
    detail      TEXT    NOT NULL,
    at          INTEGER NOT NULL
);
CREATE INDEX activity_by_ticket ON activity(ticket_id, at);

CREATE TABLE ticket_links (
    id          INTEGER PRIMARY KEY,
    ticket_id   INTEGER NOT NULL REFERENCES tickets(id) ON DELETE CASCADE,
    repo        TEXT    NOT NULL,
    kind        TEXT    NOT NULL,
    target      TEXT    NOT NULL,
    UNIQUE (ticket_id, repo, kind, target)
);

CREATE VIRTUAL TABLE tickets_fts USING fts5(
    title, description, content='tickets', content_rowid='id', tokenize='unicode61'
);
CREATE TRIGGER tickets_fts_insert AFTER INSERT ON tickets BEGIN
    INSERT INTO tickets_fts(rowid, title, description) VALUES (new.id, new.title, new.description);
END;
CREATE TRIGGER tickets_fts_delete AFTER DELETE ON tickets BEGIN
    INSERT INTO tickets_fts(tickets_fts, rowid, title, description)
        VALUES ('delete', old.id, old.title, old.description);
END;
CREATE TRIGGER tickets_fts_update AFTER UPDATE OF title, description ON tickets BEGIN
    INSERT INTO tickets_fts(tickets_fts, rowid, title, description)
        VALUES ('delete', old.id, old.title, old.description);
    INSERT INTO tickets_fts(rowid, title, description) VALUES (new.id, new.title, new.description);
END;
"#];

/// Default palette (0xRRGGBB) offered for columns and labels.
pub const PALETTE: [u32; 8] =
    [0x8C8C8C, 0x5A9BE6, 0xBE78DC, 0x50BE78, 0xE6B43C, 0xE65A5A, 0x3CB4B4, 0xE6823C];

const DEFAULT_COLUMNS: [(&str, u32, bool); 4] = [
    ("To Do", PALETTE[0], false),
    ("In Progress", PALETTE[1], false),
    ("Review", PALETTE[2], false),
    ("Done", PALETTE[3], true),
];

/// Gap between consecutive ranks when appending or renumbering.
const RANK_STEP: f64 = 1024.0;

// ---------------------------------------------------------------- enums

macro_rules! sql_enum {
    ($name:ident { $($variant:ident => $sql:literal, $label:literal;)+ }) => {
        #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
        pub enum $name { $($variant),+ }

        // Not every enum uses every helper (activity kinds are never listed in the UI).
        #[allow(dead_code)]
        impl $name {
            pub const ALL: &'static [$name] = &[$($name::$variant),+];

            pub fn as_str(self) -> &'static str {
                match self { $($name::$variant => $sql),+ }
            }

            pub fn label(self) -> &'static str {
                match self { $($name::$variant => $label),+ }
            }

            pub(crate) fn parse(s: &str) -> Option<Self> {
                match s { $($sql => Some($name::$variant),)+ _ => None }
            }
        }

        impl ToSql for $name {
            fn to_sql(&self) -> rusqlite::Result<ToSqlOutput<'_>> {
                Ok(self.as_str().into())
            }
        }

        impl FromSql for $name {
            fn column_result(v: ValueRef<'_>) -> FromSqlResult<Self> {
                let s = v.as_str()?;
                Self::parse(s).ok_or_else(|| {
                    FromSqlError::Other(format!("unknown {} '{s}'", stringify!($name)).into())
                })
            }
        }
    };
}

sql_enum!(TicketKind {
    Task => "task", "Task";
    Story => "story", "Story";
    Bug => "bug", "Bug";
    Epic => "epic", "Epic";
});

sql_enum!(Priority {
    Low => "low", "Low";
    Medium => "medium", "Medium";
    High => "high", "High";
    Urgent => "urgent", "Urgent";
});

sql_enum!(ActivityKind {
    Created => "created", "Created";
    Moved => "moved", "Moved";
    Updated => "updated", "Updated";
    Commented => "commented", "Commented";
    Linked => "linked", "Linked";
});

sql_enum!(LinkKind {
    Branch => "branch", "Branch";
    Commit => "commit", "Commit";
});

// ---------------------------------------------------------------- records

#[derive(Clone, Debug, PartialEq)]
pub struct Board {
    pub id: i64,
    pub project_id: String,
    pub key_prefix: String,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Column {
    pub id: i64,
    pub board_id: i64,
    pub name: String,
    /// 0xRRGGBB
    pub color: u32,
    pub rank: f64,
    pub wip_limit: Option<u32>,
    /// Tickets here count as finished.
    pub is_done: bool,
    pub archived: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Ticket {
    pub id: i64,
    pub board_id: i64,
    pub column_id: i64,
    pub number: i64,
    /// Display key such as `AD-42`; derived from the board prefix and `number`.
    pub key: String,
    pub title: String,
    /// Markdown.
    pub description: String,
    pub kind: TicketKind,
    pub priority: Priority,
    pub assignee: String,
    pub estimate: Option<f64>,
    /// `YYYY-MM-DD`.
    pub due_date: Option<String>,
    pub rank: f64,
    pub archived: bool,
    pub created_at: i64,
    pub updated_at: i64,
    // Read-only summaries for cards; `update_ticket` ignores them.
    pub label_ids: Vec<i64>,
    pub checklist_done: u32,
    pub checklist_total: u32,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Label {
    pub id: i64,
    pub board_id: i64,
    pub name: String,
    pub color: u32,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ChecklistItem {
    pub id: i64,
    pub ticket_id: i64,
    pub text: String,
    pub done: bool,
    pub rank: f64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Comment {
    pub id: i64,
    pub ticket_id: i64,
    pub body: String,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Activity {
    pub id: i64,
    pub ticket_id: i64,
    pub kind: ActivityKind,
    pub detail: String,
    pub at: i64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct TicketLink {
    pub id: i64,
    pub ticket_id: i64,
    pub repo: PathBuf,
    pub kind: LinkKind,
    pub target: String,
}

/// Everything needed to draw a board or list view. Columns and tickets are sorted by
/// rank and include archived entries; the view decides whether to show them.
#[derive(Clone, Debug)]
pub struct BoardData {
    pub board: Board,
    pub columns: Vec<Column>,
    pub tickets: Vec<Ticket>,
    pub labels: Vec<Label>,
}

/// The extra detail shown when a single ticket is open.
#[derive(Clone, Debug)]
pub struct TicketDetail {
    pub ticket: Ticket,
    pub checklist: Vec<ChecklistItem>,
    pub comments: Vec<Comment>,
    /// Newest first.
    pub activity: Vec<Activity>,
    pub links: Vec<TicketLink>,
}

// ---------------------------------------------------------------- database

pub struct Db {
    conn: Connection,
}

const TICKET_SELECT: &str = "
    SELECT t.id, t.board_id, t.column_id, t.number, b.key_prefix, t.title, t.description,
           t.kind, t.priority, t.assignee, t.estimate, t.due_date, t.rank, t.archived,
           t.created_at, t.updated_at,
           (SELECT COUNT(*) FROM checklist_items c WHERE c.ticket_id = t.id AND c.done),
           (SELECT COUNT(*) FROM checklist_items c WHERE c.ticket_id = t.id)
    FROM tickets t JOIN boards b ON b.id = t.board_id";

impl Db {
    pub fn file() -> Option<PathBuf> {
        dirs::config_dir().map(|d| d.join("agency-desktop").join("agency.db"))
    }

    pub fn open() -> Result<Self> {
        let file = Self::file().ok_or_else(|| Error::Invalid("no config directory available".into()))?;
        if let Some(dir) = file.parent() {
            std::fs::create_dir_all(dir)
                .map_err(|e| Error::Invalid(format!("could not create {}: {e}", dir.display())))?;
        }
        Self::init(Connection::open(&file)?)
    }

    #[cfg(test)]
    pub fn open_in_memory() -> Result<Self> {
        Self::init(Connection::open_in_memory()?)
    }

    /// A second connection to the same database file, for work on a background thread.
    /// The schema is already migrated, and WAL plus the busy timeout let the two connections
    /// share the file. `None` for an in-memory database, which can't be shared.
    pub fn sibling(&self) -> Result<Option<Db>> {
        let Some(path) = self.conn.path().filter(|p| !p.is_empty()) else { return Ok(None) };
        let conn = Connection::open(path)?;
        conn.pragma_update(None, "foreign_keys", true)?;
        conn.pragma_update(None, "busy_timeout", 5000)?;
        Ok(Some(Db { conn }))
    }

    fn init(mut conn: Connection) -> Result<Self> {
        conn.pragma_update(None, "foreign_keys", true)?;
        conn.pragma_update(None, "busy_timeout", 5000)?;
        // Returns the mode it settled on ("memory" for in-memory databases).
        conn.pragma_update_and_check(None, "journal_mode", "WAL", |_| Ok(()))?;
        migrate(&mut conn)?;
        Ok(Self { conn })
    }

    // ------------------------------------------------------------ boards

    /// Returns the project's board, creating it with the default columns on first use.
    pub fn ensure_board(&mut self, project_id: &str, project_name: &str) -> Result<Board> {
        if let Some(board) = self.board_for_project(project_id)? {
            return Ok(board);
        }
        let tx = self.conn.transaction()?;
        tx.execute(
            "INSERT INTO boards (project_id, key_prefix, created_at) VALUES (?1, ?2, ?3)",
            params![project_id, key_prefix_for(project_name), now()],
        )?;
        let board_id = tx.last_insert_rowid();
        for (i, (name, color, is_done)) in DEFAULT_COLUMNS.iter().enumerate() {
            tx.execute(
                "INSERT INTO board_columns (board_id, name, color, rank, is_done) VALUES (?1, ?2, ?3, ?4, ?5)",
                params![board_id, name, color, (i + 1) as f64 * RANK_STEP, is_done],
            )?;
        }
        tx.commit()?;
        self.board_for_project(project_id)?
            .ok_or_else(|| Error::Invalid("board vanished after creation".into()))
    }

    pub fn board_for_project(&self, project_id: &str) -> Result<Option<Board>> {
        Ok(self
            .conn
            .query_row(
                "SELECT id, project_id, key_prefix FROM boards WHERE project_id = ?1",
                [project_id],
                |r| Ok(Board { id: r.get(0)?, project_id: r.get(1)?, key_prefix: r.get(2)? }),
            )
            .optional()?)
    }

    /// Changes the prefix of every ticket key on the board, e.g. `AD` → `AGD`.
    pub fn set_key_prefix(&mut self, board_id: i64, prefix: &str) -> Result<()> {
        let prefix = prefix.trim().to_uppercase();
        if prefix.is_empty() || !prefix.chars().all(|c| c.is_ascii_alphanumeric()) {
            return Err(Error::Invalid("a ticket prefix must be letters and digits only".into()));
        }
        self.conn.execute("UPDATE boards SET key_prefix = ?1 WHERE id = ?2", params![prefix, board_id])?;
        Ok(())
    }

    /// Removes the board and everything on it. Call when its project is deleted.
    pub fn delete_board_for_project(&mut self, project_id: &str) -> Result<()> {
        self.conn.execute("DELETE FROM boards WHERE project_id = ?1", [project_id])?;
        Ok(())
    }

    /// How many tickets (archived included) are on a project's board; 0 if it has none.
    pub fn ticket_count_for_project(&self, project_id: &str) -> Result<usize> {
        let n: i64 = self.conn.query_row(
            "SELECT COUNT(*) FROM tickets t JOIN boards b ON b.id = t.board_id WHERE b.project_id = ?1",
            [project_id],
            |r| r.get(0),
        )?;
        Ok(n as usize)
    }

    pub fn load_board(&self, board_id: i64) -> Result<BoardData> {
        let board = self.conn.query_row(
            "SELECT id, project_id, key_prefix FROM boards WHERE id = ?1",
            [board_id],
            |r| Ok(Board { id: r.get(0)?, project_id: r.get(1)?, key_prefix: r.get(2)? }),
        )?;
        let columns = self.columns(board_id)?;
        let mut tickets = self.query_tickets("WHERE t.board_id = ?1 ORDER BY t.rank, t.id", [board_id])?;

        let mut labels_by_ticket: HashMap<i64, Vec<i64>> = HashMap::new();
        let mut stmt = self.conn.prepare_cached(
            "SELECT tl.ticket_id, tl.label_id FROM ticket_labels tl
             JOIN tickets t ON t.id = tl.ticket_id WHERE t.board_id = ?1 ORDER BY tl.label_id",
        )?;
        for row in stmt.query_map([board_id], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)))? {
            let (ticket, label) = row?;
            labels_by_ticket.entry(ticket).or_default().push(label);
        }
        for t in &mut tickets {
            t.label_ids = labels_by_ticket.remove(&t.id).unwrap_or_default();
        }

        Ok(BoardData { board, columns, tickets, labels: self.labels(board_id)? })
    }

    // ------------------------------------------------------------ columns

    fn columns(&self, board_id: i64) -> Result<Vec<Column>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT id, board_id, name, color, rank, wip_limit, is_done, archived
             FROM board_columns WHERE board_id = ?1 ORDER BY rank, id",
        )?;
        let rows = stmt.query_map([board_id], column_row)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    fn column(&self, id: i64) -> Result<Column> {
        Ok(self.conn.query_row(
            "SELECT id, board_id, name, color, rank, wip_limit, is_done, archived
             FROM board_columns WHERE id = ?1",
            [id],
            column_row,
        )?)
    }

    /// Adds a column at the right-hand end of the board.
    pub fn create_column(&mut self, board_id: i64, name: &str, color: u32) -> Result<Column> {
        let name = required(name, "column name")?;
        let rank = next_rank(&self.conn, "board_columns", "board_id", board_id)?;
        self.conn.execute(
            "INSERT INTO board_columns (board_id, name, color, rank) VALUES (?1, ?2, ?3, ?4)",
            params![board_id, name, color, rank],
        )?;
        self.column(self.conn.last_insert_rowid())
    }

    /// Saves name, colour, WIP limit, done flag and archived flag. Use `move_column` to reorder.
    pub fn update_column(&mut self, column: &Column) -> Result<()> {
        let name = required(&column.name, "column name")?;
        self.conn.execute(
            "UPDATE board_columns SET name = ?1, color = ?2, wip_limit = ?3, is_done = ?4, archived = ?5
             WHERE id = ?6",
            params![name, column.color, column.wip_limit, column.is_done, column.archived, column.id],
        )?;
        Ok(())
    }

    /// Moves a column to `index` among the board's columns (0 = leftmost).
    pub fn move_column(&mut self, id: i64, index: usize) -> Result<()> {
        let board_id = self.column(id)?.board_id;
        let tx = self.conn.transaction()?;
        reposition(&tx, "board_columns", "board_id", board_id, "", id, index)?;
        tx.commit()?;
        Ok(())
    }

    /// Deletes a column. If it still holds tickets they are moved to the end of
    /// `move_tickets_to`, which is required in that case.
    pub fn delete_column(&mut self, id: i64, move_tickets_to: Option<i64>) -> Result<()> {
        let column = self.column(id)?;
        let tx = self.conn.transaction()?;
        let siblings: i64 =
            tx.query_row("SELECT COUNT(*) FROM board_columns WHERE board_id = ?1", [column.board_id], |r| r.get(0))?;
        if siblings <= 1 {
            return Err(Error::Invalid("a board needs at least one column".into()));
        }
        let tickets: i64 = tx.query_row("SELECT COUNT(*) FROM tickets WHERE column_id = ?1", [id], |r| r.get(0))?;
        if tickets > 0 {
            let target = match move_tickets_to {
                Some(t) if t != id => t,
                _ => return Err(Error::Invalid(format!("choose where the {tickets} ticket(s) in '{}' should go", column.name))),
            };
            let (target_board, target_name): (i64, String) = tx.query_row(
                "SELECT board_id, name FROM board_columns WHERE id = ?1",
                [target],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?;
            if target_board != column.board_id {
                return Err(Error::Invalid("tickets can only move to a column on the same board".into()));
            }
            // Shift the moved block past the target's last ticket, keeping its internal order.
            let offset: f64 = tx.query_row(
                "SELECT COALESCE((SELECT MAX(rank) FROM tickets WHERE column_id = ?1), 0) + ?3
                        - (SELECT MIN(rank) FROM tickets WHERE column_id = ?2)",
                params![target, id, RANK_STEP],
                |r| r.get(0),
            )?;
            let detail = format!("{} → {target_name}", column.name);
            tx.execute(
                "INSERT INTO activity (ticket_id, kind, detail, at)
                 SELECT id, ?1, ?2, ?3 FROM tickets WHERE column_id = ?4",
                params![ActivityKind::Moved, detail, now(), id],
            )?;
            tx.execute(
                "UPDATE tickets SET column_id = ?1, rank = rank + ?2, updated_at = ?3 WHERE column_id = ?4",
                params![target, offset, now(), id],
            )?;
        }
        tx.execute("DELETE FROM board_columns WHERE id = ?1", [id])?;
        tx.commit()?;
        Ok(())
    }

    // ------------------------------------------------------------ tickets

    fn query_tickets<P: rusqlite::Params>(&self, filter: &str, params: P) -> Result<Vec<Ticket>> {
        let mut stmt = self.conn.prepare_cached(&format!("{TICKET_SELECT} {filter}"))?;
        let rows = stmt.query_map(params, ticket_row)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn ticket(&self, id: i64) -> Result<Ticket> {
        let mut ticket = self
            .query_tickets("WHERE t.id = ?1", [id])?
            .pop()
            .ok_or(Error::Sql(rusqlite::Error::QueryReturnedNoRows))?;
        let mut stmt =
            self.conn.prepare_cached("SELECT label_id FROM ticket_labels WHERE ticket_id = ?1 ORDER BY label_id")?;
        ticket.label_ids = stmt.query_map([id], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?;
        Ok(ticket)
    }

    /// Looks a ticket up by the number in its key (`42` in `AD-42`).
    pub fn ticket_by_number(&self, board_id: i64, number: i64) -> Result<Option<Ticket>> {
        let id: Option<i64> = self
            .conn
            .query_row("SELECT id FROM tickets WHERE board_id = ?1 AND number = ?2", [board_id, number], |r| r.get(0))
            .optional()?;
        id.map(|id| self.ticket(id)).transpose()
    }

    pub fn ticket_detail(&self, id: i64) -> Result<TicketDetail> {
        let ticket = self.ticket(id)?;

        let mut stmt = self.conn.prepare_cached(
            "SELECT id, ticket_id, text, done, rank FROM checklist_items WHERE ticket_id = ?1 ORDER BY rank, id",
        )?;
        let checklist = stmt
            .query_map([id], |r| {
                Ok(ChecklistItem { id: r.get(0)?, ticket_id: r.get(1)?, text: r.get(2)?, done: r.get(3)?, rank: r.get(4)? })
            })?
            .collect::<rusqlite::Result<_>>()?;

        let mut stmt = self.conn.prepare_cached(
            "SELECT id, ticket_id, body, created_at, updated_at FROM comments WHERE ticket_id = ?1 ORDER BY created_at, id",
        )?;
        let comments = stmt
            .query_map([id], |r| {
                Ok(Comment {
                    id: r.get(0)?,
                    ticket_id: r.get(1)?,
                    body: r.get(2)?,
                    created_at: r.get(3)?,
                    updated_at: r.get(4)?,
                })
            })?
            .collect::<rusqlite::Result<_>>()?;

        let mut stmt = self.conn.prepare_cached(
            "SELECT id, ticket_id, kind, detail, at FROM activity WHERE ticket_id = ?1 ORDER BY at DESC, id DESC",
        )?;
        let activity = stmt
            .query_map([id], |r| {
                Ok(Activity { id: r.get(0)?, ticket_id: r.get(1)?, kind: r.get(2)?, detail: r.get(3)?, at: r.get(4)? })
            })?
            .collect::<rusqlite::Result<_>>()?;

        Ok(TicketDetail { ticket, checklist, comments, activity, links: self.links(id)? })
    }

    /// Creates a ticket at the bottom of `column_id` and assigns it the board's next key.
    pub fn create_ticket(&mut self, column_id: i64, title: &str) -> Result<Ticket> {
        let title = required(title, "ticket title")?;
        let column = self.column(column_id)?;
        let tx = self.conn.transaction()?;
        let number: i64 =
            tx.query_row("SELECT next_ticket_no FROM boards WHERE id = ?1", [column.board_id], |r| r.get(0))?;
        tx.execute("UPDATE boards SET next_ticket_no = ?1 WHERE id = ?2", [number + 1, column.board_id])?;
        let rank = next_rank(&tx, "tickets", "column_id", column_id)?;
        let at = now();
        tx.execute(
            "INSERT INTO tickets (board_id, column_id, number, title, rank, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?6)",
            params![column.board_id, column_id, number, title, rank, at],
        )?;
        let id = tx.last_insert_rowid();
        log(&tx, id, ActivityKind::Created, &format!("in {}", column.name))?;
        tx.commit()?;
        self.ticket(id)
    }

    /// Saves the editable fields of a ticket and records what changed. Column and
    /// position are changed with `move_ticket`; labels with `set_ticket_labels`.
    pub fn update_ticket(&mut self, ticket: &Ticket) -> Result<()> {
        let title = required(&ticket.title, "ticket title")?;
        let old = self.ticket(ticket.id)?;
        let changes = describe_changes(&old, ticket);
        if changes.is_empty() {
            return Ok(());
        }
        let tx = self.conn.transaction()?;
        tx.execute(
            "UPDATE tickets SET title = ?1, description = ?2, kind = ?3, priority = ?4, assignee = ?5,
                    estimate = ?6, due_date = ?7, archived = ?8, updated_at = ?9
             WHERE id = ?10",
            params![
                title,
                ticket.description,
                ticket.kind,
                ticket.priority,
                ticket.assignee.trim(),
                ticket.estimate,
                ticket.due_date.as_deref().map(str::trim).filter(|d| !d.is_empty()),
                ticket.archived,
                now(),
                ticket.id
            ],
        )?;
        for change in changes {
            log(&tx, ticket.id, ActivityKind::Updated, &change)?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Moves a ticket into `column_id` at `index` among that column's unarchived
    /// tickets (0 = top). Works for reordering within a column too.
    pub fn move_ticket(&mut self, id: i64, column_id: i64, index: usize) -> Result<()> {
        let ticket = self.ticket(id)?;
        let target = self.column(column_id)?;
        if target.board_id != ticket.board_id {
            return Err(Error::Invalid("tickets can only move to a column on the same board".into()));
        }
        let tx = self.conn.transaction()?;
        reposition(&tx, "tickets", "column_id", column_id, "AND archived = 0", id, index)?;
        tx.execute("UPDATE tickets SET updated_at = ?1 WHERE id = ?2", params![now(), id])?;
        if ticket.column_id != column_id {
            let from: String = tx.query_row("SELECT name FROM board_columns WHERE id = ?1", [ticket.column_id], |r| r.get(0))?;
            log(&tx, id, ActivityKind::Moved, &format!("{from} → {}", target.name))?;
        }
        tx.commit()?;
        Ok(())
    }

    pub fn delete_ticket(&mut self, id: i64) -> Result<()> {
        self.conn.execute("DELETE FROM tickets WHERE id = ?1", [id])?;
        Ok(())
    }

    /// Re-creates a deleted ticket from a `ticket_detail` snapshot taken before deletion,
    /// keeping its ids, key, checklist, comments, activity and links. Labels that have
    /// since been deleted are dropped; if its column is gone it lands in the first column.
    pub fn restore_ticket(&mut self, snapshot: &TicketDetail) -> Result<()> {
        let t = &snapshot.ticket;
        let tx = self.conn.transaction()?;
        let column: i64 = tx.query_row(
            "SELECT id FROM board_columns WHERE board_id = ?1 ORDER BY id = ?2 DESC, rank LIMIT 1",
            params![t.board_id, t.column_id],
            |r| r.get(0),
        )?;
        tx.execute(
            "INSERT INTO tickets (id, board_id, column_id, number, title, description, kind, priority,
                                  assignee, estimate, due_date, rank, archived, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15)",
            params![
                t.id, t.board_id, column, t.number, t.title, t.description, t.kind, t.priority,
                t.assignee, t.estimate, t.due_date, t.rank, t.archived, t.created_at, now()
            ],
        )?;
        for label in &t.label_ids {
            tx.execute(
                "INSERT INTO ticket_labels (ticket_id, label_id) SELECT ?1, id FROM labels WHERE id = ?2",
                [t.id, *label],
            )?;
        }
        for c in &snapshot.checklist {
            tx.execute(
                "INSERT INTO checklist_items (id, ticket_id, text, done, rank) VALUES (?1, ?2, ?3, ?4, ?5)",
                params![c.id, t.id, c.text, c.done, c.rank],
            )?;
        }
        for c in &snapshot.comments {
            tx.execute(
                "INSERT INTO comments (id, ticket_id, body, created_at, updated_at) VALUES (?1, ?2, ?3, ?4, ?5)",
                params![c.id, t.id, c.body, c.created_at, c.updated_at],
            )?;
        }
        for a in &snapshot.activity {
            tx.execute(
                "INSERT INTO activity (id, ticket_id, kind, detail, at) VALUES (?1, ?2, ?3, ?4, ?5)",
                params![a.id, t.id, a.kind, a.detail, a.at],
            )?;
        }
        for l in &snapshot.links {
            tx.execute(
                "INSERT INTO ticket_links (id, ticket_id, repo, kind, target) VALUES (?1, ?2, ?3, ?4, ?5)",
                params![l.id, t.id, l.repo.to_string_lossy(), l.kind, l.target],
            )?;
        }
        log(&tx, t.id, ActivityKind::Updated, "Restored after deletion")?;
        tx.commit()?;
        Ok(())
    }

    /// Full-text search over titles and descriptions, plus key lookups (`AD-42` or `42`).
    /// Returns matching ticket ids, best match first.
    pub fn search(&self, board_id: i64, query: &str) -> Result<Vec<i64>> {
        let mut ids = Vec::new();
        if let Some(number) = key_number(query) {
            if let Some(t) = self.ticket_by_number(board_id, number)? {
                ids.push(t.id);
            }
        }
        let Some(fts) = fts_query(query) else { return Ok(ids) };
        let mut stmt = self.conn.prepare_cached(
            "SELECT t.id FROM tickets_fts JOIN tickets t ON t.id = tickets_fts.rowid
             WHERE tickets_fts MATCH ?1 AND t.board_id = ?2 ORDER BY tickets_fts.rank",
        )?;
        for id in stmt.query_map(params![fts, board_id], |r| r.get::<_, i64>(0))? {
            let id = id?;
            if !ids.contains(&id) {
                ids.push(id);
            }
        }
        Ok(ids)
    }

    // ------------------------------------------------------------ labels

    fn labels(&self, board_id: i64) -> Result<Vec<Label>> {
        let mut stmt = self
            .conn
            .prepare_cached("SELECT id, board_id, name, color FROM labels WHERE board_id = ?1 ORDER BY name COLLATE NOCASE")?;
        let rows = stmt.query_map([board_id], |r| {
            Ok(Label { id: r.get(0)?, board_id: r.get(1)?, name: r.get(2)?, color: r.get(3)? })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn create_label(&mut self, board_id: i64, name: &str, color: u32) -> Result<Label> {
        let name = required(name, "label name")?;
        self.conn.execute(
            "INSERT INTO labels (board_id, name, color) VALUES (?1, ?2, ?3)",
            params![board_id, name, color],
        )?;
        Ok(Label { id: self.conn.last_insert_rowid(), board_id, name: name.to_string(), color })
    }

    pub fn update_label(&mut self, label: &Label) -> Result<()> {
        let name = required(&label.name, "label name")?;
        self.conn.execute(
            "UPDATE labels SET name = ?1, color = ?2 WHERE id = ?3",
            params![name, label.color, label.id],
        )?;
        Ok(())
    }

    pub fn delete_label(&mut self, id: i64) -> Result<()> {
        self.conn.execute("DELETE FROM labels WHERE id = ?1", [id])?;
        Ok(())
    }

    /// Replaces the ticket's labels with `label_ids`.
    pub fn set_ticket_labels(&mut self, ticket_id: i64, label_ids: &[i64]) -> Result<()> {
        let old = self.ticket(ticket_id)?.label_ids;
        let mut new = label_ids.to_vec();
        new.sort_unstable();
        new.dedup();
        if old == new {
            return Ok(());
        }
        let tx = self.conn.transaction()?;
        tx.execute("DELETE FROM ticket_labels WHERE ticket_id = ?1", [ticket_id])?;
        for label in &new {
            tx.execute(
                "INSERT INTO ticket_labels (ticket_id, label_id)
                 SELECT ?1, l.id FROM labels l JOIN tickets t ON t.board_id = l.board_id
                 WHERE l.id = ?2 AND t.id = ?1",
                [ticket_id, *label],
            )?;
        }
        log(&tx, ticket_id, ActivityKind::Updated, "Labels changed")?;
        tx.execute("UPDATE tickets SET updated_at = ?1 WHERE id = ?2", params![now(), ticket_id])?;
        tx.commit()?;
        Ok(())
    }

    // ------------------------------------------------------------ checklist

    pub fn add_checklist_item(&mut self, ticket_id: i64, text: &str) -> Result<ChecklistItem> {
        let text = required(text, "checklist item")?;
        let rank = next_rank(&self.conn, "checklist_items", "ticket_id", ticket_id)?;
        self.conn.execute(
            "INSERT INTO checklist_items (ticket_id, text, rank) VALUES (?1, ?2, ?3)",
            params![ticket_id, text, rank],
        )?;
        Ok(ChecklistItem { id: self.conn.last_insert_rowid(), ticket_id, text: text.to_string(), done: false, rank })
    }

    /// Saves text and done state. Use `move_checklist_item` to reorder.
    pub fn update_checklist_item(&mut self, item: &ChecklistItem) -> Result<()> {
        let text = required(&item.text, "checklist item")?;
        self.conn.execute(
            "UPDATE checklist_items SET text = ?1, done = ?2 WHERE id = ?3",
            params![text, item.done, item.id],
        )?;
        Ok(())
    }

    pub fn move_checklist_item(&mut self, id: i64, index: usize) -> Result<()> {
        let ticket_id: i64 =
            self.conn.query_row("SELECT ticket_id FROM checklist_items WHERE id = ?1", [id], |r| r.get(0))?;
        let tx = self.conn.transaction()?;
        reposition(&tx, "checklist_items", "ticket_id", ticket_id, "", id, index)?;
        tx.commit()?;
        Ok(())
    }

    pub fn checklist_item(&self, id: i64) -> Result<ChecklistItem> {
        Ok(self.conn.query_row(
            "SELECT id, ticket_id, text, done, rank FROM checklist_items WHERE id = ?1",
            [id],
            |r| Ok(ChecklistItem { id: r.get(0)?, ticket_id: r.get(1)?, text: r.get(2)?, done: r.get(3)?, rank: r.get(4)? }),
        )?)
    }

    /// Puts a deleted item back where it was (same rank, text and done state), under a new id.
    pub fn restore_checklist_item(&mut self, item: &ChecklistItem) -> Result<ChecklistItem> {
        self.conn.execute(
            "INSERT INTO checklist_items (ticket_id, text, done, rank) VALUES (?1, ?2, ?3, ?4)",
            params![item.ticket_id, item.text, item.done, item.rank],
        )?;
        Ok(ChecklistItem { id: self.conn.last_insert_rowid(), ..item.clone() })
    }

    pub fn delete_checklist_item(&mut self, id: i64) -> Result<()> {
        self.conn.execute("DELETE FROM checklist_items WHERE id = ?1", [id])?;
        Ok(())
    }

    // ------------------------------------------------------------ comments

    pub fn add_comment(&mut self, ticket_id: i64, body: &str) -> Result<Comment> {
        let body = required(body, "comment")?;
        let at = now();
        let tx = self.conn.transaction()?;
        tx.execute(
            "INSERT INTO comments (ticket_id, body, created_at, updated_at) VALUES (?1, ?2, ?3, ?3)",
            params![ticket_id, body, at],
        )?;
        let id = tx.last_insert_rowid();
        log(&tx, ticket_id, ActivityKind::Commented, "Added a comment")?;
        tx.commit()?;
        Ok(Comment { id, ticket_id, body: body.to_string(), created_at: at, updated_at: at })
    }

    pub fn update_comment(&mut self, id: i64, body: &str) -> Result<()> {
        let body = required(body, "comment")?;
        self.conn.execute(
            "UPDATE comments SET body = ?1, updated_at = ?2 WHERE id = ?3",
            params![body, now(), id],
        )?;
        Ok(())
    }

    pub fn delete_comment(&mut self, id: i64) -> Result<()> {
        self.conn.execute("DELETE FROM comments WHERE id = ?1", [id])?;
        Ok(())
    }

    // ------------------------------------------------------------ git links

    fn links(&self, ticket_id: i64) -> Result<Vec<TicketLink>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT id, ticket_id, repo, kind, target FROM ticket_links WHERE ticket_id = ?1 ORDER BY id",
        )?;
        let rows = stmt.query_map([ticket_id], |r| {
            Ok(TicketLink {
                id: r.get(0)?,
                ticket_id: r.get(1)?,
                repo: PathBuf::from(r.get::<_, String>(2)?),
                kind: r.get(3)?,
                target: r.get(4)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Links a branch or commit in `repo` to the ticket. Linking the same ref twice is a
    /// no-op; returns whether a new link was added.
    pub fn add_link(&mut self, ticket_id: i64, repo: &Path, kind: LinkKind, target: &str) -> Result<bool> {
        let target = required(target, "link target")?;
        let tx = self.conn.transaction()?;
        let added = tx.execute(
            "INSERT OR IGNORE INTO ticket_links (ticket_id, repo, kind, target) VALUES (?1, ?2, ?3, ?4)",
            params![ticket_id, repo.to_string_lossy(), kind, target],
        )?;
        if added > 0 {
            log(&tx, ticket_id, ActivityKind::Linked, &format!("{} {target}", kind.label()))?;
        }
        tx.commit()?;
        Ok(added > 0)
    }

    pub fn remove_link(&mut self, id: i64) -> Result<()> {
        self.conn.execute("DELETE FROM ticket_links WHERE id = ?1", [id])?;
        Ok(())
    }
}

// ---------------------------------------------------------------- helpers

fn migrate(conn: &mut Connection) -> Result<()> {
    let version: i64 = conn.pragma_query_value(None, "user_version", |r| r.get(0))?;
    let version = usize::try_from(version).unwrap_or(0);
    if version > MIGRATIONS.len() {
        return Err(Error::Invalid(
            "agency.db was written by a newer version of Agency Desktop; please update the app".into(),
        ));
    }
    for (i, sql) in MIGRATIONS.iter().enumerate().skip(version) {
        let tx = conn.transaction()?;
        tx.execute_batch(sql)?;
        tx.pragma_update(None, "user_version", (i + 1) as i64)?;
        tx.commit()?;
    }
    Ok(())
}

fn now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn required<'a>(value: &'a str, what: &str) -> Result<&'a str> {
    let value = value.trim();
    if value.is_empty() {
        Err(Error::Invalid(format!("the {what} cannot be empty")))
    } else {
        Ok(value)
    }
}

fn log(conn: &Connection, ticket_id: i64, kind: ActivityKind, detail: &str) -> Result<()> {
    conn.execute(
        "INSERT INTO activity (ticket_id, kind, detail, at) VALUES (?1, ?2, ?3, ?4)",
        params![ticket_id, kind, detail, now()],
    )?;
    Ok(())
}

fn column_row(r: &Row<'_>) -> rusqlite::Result<Column> {
    Ok(Column {
        id: r.get(0)?,
        board_id: r.get(1)?,
        name: r.get(2)?,
        color: r.get(3)?,
        rank: r.get(4)?,
        wip_limit: r.get(5)?,
        is_done: r.get(6)?,
        archived: r.get(7)?,
    })
}

fn ticket_row(r: &Row<'_>) -> rusqlite::Result<Ticket> {
    let number: i64 = r.get(3)?;
    let prefix: String = r.get(4)?;
    Ok(Ticket {
        id: r.get(0)?,
        board_id: r.get(1)?,
        column_id: r.get(2)?,
        number,
        key: format!("{prefix}-{number}"),
        title: r.get(5)?,
        description: r.get(6)?,
        kind: r.get(7)?,
        priority: r.get(8)?,
        assignee: r.get(9)?,
        estimate: r.get(10)?,
        due_date: r.get(11)?,
        rank: r.get(12)?,
        archived: r.get(13)?,
        created_at: r.get(14)?,
        updated_at: r.get(15)?,
        label_ids: Vec::new(),
        checklist_done: r.get(16)?,
        checklist_total: r.get(17)?,
    })
}

/// Human-readable lines for the activity log, one per changed field. Empty when
/// saving `new` over `old` would change nothing.
pub fn describe_changes(old: &Ticket, new: &Ticket) -> Vec<String> {
    fn opt(v: &Option<impl ToString>) -> String {
        v.as_ref().map(ToString::to_string).unwrap_or_else(|| "none".into())
    }
    let mut out = Vec::new();
    if old.title != new.title.trim() {
        out.push("Title changed".to_string());
    }
    if old.description != new.description {
        out.push("Description changed".to_string());
    }
    if old.kind != new.kind {
        out.push(format!("Type: {} → {}", old.kind.label(), new.kind.label()));
    }
    if old.priority != new.priority {
        out.push(format!("Priority: {} → {}", old.priority.label(), new.priority.label()));
    }
    if old.assignee != new.assignee.trim() {
        out.push(format!("Assignee: {} → {}", or_none(&old.assignee), or_none(new.assignee.trim())));
    }
    if old.estimate != new.estimate {
        out.push(format!("Estimate: {} → {}", opt(&old.estimate), opt(&new.estimate)));
    }
    let new_due = new.due_date.as_deref().map(str::trim).filter(|d| !d.is_empty()).map(str::to_string);
    if old.due_date != new_due {
        out.push(format!("Due: {} → {}", opt(&old.due_date), opt(&new_due)));
    }
    if old.archived != new.archived {
        out.push(if new.archived { "Archived" } else { "Restored" }.to_string());
    }
    out
}

fn or_none(s: &str) -> &str {
    if s.is_empty() { "none" } else { s }
}

/// Rank for appending after the last sibling.
fn next_rank(conn: &Connection, table: &str, scope: &str, scope_id: i64) -> Result<f64> {
    Ok(conn.query_row(
        &format!("SELECT COALESCE(MAX(rank), 0) + ?1 FROM {table} WHERE {scope} = ?2"),
        params![RANK_STEP, scope_id],
        |r| r.get(0),
    )?)
}

/// Places row `id` at `index` among the rows of `table` whose `scope` column equals
/// `scope_id` (also setting that column, which is how tickets change column). Ranks are
/// fractional, so a move normally rewrites one row; when neighbours get too close the
/// siblings are renumbered first.
fn reposition(
    conn: &Connection,
    table: &str,
    scope: &str,
    scope_id: i64,
    extra_filter: &str,
    id: i64,
    index: usize,
) -> Result<()> {
    let load = || -> Result<Vec<(i64, f64)>> {
        let mut stmt = conn.prepare_cached(&format!(
            "SELECT id, rank FROM {table} WHERE {scope} = ?1 AND id != ?2 {extra_filter} ORDER BY rank, id"
        ))?;
        let rows = stmt.query_map([scope_id, id], |r| Ok((r.get(0)?, r.get(1)?)))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    };
    let mut siblings = load()?;
    let index = index.min(siblings.len());
    let rank = match rank_at(&siblings, index) {
        Some(rank) => rank,
        None => {
            let mut stmt = conn.prepare_cached(&format!("UPDATE {table} SET rank = ?1 WHERE id = ?2"))?;
            for (i, (sibling, _)) in siblings.iter().enumerate() {
                stmt.execute(params![(i + 1) as f64 * RANK_STEP, sibling])?;
            }
            siblings = load()?;
            rank_at(&siblings, index).ok_or_else(|| Error::Invalid("could not place the item".into()))?
        }
    };
    conn.execute(
        &format!("UPDATE {table} SET rank = ?1, {scope} = ?2 WHERE id = ?3"),
        params![rank, scope_id, id],
    )?;
    Ok(())
}

/// The rank that puts an item at `index` among `siblings`, or `None` when the gap is
/// too small to split and the siblings need renumbering.
fn rank_at(siblings: &[(i64, f64)], index: usize) -> Option<f64> {
    let before = index.checked_sub(1).and_then(|i| siblings.get(i)).map(|s| s.1);
    let after = siblings.get(index).map(|s| s.1);
    match (before, after) {
        (None, None) => Some(RANK_STEP),
        (Some(b), None) => Some(b + RANK_STEP),
        (None, Some(a)) => Some(a - RANK_STEP),
        (Some(b), Some(a)) => {
            let mid = (b + a) / 2.0;
            (a - b > 1e-6 && mid > b && mid < a).then_some(mid)
        }
    }
}

/// Initials of a multi-word name (up to 4), or the first three letters of one word:
/// "Agency Desktop" → "AD", "website" → "WEB".
fn key_prefix_for(project_name: &str) -> String {
    let words: Vec<&str> = project_name
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|w| !w.is_empty())
        .collect();
    let prefix: String = match words.as_slice() {
        [] => String::new(),
        [one] => one.chars().take(3).collect(),
        many => many.iter().take(4).filter_map(|w| w.chars().next()).collect(),
    };
    if prefix.is_empty() { "TKT".to_string() } else { prefix.to_uppercase() }
}

/// `AD-42`, `ad-42` or `42` → 42.
fn key_number(query: &str) -> Option<i64> {
    let q = query.trim();
    let digits = q.rsplit_once('-').map_or(q, |(_, n)| n);
    digits.parse().ok().filter(|n| *n > 0)
}

/// Turns free text into a safe FTS5 query: every word is quoted and prefix-matched, so
/// typing never produces a syntax error and partial words still find results.
fn fts_query(query: &str) -> Option<String> {
    let terms: Vec<String> = query
        .split_whitespace()
        .map(|w| format!("\"{}\"*", w.replace('"', "\"\"")))
        .collect();
    (!terms.is_empty()).then(|| terms.join(" "))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn board(db: &mut Db) -> BoardData {
        let b = db.ensure_board("p1", "Agency Desktop").unwrap();
        db.load_board(b.id).unwrap()
    }

    fn titles_in(db: &Db, board_id: i64, column_id: i64) -> Vec<String> {
        db.load_board(board_id)
            .unwrap()
            .tickets
            .into_iter()
            .filter(|t| t.column_id == column_id)
            .map(|t| t.title)
            .collect()
    }

    #[test]
    fn migrations_run_once_and_reject_newer_databases() {
        let mut db = Db::open_in_memory().unwrap();
        migrate(&mut db.conn).unwrap();
        let v: i64 = db.conn.pragma_query_value(None, "user_version", |r| r.get(0)).unwrap();
        assert_eq!(v, MIGRATIONS.len() as i64);
        db.conn.pragma_update(None, "user_version", 99).unwrap();
        assert!(matches!(migrate(&mut db.conn), Err(Error::Invalid(_))));
    }

    #[test]
    fn a_sibling_connection_sees_the_same_file() {
        let file = std::env::temp_dir().join(format!("agency-desktop-test-sibling-{}.db", std::process::id()));
        let _ = std::fs::remove_file(&file);
        let mut db = Db::init(Connection::open(&file).unwrap()).unwrap();
        let data = board(&mut db);
        db.create_ticket(data.columns[0].id, "Shared").unwrap();
        let mut worker = db.sibling().unwrap().expect("a file database can be shared");
        let board = worker.ensure_board("p1", "Agency Desktop").unwrap();
        assert_eq!(worker.load_board(board.id).unwrap().tickets[0].title, "Shared");
        assert!(Db::open_in_memory().unwrap().sibling().unwrap().is_none());
        drop((db, worker));
        let _ = std::fs::remove_file(&file);
    }

    #[test]
    fn new_board_has_default_columns_and_is_reused() {
        let mut db = Db::open_in_memory().unwrap();
        let data = board(&mut db);
        let names: Vec<_> = data.columns.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, ["To Do", "In Progress", "Review", "Done"]);
        assert!(data.columns[3].is_done);
        assert_eq!(data.board.key_prefix, "AD");
        assert_eq!(db.ensure_board("p1", "Renamed").unwrap().id, data.board.id);
    }

    #[test]
    fn tickets_get_sequential_keys_and_creation_activity() {
        let mut db = Db::open_in_memory().unwrap();
        let data = board(&mut db);
        let a = db.create_ticket(data.columns[0].id, "  First  ").unwrap();
        let b = db.create_ticket(data.columns[0].id, "Second").unwrap();
        assert_eq!((a.key.as_str(), a.title.as_str()), ("AD-1", "First"));
        assert_eq!(b.key, "AD-2");
        assert!(db.create_ticket(data.columns[0].id, "   ").is_err());
        let detail = db.ticket_detail(a.id).unwrap();
        assert_eq!(detail.activity[0].kind, ActivityKind::Created);
    }

    #[test]
    fn move_ticket_reorders_and_changes_column() {
        let mut db = Db::open_in_memory().unwrap();
        let data = board(&mut db);
        let (todo, doing) = (data.columns[0].id, data.columns[1].id);
        let a = db.create_ticket(todo, "A").unwrap();
        db.create_ticket(todo, "B").unwrap();
        let c = db.create_ticket(todo, "C").unwrap();

        db.move_ticket(c.id, todo, 0).unwrap();
        assert_eq!(titles_in(&db, data.board.id, todo), ["C", "A", "B"]);

        db.move_ticket(a.id, doing, 0).unwrap();
        assert_eq!(titles_in(&db, data.board.id, todo), ["C", "B"]);
        assert_eq!(titles_in(&db, data.board.id, doing), ["A"]);
        let moved = &db.ticket_detail(a.id).unwrap().activity[0];
        assert_eq!((moved.kind, moved.detail.as_str()), (ActivityKind::Moved, "To Do → In Progress"));
    }

    #[test]
    fn repeated_inserts_at_the_same_spot_trigger_renumbering() {
        let mut db = Db::open_in_memory().unwrap();
        let data = board(&mut db);
        let col = data.columns[0].id;
        db.create_ticket(col, "first").unwrap();
        db.create_ticket(col, "last").unwrap();
        let mut expected = vec!["first".to_string()];
        for i in 0..80 {
            let t = db.create_ticket(col, &format!("n{i}")).unwrap();
            db.move_ticket(t.id, col, 1).unwrap();
            expected.insert(1, format!("n{i}"));
        }
        expected.push("last".into());
        assert_eq!(titles_in(&db, data.board.id, col), expected);
    }

    #[test]
    fn update_ticket_logs_each_change() {
        let mut db = Db::open_in_memory().unwrap();
        let data = board(&mut db);
        let mut t = db.create_ticket(data.columns[0].id, "Fix login").unwrap();
        t.priority = Priority::Urgent;
        t.kind = TicketKind::Bug;
        t.due_date = Some("2026-10-31".into());
        db.update_ticket(&t).unwrap();
        db.update_ticket(&t).unwrap(); // no-op, no new activity

        let detail = db.ticket_detail(t.id).unwrap();
        assert_eq!(detail.ticket.priority, Priority::Urgent);
        assert_eq!(detail.ticket.due_date.as_deref(), Some("2026-10-31"));
        let updates: Vec<_> =
            detail.activity.iter().filter(|a| a.kind == ActivityKind::Updated).map(|a| a.detail.as_str()).collect();
        assert_eq!(updates.len(), 3);
        assert!(updates.contains(&"Priority: Medium → Urgent"));
    }

    #[test]
    fn deleting_a_column_requires_a_destination_for_its_tickets() {
        let mut db = Db::open_in_memory().unwrap();
        let data = board(&mut db);
        let (todo, review) = (data.columns[0].id, data.columns[2].id);
        db.create_ticket(todo, "keep").unwrap();
        db.create_ticket(review, "r1").unwrap();
        db.create_ticket(review, "r2").unwrap();

        assert!(matches!(db.delete_column(review, None), Err(Error::Invalid(_))));
        db.delete_column(review, Some(todo)).unwrap();
        assert_eq!(titles_in(&db, data.board.id, todo), ["keep", "r1", "r2"]);
        assert_eq!(db.load_board(data.board.id).unwrap().columns.len(), 3);
    }

    #[test]
    fn columns_can_be_created_moved_and_edited() {
        let mut db = Db::open_in_memory().unwrap();
        let data = board(&mut db);
        let mut blocked = db.create_column(data.board.id, "Blocked", PALETTE[5]).unwrap();
        db.move_column(blocked.id, 1).unwrap();
        blocked.wip_limit = Some(3);
        db.update_column(&blocked).unwrap();
        let cols = db.load_board(data.board.id).unwrap().columns;
        assert_eq!(cols[1].name, "Blocked");
        assert_eq!(cols[1].wip_limit, Some(3));
    }

    #[test]
    fn labels_checklist_comments_and_links() {
        let mut db = Db::open_in_memory().unwrap();
        let data = board(&mut db);
        let t = db.create_ticket(data.columns[0].id, "Ship it").unwrap();
        let bug = db.create_label(data.board.id, "bug", PALETTE[5]).unwrap();
        let ui = db.create_label(data.board.id, "ui", PALETTE[1]).unwrap();
        db.set_ticket_labels(t.id, &[ui.id, bug.id, ui.id]).unwrap();

        let mut item = db.add_checklist_item(t.id, "write tests").unwrap();
        db.add_checklist_item(t.id, "review").unwrap();
        item.done = true;
        db.update_checklist_item(&item).unwrap();
        db.add_comment(t.id, "Looks good").unwrap();
        db.add_link(t.id, Path::new("C:/repo"), LinkKind::Branch, "AD-1-ship-it").unwrap();
        db.add_link(t.id, Path::new("C:/repo"), LinkKind::Branch, "AD-1-ship-it").unwrap();

        let card = &db.load_board(data.board.id).unwrap().tickets[0];
        assert_eq!(card.label_ids, vec![bug.id, ui.id]);
        assert_eq!((card.checklist_done, card.checklist_total), (1, 2));
        let detail = db.ticket_detail(t.id).unwrap();
        assert_eq!(detail.comments.len(), 1);
        assert_eq!(detail.links.len(), 1);

        db.delete_label(bug.id).unwrap();
        assert_eq!(db.ticket(t.id).unwrap().label_ids, vec![ui.id]);
    }

    #[test]
    fn search_matches_words_prefixes_and_keys() {
        let mut db = Db::open_in_memory().unwrap();
        let data = board(&mut db);
        let col = data.columns[0].id;
        let login = db.create_ticket(col, "Fix login redirect").unwrap();
        let mut docs = db.create_ticket(col, "Docs").unwrap();
        docs.description = "Explain the \"login\" flow".into();
        db.update_ticket(&docs).unwrap();

        assert_eq!(db.search(data.board.id, "redir").unwrap(), vec![login.id]);
        assert_eq!(db.search(data.board.id, "login").unwrap().len(), 2);
        assert_eq!(db.search(data.board.id, "ad-2").unwrap()[0], docs.id);
        assert!(db.search(data.board.id, "\"unbalanced AND (").unwrap().is_empty());
        assert!(db.search(data.board.id, "   ").unwrap().is_empty());

        // Edits are reindexed.
        let mut renamed = db.ticket(login.id).unwrap();
        renamed.title = "Fix signin".into();
        db.update_ticket(&renamed).unwrap();
        assert_eq!(db.search(data.board.id, "redirect").unwrap(), Vec::<i64>::new());
    }

    #[test]
    fn deleting_a_board_cascades_and_keeps_search_index_consistent() {
        let mut db = Db::open_in_memory().unwrap();
        let data = board(&mut db);
        let t = db.create_ticket(data.columns[0].id, "Gone soon").unwrap();
        db.add_comment(t.id, "bye").unwrap();
        db.delete_board_for_project("p1").unwrap();

        for table in ["board_columns", "tickets", "comments", "activity"] {
            let n: i64 = db.conn.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| r.get(0)).unwrap();
            assert_eq!(n, 0, "{table} not emptied");
        }
        db.conn
            .execute("INSERT INTO tickets_fts(tickets_fts, rank) VALUES ('integrity-check', 1)", [])
            .unwrap();
    }

    #[test]
    fn deleted_tickets_can_be_restored_from_a_snapshot() {
        let mut db = Db::open_in_memory().unwrap();
        let data = board(&mut db);
        let t = db.create_ticket(data.columns[1].id, "Keep me").unwrap();
        let label = db.create_label(data.board.id, "ui", PALETTE[1]).unwrap();
        db.set_ticket_labels(t.id, &[label.id]).unwrap();
        db.add_checklist_item(t.id, "step").unwrap();
        db.add_comment(t.id, "note").unwrap();
        let before = db.ticket_detail(t.id).unwrap();

        db.delete_ticket(t.id).unwrap();
        db.restore_ticket(&before).unwrap();

        let after = db.ticket_detail(t.id).unwrap();
        assert_eq!(after.ticket.key, before.ticket.key);
        assert_eq!(after.ticket.column_id, before.ticket.column_id);
        assert_eq!(after.ticket.label_ids, vec![label.id]);
        assert_eq!(after.checklist, before.checklist);
        assert_eq!(after.comments, before.comments);
        assert_eq!(after.activity.len(), before.activity.len() + 1);
        assert_eq!(db.search(data.board.id, "keep").unwrap(), vec![t.id]);
    }

    #[test]
    fn key_prefixes() {
        assert_eq!(key_prefix_for("Agency Desktop"), "AD");
        assert_eq!(key_prefix_for("website"), "WEB");
        assert_eq!(key_prefix_for("a b c d e"), "ABCD");
        assert_eq!(key_prefix_for("!!!"), "TKT");
    }
}
