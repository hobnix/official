//! The orchestrator of the agents capability (ADR 0052, hobnix/core#1375): the store, the states of a task and the tick. It uses no model.
//! A runtime and a forge come in through their traits; nothing here knows Claude Code or GitHub.
//!
//! What is told to a person is recorded as a notice; the program sends it when it runs the tick (#1378).

mod schedule;
mod state;
mod store;
mod text;
mod tick;
mod workers;

pub use state::TaskState;
pub use store::{Error, NeedsPerson, Notice, Overview, Store, Task, TaskView, Wanted};
pub use tick::{Settings, TickReport, tick};
pub use workers::Worker;
