//! One tick (ADR 0052 A1): it looks at every task, takes at most one next step per task and returns. It never waits on a session.
//! Every step can run twice (A3): the store records the intent first, and the effect is found by its name before it is made.

use std::fs::{File, OpenOptions, TryLockError};
use std::os::unix::fs::OpenOptionsExt;

use agents_forge::{Forge, IssueState, Label, PrState, PullRequest, Question};
use agents_runtime::{Activity, Error as RuntimeError, Message, Runtime, Start, Status};

use crate::state::TaskState;
use crate::store::{Error, MAX_BODY, MAX_TITLE, Session, Store, Task, Wanted, text_hash};
use crate::text::{clip, subagent};

/// How long to wait after a usage limit that names no time (ADR 0053 R12).
const LIMIT_WAIT: i64 = 30 * 60;
/// A task whose sessions keep being lost fails instead of starting for ever.
const MAX_SESSIONS: u32 = 3;
const RUNTIME: &str = "claude-code";

#[derive(Debug, Clone)]
pub struct Settings {
    pub max_active: u32,
}

impl Default for Settings {
    fn default() -> Self {
        Self { max_active: 2 }
    }
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct TickReport {
    /// Another tick holds the lock: nothing was done.
    pub busy: bool,
    pub tasks: usize,
    /// What failed and will be tried again.
    pub errors: Vec<String>,
}

/// Why a step stopped. Only the store's own faults end the tick.
enum Stop {
    Store(Error),
    Runtime(RuntimeError),
    Try(String),
}

impl From<Error> for Stop {
    fn from(e: Error) -> Self {
        Self::Store(e)
    }
}

impl From<agents_forge::Error> for Stop {
    fn from(e: agents_forge::Error) -> Self {
        Self::Try(format!("forge: {e}"))
    }
}

impl From<RuntimeError> for Stop {
    fn from(e: RuntimeError) -> Self {
        Self::Runtime(e)
    }
}

/// The lock file beside the store; held until it is dropped.
fn lock(store: &Store) -> Result<Option<File>, Error> {
    let file = OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(store.path.with_extension("lock"))?;
    match file.try_lock() {
        Ok(()) => Ok(Some(file)),
        Err(TryLockError::WouldBlock) => Ok(None),
        Err(TryLockError::Error(e)) => Err(e.into()),
    }
}

struct Tick<'a> {
    store: &'a mut Store,
    runtime: &'a mut dyn Runtime,
    forge: &'a mut dyn Forge,
    settings: &'a Settings,
    now: i64,
    /// Both sides can be used: only then is anything claimed, started or resumed (A11).
    ready: bool,
    sign_in_needed: bool,
    report: TickReport,
}

pub fn tick(
    store: &mut Store,
    runtime: &mut dyn Runtime,
    forge: &mut dyn Forge,
    settings: &Settings,
    now: i64,
) -> Result<TickReport, Error> {
    let Some(_lock) = lock(store)? else {
        return Ok(TickReport {
            busy: true,
            ..TickReport::default()
        });
    };
    let mut tick = Tick {
        store,
        runtime,
        forge,
        settings,
        now,
        ready: false,
        sign_in_needed: false,
        report: TickReport::default(),
    };
    tick.run()?;
    tick.store.set_as_of(now)?;
    Ok(tick.report)
}

impl Tick<'_> {
    fn run(&mut self) -> Result<(), Error> {
        let runtime_ready = self.runtime.ready();
        self.sign_in_needed = runtime_ready == Err(RuntimeError::Auth);
        self.store.set_sign_in_needed(self.sign_in_needed)?;
        let forge_ready = self.forge.ready();
        self.ready = runtime_ready.is_ok() && forge_ready.is_ok();
        for problem in [
            runtime_ready.err().map(|e| format!("runtime: {e}")),
            forge_ready.err().map(|e| format!("forge: {e}")),
        ]
        .into_iter()
        .flatten()
        {
            self.fault(None, &problem)?;
        }
        if self.ready {
            self.discover()?;
        }
        let mut tasks = self.store.tasks()?;
        // a task that waited goes before a new one (A8); within each, the oldest first. The full order is #1377.
        tasks.sort_by_key(|t| t.state != TaskState::ResumePending);
        for task in tasks {
            if task.state.is_final() {
                continue;
            }
            self.report.tasks += 1;
            let id = task.id;
            match self.step(&task) {
                Ok(()) => {}
                Err(Stop::Store(e)) => return Err(e),
                Err(Stop::Runtime(e)) => self.fault(Some(id), &format!("runtime: {e}"))?,
                Err(Stop::Try(why)) => self.fault(Some(id), &why)?,
            }
        }
        self.labels()?;
        self.clean()?;
        self.strays()
    }

    fn fault(&mut self, task: Option<i64>, why: &str) -> Result<(), Error> {
        self.store.event_once(task, self.now, "error", why)?;
        self.report.errors.push(match task {
            Some(id) => format!("task {id}: {why}"),
            None => why.to_string(),
        });
        Ok(())
    }

    fn discover(&mut self) -> Result<(), Error> {
        match self.forge.eligible_issues() {
            Ok(issues) => {
                for issue in issues {
                    if issue.body.len() > MAX_BODY || issue.title.len() > MAX_TITLE {
                        let why = format!(
                            "issue {} is not taken: its text is too long",
                            issue.id.number
                        );
                        self.fault(None, &why)?;
                        continue;
                    }
                    self.store.queue(&issue, self.now)?;
                }
                Ok(())
            }
            Err(e) => self.fault(None, &format!("forge: {e}")),
        }
    }

    fn step(&mut self, task: &Task) -> Result<(), Stop> {
        if let Some(wanted) = self.store.take_wanted(task.id)?
            && self.wanted(task, wanted)?
        {
            return Ok(());
        }
        // the pull request is asked before the issue: a merge closes the issue, and that is `done`, not withdrawn
        if task.state == TaskState::PrOpen && self.pull_request(task)? {
            return Ok(());
        }
        if self.withdrawn(task)? {
            return Ok(());
        }
        match task.state {
            TaskState::Queued => self.queued(task),
            TaskState::Claimed => self.claimed(task),
            TaskState::Preparing => self.preparing(task),
            TaskState::Running => self.running(task),
            TaskState::WaitingInput => self.waiting_input(task),
            TaskState::WaitingLimit => self.waiting_limit(task),
            TaskState::Paused => self.paused(task),
            TaskState::ResumePending => self.resume_pending(task),
            TaskState::PrOpen | TaskState::Done | TaskState::Failed | TaskState::Cancelled => {
                Ok(())
            }
        }
    }

    /// Acts on what a person asked for. True when that was this tick's step. A request that does not fit the state is dropped.
    fn wanted(&mut self, task: &Task, wanted: Wanted) -> Result<bool, Stop> {
        let done = match (wanted, task.state) {
            (Wanted::Cancel, _) => {
                self.stop_session(task)?;
                self.store.transition(
                    task.id,
                    TaskState::Cancelled,
                    self.now,
                    "cancelled by a person",
                )?;
                true
            }
            (Wanted::Pause, TaskState::Running) => {
                self.stop_session(task)?;
                self.store.transition(
                    task.id,
                    TaskState::Paused,
                    self.now,
                    "paused by a person",
                )?;
                self.store.set_paused_for(task.id, "person")?;
                true
            }
            (Wanted::Resume, TaskState::Paused) => {
                self.store
                    .transition(task.id, TaskState::ResumePending, self.now, "")?;
                true
            }
            (Wanted::Retry, TaskState::Failed) => {
                if let Some(session) = self.store.session(task.id)? {
                    self.store.end_session(session.id)?;
                }
                self.store.forget_lost_sessions(task.id)?;
                self.store.transition(
                    task.id,
                    TaskState::Queued,
                    self.now,
                    "retried by a person",
                )?;
                true
            }
            // a pause asked before the session runs is kept for the tick that finds it running
            (
                Wanted::Pause,
                TaskState::Claimed | TaskState::Preparing | TaskState::ResumePending,
            ) => return Ok(false),
            _ => false,
        };
        self.store.clear_wanted(task.id)?;
        Ok(done)
    }

    fn stop_session(&mut self, task: &Task) -> Result<(), Stop> {
        if let Some(session) = self.store.session(task.id)? {
            self.runtime.stop(&session.runtime_id)?;
        }
        Ok(())
    }

    /// G4: a removed mark or a closed issue cancels, and so does a text that changed after it was taken.
    fn withdrawn(&mut self, task: &Task) -> Result<bool, Stop> {
        let why = match self.forge.issue(&task.issue)? {
            IssueState::Ready { title, body } if text_hash(&title, &body) == task.text_hash => {
                return Ok(false);
            }
            IssueState::Ready { .. } => "the text of the issue changed",
            IssueState::Withdrawn => "the issue was closed or is not marked any more",
        };
        // a merge closes the issue: if it happened since the pull request was asked, the task is done
        if task.state == TaskState::PrOpen && self.pull_request(task)? {
            return Ok(true);
        }
        self.stop_session(task)?;
        self.store
            .transition(task.id, TaskState::Cancelled, self.now, why)?;
        Ok(true)
    }

    fn pull_request(&mut self, task: &Task) -> Result<bool, Stop> {
        let Some(pr) = task.pr else {
            return Ok(false);
        };
        match self.forge.pr_state(&task.issue, pr)? {
            PrState::Open => Ok(false),
            PrState::Merged => {
                self.store
                    .transition(task.id, TaskState::Done, self.now, "merged by a person")?;
                Ok(true)
            }
            PrState::Closed => {
                self.store.transition(
                    task.id,
                    TaskState::Cancelled,
                    self.now,
                    "closed without a merge",
                )?;
                Ok(true)
            }
        }
    }

    fn queued(&mut self, task: &Task) -> Result<(), Stop> {
        if self.ready
            && self
                .store
                .claim(task.id, self.settings.max_active, self.now)?
        {
            let claimed = self.store.task(task.id)?;
            self.claimed(&claimed)?;
        }
        Ok(())
    }

    fn claimed(&mut self, task: &Task) -> Result<(), Stop> {
        if !self.ready {
            return Ok(());
        }
        self.forge.claim(&task.issue, task.id)?;
        self.store
            .transition(task.id, TaskState::Preparing, self.now, "")?;
        Ok(())
    }

    fn preparing(&mut self, task: &Task) -> Result<(), Stop> {
        if !self.ready {
            return Ok(());
        }
        let session = match self.store.session(task.id)? {
            Some(session) => session,
            None => self.store.new_session(task, RUNTIME, self.now)?,
        };
        if self.runtime.status(&session.runtime_id)? == Status::Missing {
            if let Err(e) = self.start(task, &session) {
                return self.start_failed(task, e);
            }
        } else {
            self.store.set_started(session.id)?;
        }
        self.store
            .transition(task.id, TaskState::Running, self.now, "")?;
        Ok(())
    }

    /// Starts a recorded session. An answer that no session got goes into the prompt, and the question is closed: a new session asks anew.
    fn start(&mut self, task: &Task, session: &Session) -> Result<(), Stop> {
        let question = self.store.open_question(task.id)?;
        let answered = question
            .as_ref()
            .and_then(|q| q.answer.as_deref().map(|a| (q.text.as_str(), a)));
        self.runtime
            .start(&Start {
                session_id: session.runtime_id.clone(),
                vm: task.vm(),
                prompt: prompt(task, &session.handoff, answered),
            })
            .map_err(Stop::Runtime)?;
        self.store.set_started(session.id)?;
        if let Some(q) = question {
            self.store.set_delivered(task.id, q.n, self.now)?;
        }
        Ok(())
    }

    fn start_failed(&mut self, task: &Task, stop: Stop) -> Result<(), Stop> {
        match stop {
            Stop::Runtime(e) => self.runtime_failed(task, e),
            other => Err(other),
        }
    }

    /// A limit or a missing sign-in moves the task; anything else is tried again.
    fn runtime_failed(&mut self, task: &Task, error: RuntimeError) -> Result<(), Stop> {
        let state = self.store.task(task.id)?.state;
        match error {
            RuntimeError::Limit { reset_at } => {
                self.through_running(task.id, state)?;
                self.store
                    .transition(task.id, TaskState::WaitingLimit, self.now, "usage limit")?;
                let at = reset_at.unwrap_or(self.now + LIMIT_WAIT);
                self.store.set_resume_at(task.id, at)?;
                Ok(())
            }
            RuntimeError::Auth => {
                self.through_running(task.id, state)?;
                self.store.transition(
                    task.id,
                    TaskState::Paused,
                    self.now,
                    "sign-in missing or expired",
                )?;
                self.store.set_paused_for(task.id, "sign-in")?;
                Ok(())
            }
            other => Err(other.into()),
        }
    }

    /// A limit can be met while a session is started or resumed: the task counts as running for that moment (A7).
    fn through_running(&mut self, task: i64, state: TaskState) -> Result<(), Stop> {
        if state != TaskState::Running {
            self.store
                .transition(task, TaskState::Running, self.now, "")?;
        }
        Ok(())
    }

    fn running(&mut self, task: &Task) -> Result<(), Stop> {
        let Some(session) = self.store.session(task.id)? else {
            // no session can only be damage: fail, a person retries
            self.store.transition(
                task.id,
                TaskState::Failed,
                self.now,
                "no session is recorded",
            )?;
            return Ok(());
        };
        if !session.started {
            return match self.start(task, &session) {
                Ok(()) => Ok(()),
                Err(e) => self.start_failed(task, e),
            };
        }
        let status = match self.runtime.status(&session.runtime_id) {
            Ok(status) => status,
            Err(e) => return self.runtime_failed(task, e),
        };
        let events = self.runtime.events(&session.runtime_id, session.offset)?;
        let latest = events
            .events
            .last()
            .map(|e| (word(e.activity), subagent(e.subagent.as_deref())));
        self.store
            .set_activity(session.id, events.offset, latest, self.now)?;
        match status {
            // ADR 0053 R4: without the sign-in a running task pauses
            Status::Running if self.sign_in_needed => {
                self.runtime.stop(&session.runtime_id)?;
                self.runtime_failed(task, RuntimeError::Auth)
            }
            Status::Running => Ok(()),
            // A10: the same session is resumed; a new one only when that fails
            Status::Stopped => match self.runtime.resume(&session.runtime_id, None) {
                Ok(()) => {
                    self.store
                        .event(Some(task.id), self.now, "resumed", "the process was gone")?;
                    Ok(())
                }
                Err(RuntimeError::Crashed(why)) => self.replace_session(task, session.id, &why),
                Err(e) => self.runtime_failed(task, e),
            },
            Status::Missing => self.replace_session(task, session.id, "the session is gone"),
            Status::Asked { text, options } => {
                self.store
                    .add_question(task, session.id, &text, &options, self.now)?;
                self.runtime.stop(&session.runtime_id)?;
                self.store
                    .transition(task.id, TaskState::WaitingInput, self.now, "")?;
                let waiting = self.store.task(task.id)?;
                self.waiting_input(&waiting)
            }
            Status::Finished {
                bundle,
                title,
                body,
            } => {
                self.forge.push_bundle(&task.issue, &task.branch, &bundle)?;
                let pr = self.forge.open_pr(
                    &task.issue,
                    &PullRequest {
                        branch: task.branch.clone(),
                        title: clip(&title, 256).replace('\n', " "),
                        body: clip(&body, 65_536),
                    },
                )?;
                self.store.set_pr(task.id, pr)?;
                self.store
                    .transition(task.id, TaskState::PrOpen, self.now, "")?;
                Ok(())
            }
        }
    }

    fn replace_session(&mut self, task: &Task, session: i64, why: &str) -> Result<(), Stop> {
        if self.store.lost_sessions(task.id)? + 1 >= MAX_SESSIONS {
            self.store.transition(
                task.id,
                TaskState::Failed,
                self.now,
                "the session was lost too often",
            )?;
            return Ok(());
        }
        if !self.ready {
            return Ok(());
        }
        self.store
            .event(Some(task.id), self.now, "new-session", why)?;
        self.store.end_session(session)?;
        self.store.count_lost_session(task.id)?;
        let fresh = self.store.new_session(task, RUNTIME, self.now)?;
        match self.start(task, &fresh) {
            Ok(()) => Ok(()),
            // the next tick finds the recorded session not started and starts it
            Err(e) => self.start_failed(task, e),
        }
    }

    fn waiting_input(&mut self, task: &Task) -> Result<(), Stop> {
        let Some(question) = self.store.open_question(task.id)? else {
            self.store
                .transition(task.id, TaskState::ResumePending, self.now, "")?;
            return Ok(());
        };
        let Some(comment) = question.comment else {
            let posted = self.forge.post_question(
                &task.issue,
                &Question {
                    id: question.id,
                    text: question.text,
                    options: question.options,
                },
            )?;
            self.store.set_comment(task.id, question.n, posted)?;
            return Ok(());
        };
        let Some(answer) = self.forge.answer(&task.issue, &question.id, comment)? else {
            return Ok(());
        };
        self.store
            .set_answer(task.id, question.n, &answer.text, answer.user_id)?;
        self.forge.mark_answered(&task.issue, comment)?;
        self.store
            .transition(task.id, TaskState::ResumePending, self.now, "")?;
        Ok(())
    }

    fn waiting_limit(&mut self, task: &Task) -> Result<(), Stop> {
        if task.resume_at.is_none_or(|at| self.now >= at) {
            self.store
                .transition(task.id, TaskState::ResumePending, self.now, "")?;
        }
        Ok(())
    }

    /// A pause for the sign-in ends by itself once it is there again (ADR 0053 R4); a person's pause does not.
    fn paused(&mut self, task: &Task) -> Result<(), Stop> {
        if self.ready && task.paused_for.as_deref() == Some("sign-in") {
            self.store
                .transition(task.id, TaskState::ResumePending, self.now, "")?;
        }
        Ok(())
    }

    fn resume_pending(&mut self, task: &Task) -> Result<(), Stop> {
        if !self.ready || !self.slot_free()? {
            return Ok(());
        }
        let Some(session) = self.store.session(task.id)? else {
            self.store.transition(
                task.id,
                TaskState::Failed,
                self.now,
                "no session is recorded",
            )?;
            return Ok(());
        };
        // met a limit or a missing sign-in before it ever started: start it, nothing is lost
        if !session.started {
            return match self.start(task, &session) {
                Ok(()) => {
                    self.store
                        .transition(task.id, TaskState::Running, self.now, "")?;
                    Ok(())
                }
                Err(e) => self.start_failed(task, e),
            };
        }
        let question = self.store.open_question(task.id)?;
        let message = question.as_ref().and_then(|q| {
            q.answer.as_ref().map(|a| Message {
                id: q.id.clone(),
                text: a.clone(),
            })
        });
        match self.runtime.resume(&session.runtime_id, message.as_ref()) {
            Ok(()) => {
                if let (Some(q), Some(_)) = (question, message) {
                    self.store.set_delivered(task.id, q.n, self.now)?;
                }
                self.store
                    .transition(task.id, TaskState::Running, self.now, "")?;
                Ok(())
            }
            // `running` then finds the session gone and starts a new one
            Err(RuntimeError::Crashed(why)) => {
                self.store
                    .transition(task.id, TaskState::Running, self.now, "")?;
                self.replace_session(task, session.id, &why)
            }
            Err(e) => self.runtime_failed(task, e),
        }
    }

    fn slot_free(&self) -> Result<bool, Stop> {
        let held = self
            .store
            .tasks()?
            .iter()
            .filter(|t| t.state.holds_slot())
            .count();
        Ok(held < self.settings.max_active as usize)
    }

    /// A10: the labels are set again from the store, for every task whose label is not what was last set.
    fn labels(&mut self) -> Result<(), Error> {
        for task in self.store.tasks()? {
            let label = task.state.label();
            let name = label_name(label);
            // a task that was never claimed has nothing to show
            if task.label_shown.as_deref() == Some(name)
                || (label == Label::None && task.label_shown.is_none())
            {
                continue;
            }
            match self.forge.set_state_label(&task.issue, label) {
                Ok(()) => self.store.set_label_shown(task.id, name)?,
                Err(e) => self.fault(Some(task.id), &format!("forge: {e}"))?,
            }
        }
        Ok(())
    }

    fn clean(&mut self) -> Result<(), Error> {
        for task in self.store.to_clean()? {
            match self.runtime.delete_vm(&task.vm()) {
                Ok(()) => self.store.set_cleaned(task.id)?,
                Err(e) => self.fault(Some(task.id), &format!("runtime: {e}"))?,
            }
        }
        Ok(())
    }

    /// A10: a VM with no task is stopped and reported, never deleted.
    fn strays(&mut self) -> Result<(), Error> {
        let vms = match self.runtime.vms() {
            Ok(vms) => vms,
            Err(e) => return self.fault(None, &format!("runtime: {e}")),
        };
        let known: Vec<String> = self.store.tasks()?.iter().map(Task::vm).collect();
        for vm in vms {
            if known.contains(&vm) {
                continue;
            }
            match self.runtime.stop_vm(&vm) {
                Ok(()) => self.fault(
                    None,
                    &format!("VM {} has no task: stopped, not deleted", clip(&vm, 64)),
                )?,
                Err(e) => self.fault(None, &format!("runtime: {e}"))?,
            }
        }
        Ok(())
    }
}

fn word(activity: Activity) -> &'static str {
    match activity {
        Activity::Reading => "reading",
        Activity::Editing => "editing",
        Activity::Testing => "testing",
        Activity::Working => "working",
        Activity::Waiting => "waiting",
    }
}

fn label_name(label: Label) -> &'static str {
    match label {
        Label::None => "none",
        Label::Working => "working",
        Label::Blocked => "blocked",
        Label::Review => "review",
        Label::Done => "done",
        Label::Failed => "failed",
    }
}

/// A14: the issue, the approved text, the branch, what to deliver. The repository's rules come from its own files.
fn prompt(task: &Task, handoff: &str, answered: Option<(&str, &str)>) -> String {
    let mut text = format!(
        "Issue {repository}#{number} on {forge}. Work on the branch {branch}. Deliver the change as commits on that branch. \
         To ask a question, write the question file and end your turn.\n\n# {title}\n\n{body}\n",
        repository = task.issue.repository,
        number = task.issue.number,
        forge = task.issue.forge,
        branch = task.branch,
        title = task.title,
        body = task.body,
    );
    if !handoff.is_empty() {
        text.push_str("\n# Where the last session stopped\n\n");
        text.push_str(handoff);
    }
    if let Some((question, answer)) = answered {
        text.push_str(&format!(
            "\n# A question already answered\n\n{question}\n\nAnswer: {answer}\n"
        ));
    }
    text
}

#[cfg(test)]
pub(crate) mod tests;
