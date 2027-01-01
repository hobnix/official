//! The boundary to the place that holds issues and pull requests (ADR 0052 A13): in 0.15.1 GitHub (ADR 0054, hobnix/core#1543).
//!
//! **There is no merge call, and there is no merge setting: a person merges.**
//!
//! Every call that changes something must be safe to repeat (A3): a comment is found by its marker, a pull request by its head branch.
//! The adapter decides who counts: it returns only issues that may be taken (ADR 0054 G3) and only answers that count (G7).

#[cfg(feature = "fake")]
pub mod fake;

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct IssueId {
    pub forge: String,
    /// `owner/name`
    pub repository: String,
    pub number: u64,
}

/// An issue that may be taken now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Issue {
    pub id: IssueId,
    pub title: String,
    pub body: String,
    /// When the mark that allows the work was set, seconds since 1970. A finished task is taken again only for a newer mark.
    pub ready_since: i64,
    pub priority: i64,
    pub vacation: bool,
    pub dependencies: Vec<u64>,
    /// The paths the task may change; empty = not declared.
    pub scope: Vec<String>,
}

/// An issue that already has a task.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IssueState {
    /// Still allowed, with the text as it is now and the dependencies that are open now.
    Ready {
        title: String,
        body: String,
        open_dependencies: Vec<u64>,
    },
    /// Closed, or the mark was removed (G4).
    Withdrawn,
}

/// The state the labels show (G5). The labels never drive it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Label {
    None,
    Working,
    Blocked,
    Review,
    Done,
    Failed,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Question {
    /// `q-<issue>-<n>`, the marker of the comment.
    pub id: String,
    pub text: String,
    pub options: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Answer {
    pub text: String,
    pub user_id: u64,
}

/// What happened to a bundle (ADR 0055 V9).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Push {
    Done,
    /// It changes paths that a listed person has to release, for exactly this head.
    Held {
        head: String,
        paths: Vec<String>,
    },
    /// It breaks a rule the session can fix; the words say which.
    Refused(String),
}

/// The source of a task: a bundle of the base branch and its head.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Source {
    pub bundle: String,
    pub base: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PullRequest {
    pub branch: String,
    pub title: String,
    pub body: String,
}

/// Something the session has to do on its pull request. Each `id` (the head that failed, the review) is handled once.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Work {
    pub id: String,
    /// The check name and a limited log excerpt, or the words of the review. Untrusted.
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PrState {
    /// Open; `work` when CI failed on its head or a listed user asked for changes (G9).
    Open {
        work: Option<Work>,
    },
    Merged,
    Closed,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Error(pub String);

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Error {}

pub trait Forge {
    /// Can the forge be reached with its credential? While not, nothing is claimed (ADR 0052 A11).
    fn ready(&mut self) -> Result<(), Error>;
    fn eligible_issues(&mut self) -> Result<Vec<Issue>, Error>;
    /// The marked issues that the last `eligible_issues` did not take, each as `owner/name#number: why`.
    fn skipped(&self) -> Vec<String> {
        Vec::new()
    }
    fn issue(&mut self, id: &IssueId) -> Result<IssueState, Error>;
    fn claim(&mut self, id: &IssueId, task: i64) -> Result<(), Error>;
    fn set_state_label(&mut self, id: &IssueId, label: Label) -> Result<(), Error>;
    /// Posts the question once and returns the id of the comment.
    fn post_question(&mut self, id: &IssueId, question: &Question) -> Result<u64, Error>;
    fn answer(
        &mut self,
        id: &IssueId,
        question_id: &str,
        comment: u64,
    ) -> Result<Option<Answer>, Error>;
    fn mark_answered(&mut self, id: &IssueId, comment: u64) -> Result<(), Error>;
    /// Pushes a bundle of a task VM. The bundle is untrusted: the adapter checks it first (ADR 0055 V9).
    /// The base branch as it is now, for a new session.
    fn source(&mut self, id: &IssueId) -> Result<Source, Error>;
    /// `base` is the commit the task started from; `released` the head whose held paths a person released.
    fn push_bundle(
        &mut self,
        id: &IssueId,
        branch: &str,
        base: &str,
        bundle: &str,
        released: Option<&str>,
    ) -> Result<Push, Error>;
    /// Opens the pull request of the branch, or returns the one that is there.
    fn open_pr(&mut self, id: &IssueId, pr: &PullRequest) -> Result<u64, Error>;
    fn pr_state(&mut self, id: &IssueId, pr: u64) -> Result<PrState, Error>;
}
