//! The orchestrator of the agents capability (ADR 0052, hobnix/core#1375): the store, the states of a task and the tick. It uses no model.
//! A runtime and a forge come in through their traits; nothing here knows Claude Code or GitHub.
//!
//! Not built here: the order by priority, `agent:vacation`, scope and dependencies, budgets, check-ins and fix rounds (#1377).

mod state;
mod store;
mod text;
mod tick;

pub use state::TaskState;
pub use store::{Error, NeedsPerson, Overview, Store, Task, TaskView, Wanted};
pub use tick::{Settings, TickReport, tick};
