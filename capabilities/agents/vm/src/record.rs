//! What the server itself knows about a session, one file each: a tick is a process of its own, and nothing the VM says is
//! taken as proof that something was started or delivered.

use std::path::{Path, PathBuf};

use agents_runtime::Error;
use serde_json::{Value, json};

#[derive(Debug, Clone, Default)]
pub(crate) struct Record {
    pub vm: String,
    pub branch: String,
    pub base: String,
    pub launched: bool,
    /// Where the output of the current turn starts in the event file.
    pub turn_start: u64,
    pub delivered: Vec<String>,
    /// Turns in a row that ended in an error, without a question or work.
    pub failures: u32,
}

/// An id that the orchestrator made: it becomes a file name and an argument.
pub(crate) fn plain(name: &str) -> Result<&str, Error> {
    let ok = !name.is_empty()
        && !name.starts_with('-')
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-');
    if ok {
        Ok(name)
    } else {
        Err(Error::Other("not a session or VM name".into()))
    }
}

fn file(dir: &Path, session: &str) -> Result<PathBuf, Error> {
    Ok(dir.join(format!("{}.json", plain(session)?)))
}

impl Record {
    pub fn load(dir: &Path, session: &str) -> Result<Option<Self>, Error> {
        let data = match std::fs::read(file(dir, session)?) {
            Ok(data) => data,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(Error::Other(format!("session record: {e}"))),
        };
        let v: Value = serde_json::from_slice(&data)
            .map_err(|e| Error::Other(format!("session record: {e}")))?;
        let text = |key: &str| v[key].as_str().unwrap_or_default().to_string();
        Ok(Some(Self {
            vm: text("vm"),
            branch: text("branch"),
            base: text("base"),
            launched: v["launched"].as_bool().unwrap_or(false),
            turn_start: v["turn_start"].as_u64().unwrap_or(0),
            delivered: v["delivered"]
                .as_array()
                .map(|a| {
                    a.iter()
                        .filter_map(|s| s.as_str().map(str::to_string))
                        .collect()
                })
                .unwrap_or_default(),
            failures: v["failures"]
                .as_u64()
                .and_then(|n| n.try_into().ok())
                .unwrap_or(0),
        }))
    }

    /// Written beside and moved over, so a crash leaves the old one.
    pub fn save(&self, dir: &Path, session: &str) -> Result<(), Error> {
        let path = file(dir, session)?;
        let new = path.with_extension("new");
        let v = json!({
            "vm": self.vm, "branch": self.branch, "base": self.base, "launched": self.launched,
            "turn_start": self.turn_start, "delivered": self.delivered, "failures": self.failures,
        });
        std::fs::write(&new, v.to_string())
            .and_then(|()| std::fs::rename(&new, &path))
            .map_err(|e| Error::Other(format!("session record: {e}")))
    }
}
