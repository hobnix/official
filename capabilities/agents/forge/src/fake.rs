//! A forge in memory, for tests.

use std::collections::{BTreeMap, BTreeSet};

use crate::{
    Answer, Error, Forge, Issue, IssueId, IssueState, Label, PrState, PullRequest, Push, Question,
    Source,
};

#[derive(Debug, Default)]
pub struct FakeForge {
    pub issues: BTreeMap<IssueId, Issue>,
    pub withdrawn: BTreeSet<IssueId>,
    pub claims: BTreeMap<IssueId, i64>,
    pub labels: BTreeMap<IssueId, Label>,
    /// comment id -> question
    pub comments: BTreeMap<u64, (IssueId, Question)>,
    pub answered: BTreeSet<u64>,
    /// question id -> answer
    pub answers: BTreeMap<String, Answer>,
    pub pushed: Vec<(String, String)>,
    /// What the next pushes answer instead of `Done`; a held head that is released is pushed.
    pub refuses: Option<Push>,
    /// pull request number -> (head branch, state)
    pub prs: BTreeMap<u64, (String, PrState)>,
    /// Issue numbers that are open: a dependency on one of them is not met.
    pub open: BTreeSet<u64>,
    pub not_ready: bool,
    /// Every changing call fails while set.
    pub broken: bool,
}

impl FakeForge {
    pub fn add(&mut self, number: u64, title: &str, body: &str) -> IssueId {
        let id = IssueId {
            forge: "github".into(),
            repository: "owner/name".into(),
            number,
        };
        let issue = Issue {
            id: id.clone(),
            title: title.into(),
            body: body.into(),
            ready_since: 0,
            priority: 0,
            vacation: false,
            dependencies: Vec::new(),
            scope: Vec::new(),
        };
        self.issues.insert(id.clone(), issue);
        id
    }

    fn working(&self) -> Result<(), Error> {
        if self.broken {
            Err(Error("forge is down".into()))
        } else {
            Ok(())
        }
    }
}

impl Forge for FakeForge {
    fn ready(&mut self) -> Result<(), Error> {
        if self.not_ready {
            Err(Error("locked".into()))
        } else {
            Ok(())
        }
    }

    fn eligible_issues(&mut self) -> Result<Vec<Issue>, Error> {
        Ok(self
            .issues
            .values()
            .filter(|i| !self.withdrawn.contains(&i.id))
            .cloned()
            .collect())
    }

    fn issue(&mut self, id: &IssueId) -> Result<IssueState, Error> {
        match self.issues.get(id) {
            Some(i) if !self.withdrawn.contains(id) => Ok(IssueState::Ready {
                title: i.title.clone(),
                body: i.body.clone(),
                open_dependencies: i
                    .dependencies
                    .iter()
                    .copied()
                    .filter(|d| self.open.contains(d))
                    .collect(),
            }),
            _ => Ok(IssueState::Withdrawn),
        }
    }

    fn claim(&mut self, id: &IssueId, task: i64) -> Result<(), Error> {
        self.working()?;
        self.claims.insert(id.clone(), task);
        Ok(())
    }

    fn set_state_label(&mut self, id: &IssueId, label: Label) -> Result<(), Error> {
        self.working()?;
        self.labels.insert(id.clone(), label);
        Ok(())
    }

    fn post_question(&mut self, id: &IssueId, question: &Question) -> Result<u64, Error> {
        self.working()?;
        let there = self
            .comments
            .iter()
            .find(|(_, (i, q))| i == id && q.id == question.id);
        if let Some((comment, _)) = there {
            return Ok(*comment);
        }
        let comment = self.comments.len() as u64 + 1;
        self.comments
            .insert(comment, (id.clone(), question.clone()));
        Ok(comment)
    }

    fn answer(
        &mut self,
        _id: &IssueId,
        question_id: &str,
        _comment: u64,
    ) -> Result<Option<Answer>, Error> {
        Ok(self.answers.get(question_id).cloned())
    }

    fn mark_answered(&mut self, _id: &IssueId, comment: u64) -> Result<(), Error> {
        self.working()?;
        self.answered.insert(comment);
        Ok(())
    }

    fn source(&mut self, _id: &IssueId) -> Result<Source, Error> {
        self.working()?;
        Ok(Source {
            bundle: "/fake/source.bundle".into(),
            base: "0123abc".into(),
        })
    }

    fn push_bundle(
        &mut self,
        _id: &IssueId,
        branch: &str,
        _base: &str,
        bundle: &str,
        released: Option<&str>,
    ) -> Result<Push, Error> {
        self.working()?;
        match &self.refuses {
            Some(Push::Held { head, .. }) if released == Some(head.as_str()) => {}
            Some(refused) => return Ok(refused.clone()),
            None => {}
        }
        self.pushed.push((branch.into(), bundle.into()));
        Ok(Push::Done)
    }

    fn open_pr(&mut self, _id: &IssueId, pr: &PullRequest) -> Result<u64, Error> {
        self.working()?;
        if let Some((number, _)) = self
            .prs
            .iter()
            .find(|(_, (branch, _))| *branch == pr.branch)
        {
            return Ok(*number);
        }
        let number = self.prs.len() as u64 + 100;
        self.prs
            .insert(number, (pr.branch.clone(), PrState::Open { work: None }));
        Ok(number)
    }

    fn pr_state(&mut self, _id: &IssueId, pr: u64) -> Result<PrState, Error> {
        self.prs
            .get(&pr)
            .map(|(_, state)| state.clone())
            .ok_or_else(|| Error("no such pull request".into()))
    }
}
