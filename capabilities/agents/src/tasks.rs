//! What a person sees and asks for (hobnix/core#1378): rows of the store, and requests that the next tick acts on.

use std::path::Path;

use agents_orchestration::{NeedsPerson, Overview, Store, Wanted};
use serde_json::{Value, json};

/// The state file (ADR 0052 A4); module.nix makes its folder.
pub const STORE: &str = "/var/lib/hs/agents/agents.db";

/// The store, if there is one: a read never creates it.
pub fn open(path: &Path) -> Result<Option<Store>, String> {
    if !path.exists() {
        return Ok(None);
    }
    Store::open(path).map(Some).map_err(|e| e.to_string())
}

fn needs(overview: &Overview, task: i64) -> &'static str {
    overview
        .needs_person
        .iter()
        .find_map(|n| match n {
            NeedsPerson::Answer(t) if *t == task => Some("answer"),
            NeedsPerson::Review(t) if *t == task => Some("review"),
            NeedsPerson::Failed(t) if *t == task => Some("failed"),
            _ => None,
        })
        .unwrap_or("-")
}

/// Key and value: how much there is, and what waits for a person.
pub fn status(store: Option<&Store>, version: &str) -> Result<Value, String> {
    let Some(store) = store else {
        return Ok(json!({ "state": "not-running", "tasks": 0, "waiting": 0, "version": version }));
    };
    let overview = store.overview().map_err(|e| e.to_string())?;
    let state = match overview.as_of {
        None => "not-running",
        Some(_) if overview.needs_person.contains(&NeedsPerson::SignIn) => "sign-in-needed",
        Some(_) => "on",
    };
    Ok(json!({
        "state": state,
        "tasks": overview.tasks.len(),
        "waiting": overview.needs_person.len(),
        "version": version,
    }))
}

/// One row per task that is not over: task, issue, title, state, worker, activity, since, what it needs.
pub fn tasks(store: Option<&Store>) -> Result<Value, String> {
    let Some(store) = store else {
        return Ok(json!([]));
    };
    let overview = store.overview().map_err(|e| e.to_string())?;
    let mut rows = Vec::new();
    for view in &overview.tasks {
        let task = store.task(view.task).map_err(|e| e.to_string())?;
        let worker = store.worker_of(view.task).map_err(|e| e.to_string())?;
        rows.push(json!([
            view.task,
            format!("{}#{}", view.issue.repository, view.issue.number),
            task.title,
            view.state.name(),
            worker,
            view.activity,
            view.state_since,
            needs(&overview, view.task),
        ]));
    }
    Ok(Value::Array(rows))
}

/// One row per worker: number, name, what it does, the face.
pub fn workers(store: Option<&Store>) -> Result<Value, String> {
    let Some(store) = store else {
        return Ok(json!([]));
    };
    let mut rows = Vec::new();
    for worker in store.workers().map_err(|e| e.to_string())? {
        let doing = match worker.task {
            Some(task) => format!(
                "working on {}",
                store.task(task).map_err(|e| e.to_string())?.title
            ),
            None => "idle".to_string(),
        };
        rows.push(json!([worker.id, worker.name, doing, worker.look]));
    }
    Ok(Value::Array(rows))
}

pub fn request(store: Option<&Store>, task: u32, wanted: Wanted, now: i64) -> Result<(), String> {
    let store = store.ok_or("there is no such task")?;
    store
        .request(i64::from(task), wanted, now)
        .map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn without_a_store_nothing_is_shown_and_none_is_made() {
        let path = Path::new("/nonexistent/agents.db");
        let store = open(path).expect("no store");
        assert!(store.is_none() && !path.exists());
        assert_eq!(status(None, "1").expect("status")["state"], "not-running");
        assert_eq!(tasks(None).expect("tasks"), json!([]));
        assert!(request(None, 1, Wanted::Cancel, 0).is_err());
    }

    #[test]
    fn a_store_that_never_ticked_shows_no_task_and_refuses_an_unknown_one() {
        let dir = std::env::temp_dir().join(format!("agents-tasks-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("folder");
        let path = dir.join("agents.db");
        Store::open(&path).expect("made");
        let store = open(&path).expect("open");
        assert_eq!(
            status(store.as_ref(), "1").expect("status")["state"],
            "not-running"
        );
        assert_eq!(tasks(store.as_ref()).expect("tasks"), json!([]));
        assert_eq!(workers(store.as_ref()).expect("workers"), json!([]));
        assert!(request(store.as_ref(), 7, Wanted::Pause, 0).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
