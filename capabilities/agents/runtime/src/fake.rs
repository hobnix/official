//! A runtime in memory, for tests: what a test writes into the fields is what the orchestrator sees.

use std::collections::{BTreeMap, BTreeSet};

use crate::{Error, Event, Events, Message, Runtime, Start, Status};

#[derive(Debug, Default)]
pub struct Session {
    pub vm: String,
    pub prompt: String,
    pub status: Option<Status>,
    pub messages: Vec<Message>,
    pub events: Vec<Event>,
    /// What `fingerprint` answers: a test changes it to change a file.
    pub fingerprint: String,
}

#[derive(Debug, Default)]
pub struct FakeRuntime {
    pub sessions: BTreeMap<String, Session>,
    pub vms: BTreeSet<String>,
    pub stopped_vms: Vec<String>,
    /// How often a session was really started (a repeated call does not count).
    pub starts: usize,
    pub resumes: usize,
    pub not_ready: Option<Error>,
    /// The next call of `start` or `resume` fails with this.
    pub fail_next: Option<Error>,
    /// The next call of `status` fails with this.
    pub fail_status: Option<Error>,
}

impl FakeRuntime {
    /// Sets what the only session reports. For tests with one task.
    pub fn set_status(&mut self, status: Status) {
        for session in self.sessions.values_mut() {
            session.status = Some(status.clone());
        }
    }

    pub fn session_of(&self, vm: &str) -> Option<&Session> {
        self.sessions.values().find(|s| s.vm == vm)
    }
}

impl Runtime for FakeRuntime {
    fn ready(&mut self) -> Result<(), Error> {
        self.not_ready.clone().map_or(Ok(()), Err)
    }

    fn start(&mut self, start: &Start) -> Result<(), Error> {
        if let Some(e) = self.fail_next.take() {
            return Err(e);
        }
        if self.sessions.contains_key(&start.session_id) {
            return Ok(());
        }
        self.starts += 1;
        self.vms.insert(start.vm.clone());
        let session = Session {
            vm: start.vm.clone(),
            prompt: start.prompt.clone(),
            status: Some(Status::Running),
            ..Session::default()
        };
        self.sessions.insert(start.session_id.clone(), session);
        Ok(())
    }

    fn resume(&mut self, session_id: &str, message: Option<&Message>) -> Result<(), Error> {
        if let Some(e) = self.fail_next.take() {
            return Err(e);
        }
        let session = self
            .sessions
            .get_mut(session_id)
            .ok_or_else(|| Error::Crashed("no such session".into()))?;
        if let Some(m) = message
            && !session.messages.iter().any(|seen| seen.id == m.id)
        {
            session.messages.push(m.clone());
        }
        session.status = Some(Status::Running);
        self.resumes += 1;
        Ok(())
    }

    fn stop(&mut self, session_id: &str) -> Result<(), Error> {
        if let Some(session) = self.sessions.get_mut(session_id) {
            session.status = Some(Status::Stopped);
        }
        Ok(())
    }

    fn status(&mut self, session_id: &str) -> Result<Status, Error> {
        if let Some(e) = self.fail_status.take() {
            return Err(e);
        }
        Ok(self
            .sessions
            .get(session_id)
            .and_then(|s| s.status.clone())
            .unwrap_or(Status::Missing))
    }

    fn events(&mut self, session_id: &str, since: u64) -> Result<Events, Error> {
        let all = self
            .sessions
            .get(session_id)
            .map(|s| s.events.clone())
            .unwrap_or_default();
        let from = usize::try_from(since).unwrap_or(all.len()).min(all.len());
        Ok(Events {
            offset: all.len() as u64,
            events: all[from..].to_vec(),
        })
    }

    fn fingerprint(&mut self, session_id: &str) -> Result<String, Error> {
        Ok(self
            .sessions
            .get(session_id)
            .map(|s| s.fingerprint.clone())
            .unwrap_or_default())
    }

    fn vms(&mut self) -> Result<Vec<String>, Error> {
        Ok(self.vms.iter().cloned().collect())
    }

    fn stop_vm(&mut self, vm: &str) -> Result<(), Error> {
        self.stopped_vms.push(vm.to_string());
        Ok(())
    }

    fn delete_vm(&mut self, vm: &str) -> Result<(), Error> {
        self.vms.remove(vm);
        self.sessions.retain(|_, s| s.vm != vm);
        Ok(())
    }
}
