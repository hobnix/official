//! The tick against the two fakes: the path of a task, what happens when something fails, and restarts.

use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};

use agents_forge::fake::FakeForge;
use agents_forge::{Answer, IssueId, Push, Work};
use agents_runtime::fake::FakeRuntime;
use agents_runtime::{Event, Status};

use super::*;
use crate::store::NeedsPerson;

/// A folder of its own, removed at the end of the test.
pub(crate) struct Dir(pub PathBuf);

impl Dir {
    pub fn new() -> Self {
        static N: AtomicUsize = AtomicUsize::new(0);
        let path = std::env::temp_dir().join(format!(
            "agents-test-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).expect("test folder");
        Self(path)
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct World {
    dir: Dir,
    store: Store,
    runtime: FakeRuntime,
    forge: FakeForge,
    now: i64,
}

impl World {
    fn new() -> Self {
        let dir = Dir::new();
        let store = Store::open(&dir.0.join("state.db")).expect("open");
        Self {
            dir,
            store,
            runtime: FakeRuntime::default(),
            forge: FakeForge::default(),
            now: 1000,
        }
    }

    fn tick(&mut self) -> TickReport {
        self.now += 120;
        tick(
            &mut self.store,
            &mut self.runtime,
            &mut self.forge,
            &Settings::default(),
            self.now,
        )
        .expect("tick")
    }

    /// The store as a new process sees it.
    fn restart(&mut self) {
        self.store = Store::open(&self.dir.0.join("state.db")).expect("open");
    }

    fn state(&self, task: i64) -> TaskState {
        self.store.task(task).expect("there").state
    }

    /// One issue, ticked until its session runs.
    fn running(&mut self) -> (IssueId, i64) {
        let issue = self.forge.add(1, "Do a thing", "please");
        self.tick();
        self.tick();
        let task = self.store.tasks().expect("read")[0].id;
        assert_eq!(self.state(task), TaskState::Running);
        (issue, task)
    }

    fn scope(&mut self, id: &IssueId, path: &str) {
        self.forge.issues.get_mut(id).expect("there").scope = vec![path.into()];
    }

    fn settings(&mut self, settings: &Settings) {
        self.now += 120;
        tick(
            &mut self.store,
            &mut self.runtime,
            &mut self.forge,
            settings,
            self.now,
        )
        .expect("tick");
    }

    fn work(&mut self, task: i64, id: &str) {
        let pr = self.store.task(task).expect("there").pr.expect("opened");
        self.forge.prs.get_mut(&pr).expect("there").1 = PrState::Open {
            work: Some(Work {
                id: id.into(),
                text: format!("check {id} failed"),
            }),
        };
    }

    /// What a person is asked to look at; the progress of a task is `progress`.
    fn notices(&self) -> Vec<String> {
        self.kinds(false)
    }

    fn progress(&self) -> Vec<String> {
        self.kinds(true)
    }

    fn kinds(&self, progress: bool) -> Vec<String> {
        self.store
            .notices()
            .expect("read")
            .into_iter()
            .map(|n| n.kind)
            .filter(|k| {
                ["task-claimed", "task-started", "task-done"].contains(&k.as_str()) == progress
            })
            .collect()
    }

    fn finished(&mut self) {
        self.runtime.set_status(Status::Finished {
            bundle: "/b".into(),
            title: "feat: the thing".into(),
            body: "done".into(),
        });
    }
}

#[test]
fn a_task_goes_from_the_issue_to_a_merged_pull_request() {
    let mut w = World::new();
    let (issue, task) = w.running();
    let session = w.runtime.session_of("agent-t1").expect("started");
    assert!(session.prompt.contains("please") && session.prompt.contains("agent/1-do-a-thing"));
    w.finished();
    w.tick();
    assert_eq!(w.state(task), TaskState::PrOpen);
    assert_eq!(
        w.store.overview().expect("read").needs_person,
        vec![NeedsPerson::Review(task)]
    );
    // the merge closes the issue: that is `done`, not a withdrawn issue
    let pr = w.store.task(task).expect("there").pr.expect("opened");
    w.forge.prs.get_mut(&pr).expect("there").1 = PrState::Merged;
    w.forge.withdrawn.insert(issue.clone());
    w.tick();
    assert_eq!(w.state(task), TaskState::Done);
    assert_eq!(w.forge.labels[&issue], Label::Done);
    assert!(
        w.runtime.vms.is_empty(),
        "the VM of a finished task is removed"
    );
    assert_eq!(w.progress(), ["task-claimed", "task-started", "task-done"]);
}

#[test]
fn a_task_that_waits_for_an_answer_does_not_stop_the_queue() {
    let mut w = World::new();
    let (_, task) = w.running();
    w.runtime.set_status(Status::Asked {
        text: "Which one?".into(),
        options: Vec::new(),
    });
    w.tick();
    assert_eq!(w.state(task), TaskState::WaitingInput);
    // neither has a declared scope
    w.forge.add(2, "t", "b");
    w.tick();
    w.tick();
    assert_eq!(w.forge.claims.len(), 2);
}

#[test]
fn a_question_waits_without_a_slot_and_its_answer_is_delivered_once() {
    let mut w = World::new();
    let (issue, task) = w.running();
    w.runtime.set_status(Status::Asked {
        text: "Which one?".into(),
        options: vec!["a".into(), "b".into()],
    });
    w.tick();
    w.restart();
    w.tick();
    assert_eq!(w.state(task), TaskState::WaitingInput);
    assert_eq!(w.forge.comments.len(), 1, "asked once");
    assert_eq!(w.forge.labels[&issue], Label::Blocked);
    assert!(!w.state(task).holds_slot());
    w.forge.answers.insert(
        "q-1-1".into(),
        Answer {
            text: "2".into(),
            user_id: 5,
        },
    );
    w.tick();
    w.tick();
    assert_eq!(w.state(task), TaskState::Running);
    let session = w.runtime.session_of("agent-t1").expect("there");
    assert_eq!(session.messages.len(), 1);
    assert_eq!(session.messages[0].text, "2");
    assert!(w.forge.answered.contains(&1));
}

#[test]
fn no_more_tasks_run_than_there_are_slots() {
    let mut w = World::new();
    for n in 1..=4 {
        let id = w.forge.add(n, "t", "b");
        w.scope(&id, &format!("dir{n}"));
    }
    for _ in 0..4 {
        w.tick();
    }
    let running = |w: &World| {
        w.store
            .tasks()
            .expect("read")
            .iter()
            .filter(|t| t.state == TaskState::Running)
            .count()
    };
    assert_eq!(running(&w), 2);
    assert_eq!(w.runtime.starts, 2);
}

#[test]
fn a_restart_at_any_step_makes_no_second_session_or_claim() {
    let mut w = World::new();
    w.forge.add(1, "t", "b");
    for _ in 0..6 {
        w.restart();
        w.tick();
    }
    assert_eq!(w.runtime.starts, 1);
    assert_eq!(w.forge.claims.len(), 1);
    assert_eq!(w.store.tasks().expect("read").len(), 1);
}

#[test]
fn a_gone_process_is_resumed_and_a_lost_session_replaced_a_limited_number_of_times() {
    let mut w = World::new();
    let (_, task) = w.running();
    w.runtime.set_status(Status::Stopped);
    w.tick();
    assert_eq!((w.runtime.starts, w.runtime.resumes), (1, 1));
    for _ in 0..3 {
        w.runtime.sessions.clear();
        w.tick();
    }
    assert_eq!(w.runtime.starts, 3);
    assert_eq!(w.state(task), TaskState::Failed);
}

#[test]
fn a_usage_limit_waits_for_its_time() {
    let mut w = World::new();
    w.forge.add(1, "t", "b");
    w.runtime.fail_next = Some(RuntimeError::Limit {
        reset_at: Some(10_000),
    });
    w.tick();
    w.tick();
    let task = 1;
    assert_eq!(w.state(task), TaskState::WaitingLimit);
    w.tick();
    assert_eq!(w.state(task), TaskState::WaitingLimit);
    w.now = 10_000;
    w.tick();
    w.tick();
    // nothing was started before the limit: the resume finds no session and starts one
    assert_eq!(w.state(task), TaskState::Running);
    assert_eq!(w.runtime.starts, 1);
}

#[test]
fn a_run_of_the_timer_checks_the_sign_in_only_when_a_task_needs_it() {
    let by_timer = Settings {
        eager: false,
        ..Settings::default()
    };
    let mut w = World::new();
    // nothing to do: nothing boots
    w.settings(&by_timer);
    assert_eq!(w.store.checked_at().expect("read"), None);
    // a task needs it; a check that failed is not made again at the next run
    w.runtime.not_ready = Some(RuntimeError::Auth);
    w.forge.add(1, "t", "b");
    w.settings(&by_timer);
    let first = w.store.checked_at().expect("read").expect("checked");
    w.settings(&by_timer);
    assert_eq!(w.store.checked_at().expect("read"), Some(first));
    let task = w.store.tasks().expect("read")[0].id;
    assert_eq!(w.state(task), TaskState::Queued);
    // later it is, and the task is taken
    w.runtime.not_ready = None;
    w.now += by_timer.retry_after;
    w.settings(&by_timer);
    w.settings(&by_timer);
    assert_eq!(w.state(task), TaskState::Running);
    // a running task has it looked at again only after a while
    let at = w.store.checked_at().expect("read");
    w.settings(&by_timer);
    assert_eq!(w.store.checked_at().expect("read"), at);
    w.now += by_timer.check_every;
    w.settings(&by_timer);
    assert_ne!(w.store.checked_at().expect("read"), at);
}

#[test]
fn nothing_is_claimed_without_the_sign_in_and_a_running_task_pauses_until_it_is_back() {
    let mut w = World::new();
    let (_, task) = w.running();
    w.runtime.not_ready = Some(RuntimeError::Auth);
    w.runtime.fail_status = Some(RuntimeError::Auth);
    w.forge.add(2, "t", "b");
    w.tick();
    assert_eq!(w.state(task), TaskState::Paused);
    assert_eq!(w.store.tasks().expect("read").len(), 1);
    assert_eq!(
        w.store.overview().expect("read").needs_person,
        vec![NeedsPerson::SignIn]
    );
    w.runtime.not_ready = None;
    w.tick();
    w.tick();
    assert_eq!(w.state(task), TaskState::Running);
}

#[test]
fn what_a_person_asks_for_is_done_by_the_next_tick() {
    let mut w = World::new();
    let (_, task) = w.running();
    w.store.request(task, Wanted::Pause, w.now).expect("ask");
    assert_eq!(w.state(task), TaskState::Running);
    w.tick();
    w.tick();
    assert_eq!(
        w.state(task),
        TaskState::Paused,
        "a person's pause does not end by itself"
    );
    w.store.request(task, Wanted::Resume, w.now).expect("ask");
    w.tick();
    w.tick();
    assert_eq!(w.state(task), TaskState::Running);
    w.store.request(task, Wanted::Cancel, w.now).expect("ask");
    w.tick();
    assert_eq!(w.state(task), TaskState::Cancelled);
    assert!(w.runtime.vms.is_empty());
    w.tick();
    assert_eq!(
        w.store.tasks().expect("read").len(),
        1,
        "the same mark is not taken again"
    );
}

#[test]
fn a_changed_text_cancels_the_task() {
    let mut w = World::new();
    let (issue, task) = w.running();
    w.forge.issues.get_mut(&issue).expect("there").body = "something else".into();
    w.tick();
    assert_eq!(w.state(task), TaskState::Cancelled);
}

#[test]
fn a_forge_that_fails_is_tried_again_and_reported_once() {
    let mut w = World::new();
    let (issue, task) = w.running();
    w.finished();
    w.forge.broken = true;
    assert!(!w.tick().errors.is_empty());
    w.tick();
    assert_eq!(w.state(task), TaskState::Running);
    let errors = w
        .store
        .history(task)
        .expect("read")
        .iter()
        .filter(|(k, _)| k == "error")
        .count();
    assert_eq!(errors, 1);
    w.forge.broken = false;
    w.tick();
    assert_eq!(w.state(task), TaskState::PrOpen);
    assert_eq!(w.forge.labels[&issue], Label::Review);
}

#[test]
fn the_overview_shows_what_runs_and_only_the_allowed_words() {
    let mut w = World::new();
    let (_, task) = w.running();
    for s in w.runtime.sessions.values_mut() {
        s.events.push(Event {
            activity: Activity::Testing,
            subagent: Some("rm -rf /".into()),
        });
    }
    w.tick();
    let view = w.store.overview().expect("read");
    assert_eq!(view.kind, "managed");
    assert_eq!(view.as_of, Some(w.now));
    assert_eq!(
        (
            view.tasks[0].activity.as_str(),
            view.tasks[0].subagent.as_str()
        ),
        ("testing", "-")
    );
    w.finished();
    w.tick();
    let view = w.store.overview().expect("read");
    assert_eq!(view.tasks[0].task, task);
    assert_eq!(
        view.tasks[0].activity, "-",
        "nothing is shown for a session that does not run"
    );
}

#[test]
fn a_vm_without_a_task_is_stopped_and_kept() {
    let mut w = World::new();
    w.runtime.vms.insert("agent-t99".into());
    let report = w.tick();
    assert_eq!(w.runtime.stopped_vms, vec!["agent-t99"]);
    assert!(w.runtime.vms.contains("agent-t99"));
    assert!(report.errors[0].contains("agent-t99"));
}

#[test]
fn one_tick_at_a_time() {
    let mut w = World::new();
    let held = lock(&w.store).expect("lock").expect("free");
    assert!(w.tick().busy);
    drop(held);
    assert!(!w.tick().busy);
}

#[test]
fn limits_at_start_are_not_lost_sessions() {
    let mut w = World::new();
    w.forge.add(1, "t", "b");
    w.tick();
    for _ in 0..5 {
        w.runtime.fail_next = Some(RuntimeError::Limit { reset_at: None });
        w.tick();
        assert_eq!(w.state(1), TaskState::WaitingLimit);
        w.now += 3600;
        w.tick();
    }
    w.tick();
    assert_eq!(w.state(1), TaskState::Running);
    assert_eq!(w.runtime.starts, 1);
}

#[test]
fn an_answer_no_session_got_goes_to_the_new_one_and_to_no_later_question() {
    let mut w = World::new();
    let (_, task) = w.running();
    let asked = |text: &str| Status::Asked {
        text: text.into(),
        options: Vec::new(),
    };
    w.runtime.set_status(asked("First?"));
    w.tick();
    w.forge.answers.insert(
        "q-1-1".into(),
        Answer {
            text: "yes".into(),
            user_id: 5,
        },
    );
    w.tick();
    w.runtime.sessions.clear();
    w.tick();
    let session = w.runtime.session_of("agent-t1").expect("a new one");
    assert!(session.prompt.contains("First?") && session.prompt.contains("Answer: yes"));
    w.runtime.set_status(asked("Second?"));
    w.tick();
    w.tick();
    assert_eq!(
        w.state(task),
        TaskState::WaitingInput,
        "the first answer is not one for the second question"
    );
    assert_eq!(w.forge.comments.len(), 2);
}

#[test]
fn a_retry_counts_lost_sessions_anew() {
    let mut w = World::new();
    let (_, task) = w.running();
    for _ in 0..3 {
        w.runtime.sessions.clear();
        w.tick();
    }
    assert_eq!(w.state(task), TaskState::Failed);
    w.store.request(task, Wanted::Retry, w.now).expect("ask");
    for _ in 0..4 {
        w.tick();
    }
    assert_eq!(w.state(task), TaskState::Running);
    w.runtime.sessions.clear();
    w.tick();
    assert_eq!(w.state(task), TaskState::Running);
}

#[test]
fn a_running_task_pauses_when_the_sign_in_is_gone() {
    let mut w = World::new();
    let (_, task) = w.running();
    w.runtime.not_ready = Some(RuntimeError::Auth);
    w.tick();
    assert_eq!(w.state(task), TaskState::Paused);
}

#[test]
fn a_closed_issue_cancels_a_failed_task_too() {
    let mut w = World::new();
    let (issue, task) = w.running();
    w.store
        .transition(task, TaskState::Failed, w.now, "")
        .expect("fail");
    w.forge.withdrawn.insert(issue);
    w.tick();
    assert_eq!(w.state(task), TaskState::Cancelled);
}

/// The merge lands between the two questions of one tick.
struct MergesLate(FakeForge);

impl Forge for MergesLate {
    fn ready(&mut self) -> Result<(), agents_forge::Error> {
        self.0.ready()
    }
    fn eligible_issues(&mut self) -> Result<Vec<agents_forge::Issue>, agents_forge::Error> {
        self.0.eligible_issues()
    }
    fn issue(&mut self, id: &IssueId) -> Result<IssueState, agents_forge::Error> {
        for pr in self.0.prs.values_mut() {
            pr.1 = PrState::Merged;
        }
        self.0.withdrawn.insert(id.clone());
        self.0.issue(id)
    }
    fn claim(&mut self, id: &IssueId, task: i64) -> Result<(), agents_forge::Error> {
        self.0.claim(id, task)
    }
    fn set_state_label(&mut self, id: &IssueId, label: Label) -> Result<(), agents_forge::Error> {
        self.0.set_state_label(id, label)
    }
    fn post_question(&mut self, id: &IssueId, q: &Question) -> Result<u64, agents_forge::Error> {
        self.0.post_question(id, q)
    }
    fn answer(
        &mut self,
        id: &IssueId,
        q: &str,
        c: u64,
    ) -> Result<Option<Answer>, agents_forge::Error> {
        self.0.answer(id, q, c)
    }
    fn mark_answered(&mut self, id: &IssueId, c: u64) -> Result<(), agents_forge::Error> {
        self.0.mark_answered(id, c)
    }
    fn source(&mut self, id: &IssueId) -> Result<agents_forge::Source, agents_forge::Error> {
        self.0.source(id)
    }
    fn push_bundle(
        &mut self,
        id: &IssueId,
        b: &str,
        base: &str,
        p: &str,
        r: Option<&str>,
    ) -> Result<Push, agents_forge::Error> {
        self.0.push_bundle(id, b, base, p, r)
    }
    fn open_pr(&mut self, id: &IssueId, pr: &PullRequest) -> Result<u64, agents_forge::Error> {
        self.0.open_pr(id, pr)
    }
    fn pr_state(&mut self, id: &IssueId, pr: u64) -> Result<PrState, agents_forge::Error> {
        self.0.pr_state(id, pr)
    }
}

#[test]
fn a_merge_during_a_tick_is_done_not_cancelled() {
    let mut w = World::new();
    let (_, task) = w.running();
    w.finished();
    w.tick();
    let mut forge = MergesLate(std::mem::take(&mut w.forge));
    tick(
        &mut w.store,
        &mut w.runtime,
        &mut forge,
        &Settings::default(),
        w.now + 120,
    )
    .expect("tick");
    assert_eq!(w.state(task), TaskState::Done);
}

#[test]
fn priority_then_vacation_then_age_decide_who_goes_first() {
    let mut w = World::new();
    for n in 1..=4 {
        w.forge.add(n, "t", "b");
    }
    let set = |w: &mut World, n: u64, priority: i64, vacation: bool| {
        let issue = w
            .forge
            .issues
            .values_mut()
            .find(|i| i.id.number == n)
            .expect("there");
        (issue.priority, issue.vacation) = (priority, vacation);
    };
    set(&mut w, 3, 1, false);
    set(&mut w, 4, 0, true);
    w.tick();
    w.tick();
    // no scope is declared, so one working task at a time: the one with the priority
    assert_eq!(w.runtime.starts, 1);
    let taken: Vec<u64> = w.forge.claims.keys().map(|i| i.number).collect();
    assert_eq!(taken, vec![3]);
    w.finished();
    w.tick();
    let task = w
        .store
        .tasks()
        .expect("read")
        .into_iter()
        .find(|t| t.issue.number == 3)
        .expect("there");
    w.forge
        .prs
        .values_mut()
        .for_each(|pr| pr.1 = PrState::Merged);
    w.tick();
    w.tick();
    assert_eq!(w.state(task.id), TaskState::Done);
    let taken: Vec<u64> = w.forge.claims.keys().map(|i| i.number).collect();
    assert_eq!(taken, vec![3, 4]);
}

#[test]
fn an_open_pull_request_holds_back_work_on_the_same_paths_only() {
    let mut w = World::new();
    let (first, task) = w.running();
    w.scope(&first, "rust");
    // the running task was taken with no scope: it overlaps everything while it works
    let second = w.forge.add(2, "t", "b");
    w.scope(&second, "web");
    w.tick();
    assert_eq!(w.forge.claims.len(), 1);
    w.store
        .db
        .execute("UPDATE task SET scope = 'rust' WHERE id = ?1", [task])
        .expect("set");
    w.finished();
    w.tick();
    w.tick();
    assert_eq!(
        w.forge.claims.len(),
        2,
        "other paths go on beside an open pull request"
    );
}

#[test]
fn a_task_waits_while_a_dependency_is_open() {
    let mut w = World::new();
    let id = w.forge.add(2, "t", "b");
    w.forge.issues.get_mut(&id).expect("there").dependencies = vec![1];
    w.forge.open.insert(1);
    w.tick();
    w.tick();
    assert_eq!(w.state(1), TaskState::Queued);
    w.forge.open.clear();
    w.tick();
    w.tick();
    assert_eq!(w.state(1), TaskState::Running);
}

#[test]
fn a_session_that_changes_nothing_is_asked_once() {
    let mut w = World::new();
    let (_, task) = w.running();
    let settings = Settings {
        check_in: 200,
        ..Settings::default()
    };
    for _ in 0..3 {
        w.settings(&settings);
    }
    assert_eq!(w.state(task), TaskState::Paused);
    for _ in 0..2 {
        w.settings(&settings);
    }
    assert_eq!(w.state(task), TaskState::Running);
    let session = w.runtime.session_of("agent-t1").expect("the same one");
    assert_eq!(session.messages.len(), 1);
    assert!(session.messages[0].text.contains("progress summary"));
    for _ in 0..6 {
        w.settings(&settings);
    }
    assert_eq!(
        w.state(task),
        TaskState::Running,
        "asked once, then only the hard stop ends it"
    );
}

#[test]
fn a_session_whose_files_change_goes_on() {
    let mut w = World::new();
    let (_, task) = w.running();
    let settings = Settings {
        check_in: 200,
        ..Settings::default()
    };
    for n in 0..6 {
        for session in w.runtime.sessions.values_mut() {
            session.fingerprint = n.to_string();
        }
        w.settings(&settings);
    }
    assert_eq!(w.state(task), TaskState::Running);
}

#[test]
fn the_hard_stop_counts_active_time_only_and_a_retry_starts_anew() {
    let mut w = World::new();
    let (_, task) = w.running();
    let settings = Settings {
        hard_stop: 1000,
        ..Settings::default()
    };
    // a day without a tick counts as ten minutes
    w.now += 86_400;
    w.settings(&settings);
    assert_eq!(w.state(task), TaskState::Running);
    for _ in 0..4 {
        w.settings(&settings);
    }
    assert_eq!(w.state(task), TaskState::Failed);
    assert_eq!(w.notices(), vec!["task-failed"]);
    w.store.request(task, Wanted::Retry, w.now).expect("ask");
    for _ in 0..4 {
        w.settings(&settings);
    }
    assert_eq!(w.state(task), TaskState::Running);
}

#[test]
fn a_usage_limit_holds_every_task_until_the_reset() {
    let mut w = World::new();
    for n in 1..=3 {
        let id = w.forge.add(n, "t", "b");
        w.scope(&id, &format!("dir{n}"));
    }
    w.tick();
    w.tick();
    w.runtime.fail_status = Some(RuntimeError::Limit {
        reset_at: Some(50_000),
    });
    w.tick();
    let states = |w: &World| {
        w.store
            .tasks()
            .expect("read")
            .iter()
            .map(|t| t.state)
            .collect::<Vec<_>>()
    };
    assert_eq!(
        states(&w),
        [
            TaskState::WaitingLimit,
            TaskState::WaitingLimit,
            TaskState::Queued
        ]
    );
    w.tick();
    assert_eq!(
        states(&w)[2],
        TaskState::Queued,
        "nothing new is taken at the limit"
    );
    assert_eq!(w.notices(), vec!["waiting-limit"]);
    w.now = 50_000;
    w.tick();
    w.tick();
    assert_eq!(states(&w)[..2], [TaskState::Running, TaskState::Running]);
}

#[test]
fn ci_sends_a_task_back_twice_then_it_fails() {
    let mut w = World::new();
    let (_, task) = w.running();
    w.finished();
    w.tick();
    for (round, id) in [(1, "a"), (2, "b")] {
        w.work(task, id);
        w.tick();
        w.tick();
        assert_eq!(w.state(task), TaskState::Running, "round {round}");
        let session = w.runtime.session_of("agent-t1").expect("the same one");
        assert_eq!(session.messages.len(), round);
        assert!(session.messages[round - 1].text.contains(id));
        w.finished();
        w.tick();
        // the same failing head is not a new round
        w.tick();
        assert_eq!(w.state(task), TaskState::PrOpen);
    }
    w.work(task, "c");
    w.tick();
    assert_eq!(w.state(task), TaskState::Failed);
    assert_eq!(w.notices(), vec!["pr-opened", "task-failed"]);
    w.forge
        .prs
        .values_mut()
        .for_each(|pr| pr.1 = PrState::Merged);
    w.tick();
    assert_eq!(w.state(task), TaskState::Done, "a person finished it");
}

#[test]
fn a_question_is_told_about_once() {
    let mut w = World::new();
    w.running();
    w.runtime.set_status(Status::Asked {
        text: "?".into(),
        options: Vec::new(),
    });
    w.tick();
    w.restart();
    w.tick();
    assert_eq!(w.notices(), vec!["question-asked"]);
    for notice in w.store.notices().expect("read") {
        w.store.sent(notice.id).expect("mark");
    }
    assert!(w.notices().is_empty());
}

#[test]
fn held_paths_wait_for_a_release_of_exactly_that_head() {
    let mut w = World::new();
    let (_, task) = w.running();
    w.forge.refuses = Some(Push::Held {
        head: "abc".into(),
        paths: vec![".github/workflows/ci.yml".into()],
    });
    w.finished();
    w.tick();
    assert_eq!(w.state(task), TaskState::WaitingInput);
    assert!(w.forge.pushed.is_empty());
    assert!(w.forge.comments[&1].1.text.contains("ci.yml"));
    w.forge.answers.insert(
        "q-1-1".into(),
        Answer {
            text: "1".into(),
            user_id: 5,
        },
    );
    w.tick();
    w.tick();
    w.finished();
    w.tick();
    assert_eq!(w.state(task), TaskState::PrOpen);
    assert_eq!(w.forge.pushed.len(), 1);
}

#[test]
fn anything_but_the_release_sends_the_change_back() {
    let mut w = World::new();
    let (_, task) = w.running();
    w.forge.refuses = Some(Push::Held {
        head: "abc".into(),
        paths: vec!["CLAUDE.md".into()],
    });
    w.finished();
    w.tick();
    w.forge.answers.insert(
        "q-1-1".into(),
        Answer {
            text: "1 but not yet".into(),
            user_id: 5,
        },
    );
    w.tick();
    w.tick();
    let session = w.runtime.session_of("agent-t1").expect("there");
    assert!(session.messages[0].text.contains("not released"));
    w.finished();
    w.tick();
    assert_eq!(
        w.state(task),
        TaskState::WaitingInput,
        "asked again, nothing pushed"
    );
    assert!(w.forge.pushed.is_empty());
}

#[test]
fn a_refused_bundle_goes_back_to_the_session() {
    let mut w = World::new();
    let (_, task) = w.running();
    w.forge.refuses = Some(Push::Refused("a commit message names an AI tool".into()));
    w.finished();
    w.tick();
    w.tick();
    w.tick();
    assert_eq!(w.state(task), TaskState::Running);
    let session = w.runtime.session_of("agent-t1").expect("there");
    assert!(session.messages[0].text.contains("AI tool"));
}
