//! The states of a task and the moves between them (ADR 0052 A7).

use agents_forge::Label;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskState {
    Queued,
    Claimed,
    Preparing,
    Running,
    WaitingInput,
    WaitingLimit,
    Paused,
    ResumePending,
    PrOpen,
    Done,
    Failed,
    Cancelled,
}

impl TaskState {
    pub const ALL: [Self; 12] = [
        Self::Queued,
        Self::Claimed,
        Self::Preparing,
        Self::Running,
        Self::WaitingInput,
        Self::WaitingLimit,
        Self::Paused,
        Self::ResumePending,
        Self::PrOpen,
        Self::Done,
        Self::Failed,
        Self::Cancelled,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Claimed => "claimed",
            Self::Preparing => "preparing",
            Self::Running => "running",
            Self::WaitingInput => "waiting-input",
            Self::WaitingLimit => "waiting-limit",
            Self::Paused => "paused",
            Self::ResumePending => "resume-pending",
            Self::PrOpen => "pr-open",
            Self::Done => "done",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }

    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|s| s.name() == name)
    }

    /// `done` and `cancelled` are the end; `failed` waits for a person's retry.
    pub fn is_final(self) -> bool {
        matches!(self, Self::Done | Self::Cancelled)
    }

    /// `claimed` counts too: it is on its way to `preparing`, and without it a forge that fails would let more tasks be claimed than there
    /// are slots.
    pub fn holds_slot(self) -> bool {
        matches!(self, Self::Claimed | Self::Preparing | Self::Running)
    }

    pub fn can_become(self, next: Self) -> bool {
        use TaskState as S;
        if matches!(next, S::Failed | S::Cancelled) {
            // a failed task can still be cancelled
            return !self.is_final() && self != next;
        }
        matches!(
            (self, next),
            (S::Queued, S::Claimed)
                | (S::Claimed, S::Preparing)
                | (S::Preparing, S::Running)
                | (
                    S::Running,
                    S::PrOpen | S::WaitingInput | S::WaitingLimit | S::Paused
                )
                | (
                    S::WaitingInput | S::WaitingLimit | S::Paused | S::PrOpen,
                    S::ResumePending
                )
                | (S::ResumePending, S::Running)
                // a person may merge while a fix round runs or after it failed; the tick allows it only for a task with a pull request
                | (
                    S::PrOpen | S::Running | S::WaitingInput | S::WaitingLimit | S::Paused | S::ResumePending | S::Failed,
                    S::Done
                )
                | (S::Failed, S::Queued)
        )
    }

    pub(crate) fn label(self) -> Label {
        match self {
            Self::Queued | Self::Cancelled => Label::None,
            Self::Claimed
            | Self::Preparing
            | Self::Running
            | Self::WaitingLimit
            | Self::Paused
            | Self::ResumePending => Label::Working,
            Self::WaitingInput => Label::Blocked,
            Self::PrOpen => Label::Review,
            Self::Done => Label::Done,
            Self::Failed => Label::Failed,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_state_has_its_own_name() {
        for state in TaskState::ALL {
            assert_eq!(TaskState::from_name(state.name()), Some(state));
        }
    }

    #[test]
    fn a_task_that_never_ran_cannot_be_done() {
        for state in [TaskState::Queued, TaskState::Claimed, TaskState::Preparing] {
            assert!(!state.can_become(TaskState::Done), "{state:?}");
        }
    }

    #[test]
    fn a_finished_task_stays_finished() {
        for next in TaskState::ALL {
            assert!(!TaskState::Done.can_become(next), "{next:?}");
            assert!(!TaskState::Cancelled.can_become(next), "{next:?}");
        }
    }
}
