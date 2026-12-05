//! The append-only session logs under `$PARD_HOME/sessions`, and the sessions they fold into.

use std::fmt;
use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use pard_model::types::{Block, Item, ToolResult};
use serde::{Deserialize, Serialize};

const VERSION: u32 = 1;
const KEEP: Duration = Duration::from_hours(30 * 24);

#[derive(Serialize, Deserialize)]
#[serde(tag = "t", rename_all = "snake_case")]
enum Line {
    Start {
        v: u32,
        id: String,
        cwd: PathBuf,
        model: String,
        preamble: String,
        at: u64,
    },
    Item {
        item: Item,
    },
    Model {
        model: String,
    },
}

/// Why a session log could not be made, read or written.
#[derive(Debug)]
pub enum StoreError {
    /// The id is not one pard gives out.
    BadId(String),
    /// No log for that id.
    Unknown(String),
    /// The log is not a session log.
    Corrupt(String),
    /// Reading or writing failed.
    Io(io::Error),
}

impl fmt::Display for StoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::BadId(id) => write!(f, "{id:?} is not a session id"),
            Self::Unknown(id) => write!(f, "no session {id}"),
            Self::Corrupt(why) => write!(f, "session log: {why}"),
            Self::Io(e) => write!(f, "session log: {e}"),
        }
    }
}

impl std::error::Error for StoreError {}

impl From<io::Error> for StoreError {
    fn from(e: io::Error) -> Self {
        Self::Io(e)
    }
}

/// The folder of session logs.
#[derive(Debug)]
pub struct Store {
    dir: PathBuf,
}

impl Store {
    /// Opens the folder, making it 0700 if missing, and deletes logs untouched for 30 days.
    ///
    /// # Errors
    ///
    /// The folder cannot be made or read, or an old log cannot be deleted.
    pub fn open(dir: PathBuf) -> Result<Self, StoreError> {
        DirBuilder::new().recursive(true).mode(0o700).create(&dir)?;
        let now = SystemTime::now();
        for entry in fs::read_dir(&dir)? {
            let entry = entry?;
            let age = now.duration_since(entry.metadata()?.modified()?);
            if age.is_ok_and(|age| age > KEEP) {
                match fs::remove_file(entry.path()) {
                    Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e.into()),
                    _ => {}
                }
            }
        }
        Ok(Self { dir })
    }

    /// Starts a new session's log with its `start` line.
    ///
    /// # Errors
    ///
    /// The log cannot be made or written.
    pub fn create(
        &self,
        cwd: PathBuf,
        model: String,
        preamble: String,
    ) -> Result<Session, StoreError> {
        let id = uuid::Uuid::new_v4().to_string();
        let log = OpenOptions::new()
            .append(true)
            .create_new(true)
            .mode(0o600)
            .open(self.path(&id))?;
        let at = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        let mut session = Session {
            log,
            id: id.clone(),
            cwd: cwd.clone(),
            model: model.clone(),
            preamble: preamble.clone(),
            items: Vec::new(),
        };
        session.append(&Line::Start {
            v: VERSION,
            id,
            cwd,
            model,
            preamble,
            at,
        })?;
        Ok(session)
    }

    /// Rebuilds a session from its log: drops a torn last line and gives an unanswered call an `interrupted` result.
    ///
    /// # Errors
    ///
    /// A bad id, no such log, a log that is not a session log, or one that cannot be read or repaired.
    pub fn load(&self, id: &str) -> Result<Session, StoreError> {
        uuid::Uuid::parse_str(id).map_err(|_| StoreError::BadId(id.to_owned()))?;
        let mut log = match OpenOptions::new()
            .read(true)
            .append(true)
            .open(self.path(id))
        {
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                return Err(StoreError::Unknown(id.to_owned()));
            }
            log => log?,
        };
        let mut text = String::new();
        log.read_to_string(&mut text)?;
        let whole = text.rfind('\n').map_or(0, |i| i + 1);
        let (mut lines, torn) = text.split_at(whole);
        if parse(torn).is_ok() {
            log.write_all(b"\n")?;
            lines = &text;
        } else if !torn.is_empty() {
            log.set_len(u64::try_from(whole).map_err(io::Error::other)?)?;
        }
        let mut session = fold(log, lines)?;
        let calls = match session.items.last() {
            Some(Item::Assistant(blocks)) => blocks
                .iter()
                .filter_map(|b| match b {
                    Block::Call(call) => Some(call.id.clone()),
                    _ => None,
                })
                .collect(),
            _ => Vec::new(),
        };
        if !calls.is_empty() {
            let results = calls
                .into_iter()
                .map(|id| ToolResult {
                    id,
                    text: "interrupted".to_owned(),
                    failed: true,
                })
                .collect();
            session.push(Item::Results(results))?;
        }
        Ok(session)
    }

    fn path(&self, id: &str) -> PathBuf {
        self.dir.join(format!("{id}.jsonl"))
    }
}

fn parse(line: &str) -> serde_json::Result<Line> {
    #[derive(Deserialize)]
    struct Tag {
        t: String,
    }
    #[derive(Deserialize)]
    struct ItemLine {
        item: Item,
    }
    let Tag { t } = serde_json::from_str(line)?;
    if t == "item" {
        let ItemLine { item } = serde_json::from_str(line)?;
        Ok(Line::Item { item })
    } else {
        serde_json::from_str(line)
    }
}

fn fold(log: File, lines: &str) -> Result<Session, StoreError> {
    let corrupt =
        |n: usize, e: &dyn fmt::Display| StoreError::Corrupt(format!("line {}: {e}", n + 1));
    let mut lines = lines.lines().enumerate();
    let first = lines
        .next()
        .ok_or_else(|| StoreError::Corrupt("empty".to_owned()))?;
    let Line::Start {
        v: VERSION,
        id,
        cwd,
        model,
        preamble,
        ..
    } = parse(first.1).map_err(|e| corrupt(0, &e))?
    else {
        return Err(corrupt(0, &"not a version 1 start line"));
    };
    let mut session = Session {
        log,
        id,
        cwd,
        model,
        preamble,
        items: Vec::new(),
    };
    for (n, line) in lines {
        match parse(line).map_err(|e| corrupt(n, &e))? {
            Line::Start { .. } => return Err(corrupt(n, &"a second start line")),
            Line::Item { item } => session.items.push(item),
            Line::Model { model } => session.model = model,
        }
    }
    Ok(session)
}

/// One session: its log and the conversation the log folds into.
#[derive(Debug)]
pub struct Session {
    log: File,
    id: String,
    cwd: PathBuf,
    model: String,
    preamble: String,
    items: Vec<Item>,
}

impl Session {
    /// The session's id.
    #[must_use]
    pub fn id(&self) -> &str {
        &self.id
    }

    /// The folder the session works in.
    #[must_use]
    pub fn cwd(&self) -> &Path {
        &self.cwd
    }

    /// The current model, `<provider file>/<model id>`.
    #[must_use]
    pub fn model(&self) -> &str {
        &self.model
    }

    /// The preamble frozen at `session/new`.
    #[must_use]
    pub fn preamble(&self) -> &str {
        &self.preamble
    }

    /// The conversation so far.
    #[must_use]
    pub fn items(&self) -> &[Item] {
        &self.items
    }

    /// Logs an item, then adds it to the conversation.
    ///
    /// # Errors
    ///
    /// The log cannot be written.
    pub fn push(&mut self, item: Item) -> Result<(), StoreError> {
        let line = Line::Item { item };
        self.append(&line)?;
        if let Line::Item { item } = line {
            self.items.push(item);
        }
        Ok(())
    }

    pub(crate) fn set_model(&mut self, model: String) -> Result<(), StoreError> {
        self.append(&Line::Model {
            model: model.clone(),
        })?;
        self.model = model;
        Ok(())
    }

    fn append(&mut self, line: &Line) -> Result<(), StoreError> {
        let mut bytes = serde_json::to_vec(line).map_err(io::Error::other)?;
        bytes.push(b'\n');
        self.log.write_all(&bytes)?;
        self.log.flush()?;
        Ok(())
    }
}
