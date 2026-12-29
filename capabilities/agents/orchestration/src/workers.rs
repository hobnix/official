//! The workers of the workshop: one per parallel slot, each with a random name and look that stay until a person changes them.
//! A worker is only a face for a slot: what it does comes from the record of its task, and an idle one does nothing.

use std::io::Read as _;

use rusqlite::{OptionalExtension as _, params};

use crate::store::{Error, Store};

const NAMES: [&str; 25] = [
    "Ada", "Bruno", "Cleo", "Dario", "Elin", "Femi", "Greta", "Hugo", "Ines", "Juno", "Kaspar",
    "Lio", "Mira", "Nils", "Oona", "Pax", "Quin", "Rosa", "Sven", "Tilda", "Uri", "Vera", "Wim",
    "Yara", "Zeno",
];
/// A name a person gives: letters, spaces and hyphens.
const MAX_NAME: usize = 20;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Worker {
    pub id: i64,
    pub name: String,
    /// A number a page draws the face from.
    pub look: u32,
    /// The task that holds a slot with this worker.
    pub task: Option<i64>,
}

fn random() -> Result<u32, Error> {
    let mut bytes = [0; 4];
    std::fs::File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    Ok(u32::from_le_bytes(bytes))
}

/// The states that hold a slot, as the store writes them.
const BUSY: &str = "('claimed', 'preparing', 'running')";

impl Store {
    fn hire(&self) -> Result<i64, Error> {
        let taken: Vec<String> = self.workers()?.into_iter().map(|w| w.name).collect();
        let free: Vec<&str> = NAMES
            .iter()
            .copied()
            .filter(|n| !taken.iter().any(|t| t == n))
            .collect();
        let pool: &[&str] = if free.is_empty() { &NAMES } else { &free };
        let name = pool
            .get(random()? as usize % pool.len())
            .copied()
            .unwrap_or("Ada");
        self.db.execute(
            "INSERT INTO worker (name, look) VALUES (?1, ?2)",
            params![name, random()?],
        )?;
        Ok(self.db.last_insert_rowid())
    }

    /// At least `count` workers exist.
    pub(crate) fn ensure_workers(&self, count: u32) -> Result<(), Error> {
        while self.workers()?.len() < count as usize {
            self.hire()?;
        }
        Ok(())
    }

    pub fn workers(&self) -> Result<Vec<Worker>, Error> {
        let mut q = self.db.prepare(&format!(
            "SELECT w.id, w.name, w.look, (SELECT MIN(t.id) FROM task t WHERE t.worker = w.id AND t.state IN {BUSY})
             FROM worker w ORDER BY w.id"
        ))?;
        let found = q
            .query_map([], |r| {
                Ok(Worker {
                    id: r.get(0)?,
                    name: r.get(1)?,
                    look: r.get(2)?,
                    task: r.get(3)?,
                })
            })?
            .collect::<Result<_, _>>()?;
        Ok(found)
    }

    /// A task that takes a slot keeps its worker, unless another task has it by now.
    pub(crate) fn seat(&self, task: i64) -> Result<(), Error> {
        let own: Option<i64> =
            self.db
                .query_row("SELECT worker FROM task WHERE id = ?1", [task], |r| {
                    r.get(0)
                })?;
        let free = |w: &Worker| w.task.is_none_or(|t| t == task);
        let workers = self.workers()?;
        let worker = match workers.iter().find(|w| Some(w.id) == own && free(w)) {
            Some(w) => w.id,
            None => match workers.iter().find(|w| free(w)) {
                Some(w) => w.id,
                None => self.hire()?,
            },
        };
        self.db.execute(
            "UPDATE task SET worker = ?2 WHERE id = ?1",
            params![task, worker],
        )?;
        Ok(())
    }

    /// False when there is no such worker or the words are not a name.
    pub fn rename_worker(&self, worker: i64, name: &str) -> Result<bool, Error> {
        let name = name.trim();
        let plain = !name.is_empty()
            && name.chars().count() <= MAX_NAME
            && name
                .chars()
                .all(|c| c.is_alphabetic() || c == ' ' || c == '-');
        if !plain {
            return Ok(false);
        }
        let changed = self.db.execute(
            "UPDATE worker SET name = ?2 WHERE id = ?1",
            params![worker, name],
        )?;
        Ok(changed == 1)
    }

    /// The name of the worker of a task, if it ever had one.
    pub fn worker_of(&self, task: i64) -> Result<Option<String>, Error> {
        Ok(self
            .db
            .query_row(
                "SELECT w.name FROM task t JOIN worker w ON w.id = t.worker WHERE t.id = ?1",
                [task],
                |r| r.get(0),
            )
            .optional()?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn workers_get_names_that_differ_and_can_be_renamed() {
        let dir = std::env::temp_dir().join(format!("agents-workers-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("folder");
        let store = Store::open(&dir.join("a.db")).expect("store");
        store.ensure_workers(3).expect("hire");
        store.ensure_workers(2).expect("no more");
        let workers = store.workers().expect("read");
        assert_eq!(workers.len(), 3);
        assert!(workers[0].name != workers[1].name && workers[1].name != workers[2].name);
        assert!(
            store
                .rename_worker(workers[0].id, "  Anna-Maria ")
                .expect("rename")
        );
        assert!(!store.rename_worker(workers[0].id, "<b>").expect("refused"));
        assert!(!store.rename_worker(99, "Bo").expect("nobody"));
        assert_eq!(store.workers().expect("read")[0].name, "Anna-Maria");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
