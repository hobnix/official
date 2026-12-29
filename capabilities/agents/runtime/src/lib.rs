//! The boundary to the program that does a task (ADR 0052 A12): in 0.15.1 Claude Code in a task VM (ADR 0053, 0055; hobnix/core#1376).
//! Everything that comes back through it is untrusted: the orchestrator limits it before it stores it.
//!
//! Every call must be safe to repeat (A3): a session, its VM and a message are found by their names before anything is created or sent.

#[cfg(feature = "fake")]
pub mod fake;

/// What to start. The orchestrator makes the session id and records it before the call (ADR 0053 R11).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Start {
    pub session_id: String,
    pub vm: String,
    pub prompt: String,
    /// A git bundle of the base branch on the server: the only way the source reaches the session (ADR 0055 V9).
    pub source: String,
    /// The commit the task starts from.
    pub base: String,
    /// The task's branch.
    pub branch: String,
}

/// A message to a session. A message whose `id` the session already got is not delivered again.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Message {
    pub id: String,
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Status {
    /// No such session: never started, or its VM or its files are gone.
    Missing,
    Running,
    /// The process is not there and the session can be resumed.
    Stopped,
    /// The turn ended with a question (ADR 0053 R14).
    Asked {
        text: String,
        options: Vec<String>,
    },
    /// The turn ended with work to push: the path of the git bundle on the server and the words of the pull request.
    Finished {
        bundle: String,
        title: String,
        body: String,
    },
}

/// What a session is doing (ADR 0052 A19): a closed set, so no command, path or model text can reach a page.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Activity {
    Reading,
    Editing,
    Testing,
    Working,
    Waiting,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Event {
    pub activity: Activity,
    /// The name of the active subagent, if the runtime reports one (A20).
    pub subagent: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Events {
    pub events: Vec<Event>,
    /// Where to read on from the next time.
    pub offset: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// The usage limit; `reset_at` in seconds since 1970 when the runtime names it (ADR 0053 R12).
    Limit {
        reset_at: Option<i64>,
    },
    /// The sign-in is missing or expired (R4).
    Auth,
    Crashed(String),
    Other(String),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Limit { .. } => f.write_str("usage limit"),
            Self::Auth => f.write_str("sign-in missing or expired"),
            Self::Crashed(why) => write!(f, "session crashed: {why}"),
            Self::Other(why) => f.write_str(why),
        }
    }
}

impl std::error::Error for Error {}

pub trait Runtime {
    /// Can a session be started now? `Err(Auth)` while the sign-in is missing (ADR 0052 A11).
    fn ready(&mut self) -> Result<(), Error>;
    fn start(&mut self, start: &Start) -> Result<(), Error>;
    /// Resumes a stopped session, with a message if there is one.
    fn resume(&mut self, session_id: &str, message: Option<&Message>) -> Result<(), Error>;
    /// Ends the process and stops the VM; the session stays resumable.
    fn stop(&mut self, session_id: &str) -> Result<(), Error>;
    fn status(&mut self, session_id: &str) -> Result<Status, Error>;
    fn events(&mut self, session_id: &str, since: u64) -> Result<Events, Error>;
    /// A value that changes when a file of the workspace changes (the check-in of ADR 0052 A9).
    fn fingerprint(&mut self, session_id: &str) -> Result<String, Error>;
    /// The names of the task VMs that exist.
    fn vms(&mut self) -> Result<Vec<String>, Error>;
    fn stop_vm(&mut self, vm: &str) -> Result<(), Error>;
    /// Removes a VM and what is in it: only for a task that is over.
    fn delete_vm(&mut self, vm: &str) -> Result<(), Error>;
}
