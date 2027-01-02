//! Which task goes next (ADR 0052 A8). Plain code on the records: no model decides.

use std::cmp::Reverse;

use crate::state::TaskState;
use crate::store::Task;

/// Waiting to resume first, then what already runs, then the queue: priority (higher first), `agent:vacation`, age, issue number.
pub(crate) fn order(tasks: &mut [Task]) {
    tasks.sort_by_key(|t| {
        let group = match t.state {
            TaskState::ResumePending => 0,
            TaskState::Queued => 2,
            _ => 1,
        };
        (
            group,
            Reverse(t.priority),
            Reverse(t.vacation),
            t.created_at,
            t.issue.number,
            t.id,
        )
    });
}

/// A queued task waits while its paths overlap those of a task of the same repository that was taken and is not over (a failed task
/// does not count). A task that only waits (for an answer, the usage limit, a pause or a merge) holds back declared paths alone: with
/// an unknown scope on either side it would stop the whole queue.
pub(crate) fn blocked(task: &Task, others: &[Task]) -> bool {
    others.iter().any(|o| {
        o.id != task.id
            && !matches!(o.state, TaskState::Queued | TaskState::Failed)
            && !o.state.is_final()
            && o.issue.forge == task.issue.forge
            && o.issue.repository == task.issue.repository
            && (!waits(o.state) || (declared(&task.scope) && declared(&o.scope)))
            && overlap(&task.scope, &o.scope)
    })
}

fn waits(state: TaskState) -> bool {
    matches!(
        state,
        TaskState::WaitingInput | TaskState::WaitingLimit | TaskState::Paused | TaskState::PrOpen
    )
}

/// Every entry is a plain path.
fn declared(scope: &[String]) -> bool {
    !scope.is_empty() && scope.iter().all(|entry| parts(entry).is_some())
}

/// The parts of a path; none when the entry means anything (a pattern, `..`, empty).
fn parts(entry: &str) -> Option<Vec<&str>> {
    let mut entry = entry.trim();
    while let Some(shorter) = ["/**", "/*", "/"]
        .iter()
        .find_map(|end| entry.strip_suffix(end))
    {
        entry = shorter;
    }
    let parts: Vec<&str> = entry
        .split('/')
        .filter(|p| !p.is_empty() && *p != ".")
        .collect();
    let unclear = |p: &&str| p.contains(['*', '?', '[']) || *p == "..";
    (!parts.is_empty() && !parts.iter().any(unclear)).then_some(parts)
}

/// A task with no declared scope overlaps everything (A8); so does an entry that is not a plain path.
fn overlap(a: &[String], b: &[String]) -> bool {
    if a.is_empty() || b.is_empty() {
        return true;
    }
    a.iter().any(|x| {
        b.iter().any(|y| match (parts(x), parts(y)) {
            (Some(x), Some(y)) => x.iter().zip(&y).all(|(x, y)| x == y),
            _ => true,
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scope(entries: &[&str]) -> Vec<String> {
        entries.iter().map(|e| (*e).to_string()).collect()
    }

    #[test]
    fn paths_overlap_when_one_is_inside_the_other() {
        for (a, b, shared) in [
            ("scripts", "scripts/dev/t", true),
            ("scripts/", "scripts", true),
            ("web/**", "web/src", true),
            ("web", "website", false),
            ("docs/a.md", "docs/b.md", false),
            ("docs/*.md", "rust", true),
            ("..", "rust", true),
        ] {
            assert_eq!(overlap(&scope(&[a]), &scope(&[b])), shared, "{a} {b}");
        }
        assert!(overlap(&scope(&[]), &scope(&["rust"])));
    }
}
