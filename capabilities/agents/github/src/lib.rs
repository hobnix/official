//! The GitHub adapter (ADR 0054, hobnix/core#1543): the forge trait against the REST API, two GraphQL calls and `git` for the push.
//!
//! It decides who counts: an issue is taken only with a mark that a listed person set (G3), and only a listed person's answer or review
//! reaches a session (G7, G9). **It has no merge call.**

mod api;
mod git;
mod text;

use std::path::{Path, PathBuf};

use agents_forge::{
    Answer, Error, Forge, Issue, IssueId, IssueState, Label, PrState, PullRequest, Push, Question,
    Source, Work,
};
use serde_json::{Value, json};

use crate::api::Api;
use crate::git::{Git, Wanted};
use crate::text::{harmless, seconds};

const READY: &str = "agent:ready";
const VACATION: &str = "agent:vacation";
const STATE_LABELS: [(Label, &str); 5] = [
    (Label::Working, "agent:working"),
    (Label::Blocked, "agent:blocked"),
    (Label::Review, "agent:review"),
    (Label::Done, "agent:done"),
    (Label::Failed, "agent:failed"),
];
/// Issues with these labels are not work (G3).
const NOT_WORK: [&str; 2] = ["epic", "hardware-test"];

#[derive(Debug, Clone)]
pub struct Config {
    /// `https://api.github.com`
    pub api: String,
    /// `https://github.com/`, the address repositories are fetched from and pushed to.
    pub remote: String,
    pub app_id: u64,
    pub installation_id: u64,
    /// The users who may mark an issue, answer and review, by numeric id (G-4).
    pub owners: Vec<u64>,
    /// `owner/name`
    pub repositories: Vec<String>,
    pub base_branch: String,
    /// Path prefixes a person has to release, beside `.github/`, `.claude/` and every CLAUDE.md (V9).
    pub held: Vec<String>,
    pub state_dir: PathBuf,
    /// Where `git` works: a folder of `git_user`, in a place that user can reach. Its parent belongs to root.
    pub git_dir: PathBuf,
    /// The unprivileged user and group `git` runs as.
    pub git_user: Option<(u32, u32)>,
    pub max_bundle: u64,
}

pub struct GitHub {
    config: Config,
    api: Api,
    skipped: Vec<String>,
}

fn text(value: &Value) -> &str {
    value.as_str().unwrap_or_default()
}

fn number(value: &Value) -> u64 {
    value.as_u64().unwrap_or_default()
}

fn labels(issue: &Value) -> Vec<&str> {
    issue["labels"]
        .as_array()
        .map(|a| a.iter().map(|l| text(&l["name"])).collect())
        .unwrap_or_default()
}

/// `owner/name` with the characters GitHub allows: it becomes part of a path and of a folder name.
fn plain_repository(name: &str) -> bool {
    let part = |p: &str| {
        !p.is_empty()
            && !p.starts_with('.')
            && p.chars()
                .all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c))
    };
    name.split_once('/')
        .is_some_and(|(o, n)| part(o) && part(n))
}

impl GitHub {
    fn git(&self, id: &IssueId) -> Git {
        let dir = self.config.git_dir.clone();
        Git {
            remote: format!("{}{}.git", self.config.remote, id.repository),
            bare: dir.join(id.repository.replace('/', "_")),
            dir,
            user: self.config.git_user,
        }
    }

    pub fn new(config: Config, key_pem: &str) -> Result<Self, Error> {
        if let Some(bad) = config.repositories.iter().find(|r| !plain_repository(r)) {
            return Err(Error(format!("not a repository name: {bad}")));
        }
        std::fs::create_dir_all(&config.state_dir)
            .map_err(|e| Error(format!("state folder: {e}")))?;
        let api = Api::new(
            &config.api,
            config.app_id,
            config.installation_id,
            key_pem,
            config.state_dir.join("github.json"),
        )?;
        Ok(Self {
            config,
            api,
            skipped: Vec::new(),
        })
    }

    fn repository(&self, id: &IssueId) -> Result<String, Error> {
        if id.forge == "github" && self.config.repositories.contains(&id.repository) {
            Ok(format!("/repos/{}", id.repository))
        } else {
            Err(Error(format!(
                "{} is not a configured repository",
                id.repository
            )))
        }
    }

    fn owner(&self, user: &Value) -> bool {
        self.config.owners.contains(&number(&user["id"]))
    }

    /// When a listed person set the mark that is on the issue now, if the title was not changed since.
    fn marked_at(&mut self, id: &IssueId) -> Result<Option<i64>, Error> {
        let repo = self.repository(id)?;
        let events = self
            .api
            .list(&format!("{repo}/issues/{}/events", id.number), "")?;
        let mut mark = None;
        for event in &events {
            match text(&event["event"]) {
                "labeled" if text(&event["label"]["name"]) == READY => {
                    mark = self
                        .owner(&event["actor"])
                        .then(|| seconds(text(&event["created_at"])));
                }
                "unlabeled" if text(&event["label"]["name"]) == READY => mark = None,
                // G4: a title changed after the mark, by whoever
                "renamed" => mark = None,
                _ => {}
            }
        }
        Ok(mark)
    }

    /// G4: the body as it was marked. An edit after the mark is visible only through GraphQL.
    fn edited_after(&mut self, id: &IssueId, mark: i64) -> Result<bool, Error> {
        let (owner, name) = id.repository.split_once('/').unwrap_or_default();
        let data = self.api.graphql(
            "query($owner: String!, $name: String!, $number: Int!) { repository(owner: $owner, name: $name) { issue(number: $number) { lastEditedAt } } }",
            json!({"owner": owner, "name": name, "number": id.number}),
        )?;
        let issue = &data["repository"]["issue"];
        if issue.is_null() {
            return Err(Error("GitHub did not say when the issue was edited".into()));
        }
        Ok(issue["lastEditedAt"]
            .as_str()
            .is_some_and(|at| seconds(at) > mark))
    }

    fn open_dependencies(&mut self, id: &IssueId, body: &str) -> Result<Vec<u64>, Error> {
        let repo = self.repository(id)?;
        let mut open = Vec::new();
        for dependency in text::dependencies(body) {
            if text(&self.api.get(&format!("{repo}/issues/{dependency}"))?["state"]) != "closed" {
                open.push(dependency);
            }
        }
        Ok(open)
    }

    fn comments(&mut self, id: &IssueId) -> Result<Vec<Value>, Error> {
        let repo = self.repository(id)?;
        self.api
            .list(&format!("{repo}/issues/{}/comments", id.number), "")
    }

    /// The comment of this App that carries the marker.
    fn own_comment(&self, comments: &[Value], marker: &str) -> Option<u64> {
        comments
            .iter()
            .find(|c| {
                number(&c["performed_via_github_app"]["id"]) == self.config.app_id
                    && text(&c["body"]).contains(marker)
            })
            .map(|c| number(&c["id"]))
    }

    fn comment(&mut self, id: &IssueId, body: &str) -> Result<u64, Error> {
        let repo = self.repository(id)?;
        let answer = self.api.post(
            &format!("{repo}/issues/{}/comments", id.number),
            &json!({"body": body}),
        )?;
        Ok(number(&answer["id"]))
    }

    /// Why CI failed on this head, once every check has ended.
    fn ci_failure(&mut self, repo: &str, sha: &str) -> Result<Option<Work>, Error> {
        let runs = self
            .api
            .list(&format!("{repo}/commits/{sha}/check-runs"), "check_runs")?;
        if runs.iter().any(|r| text(&r["status"]) != "completed") {
            return Ok(None);
        }
        let mut failed: Vec<String> = runs
            .iter()
            .filter(|r| {
                matches!(
                    text(&r["conclusion"]),
                    "failure" | "timed_out" | "startup_failure"
                )
            })
            .map(|r| format!("{}: {}", text(&r["name"]), text(&r["output"]["summary"])))
            .collect();
        let status = self.api.get(&format!("{repo}/commits/{sha}/status"))?;
        for s in status["statuses"].as_array().into_iter().flatten() {
            if matches!(text(&s["state"]), "failure" | "error") {
                failed.push(format!(
                    "{}: {}",
                    text(&s["context"]),
                    text(&s["description"])
                ));
            }
        }
        Ok((!failed.is_empty()).then(|| Work {
            id: sha.to_string(),
            text: failed.join("\n").chars().take(6000).collect(),
        }))
    }

    /// The newest review of a listed person, when it asks for changes.
    fn requested_changes(&mut self, repo: &str, pr: u64) -> Result<Option<Work>, Error> {
        let reviews = self.api.list(&format!("{repo}/pulls/{pr}/reviews"), "")?;
        let last = reviews.iter().rfind(|r| {
            self.owner(&r["user"])
                && matches!(
                    text(&r["state"]),
                    "APPROVED" | "CHANGES_REQUESTED" | "DISMISSED"
                )
        });
        let Some(review) = last.filter(|r| text(&r["state"]) == "CHANGES_REQUESTED") else {
            return Ok(None);
        };
        let id = number(&review["id"]);
        let mut words = vec![text(&review["body"]).to_string()];
        for c in self.api.list(&format!("{repo}/pulls/{pr}/comments"), "")? {
            if self.owner(&c["user"]) && number(&c["pull_request_review_id"]) == id {
                words.push(format!(
                    "{}:{}: {}",
                    text(&c["path"]),
                    number(&c["line"]),
                    text(&c["body"])
                ));
            }
        }
        Ok(Some(Work {
            id: format!("review-{id}"),
            text: words.join("\n").chars().take(6000).collect(),
        }))
    }
}

impl Forge for GitHub {
    fn ready(&mut self) -> Result<(), Error> {
        self.api.token().map(|_| ())
    }

    fn skipped(&self) -> Vec<String> {
        self.skipped.clone()
    }

    fn eligible_issues(&mut self) -> Result<Vec<Issue>, Error> {
        let mut found = Vec::new();
        self.skipped.clear();
        for repository in self.config.repositories.clone() {
            let listed = self.api.list(
                &format!("/repos/{repository}/issues?state=open&labels={READY}"),
                "",
            )?;
            for issue in &listed {
                let labels = labels(issue);
                let assigned = issue["assignees"]
                    .as_array()
                    .is_some_and(|a| a.iter().any(|u| self.owner(u)));
                if !issue["pull_request"].is_null() || NOT_WORK.iter().any(|l| labels.contains(l)) {
                    continue;
                }
                let name = format!("{repository}#{}", number(&issue["number"]));
                if !assigned {
                    self.skipped
                        .push(format!("{name}: assign it to a user id of `owners`"));
                    continue;
                }
                let id = IssueId {
                    forge: "github".into(),
                    repository: repository.clone(),
                    number: number(&issue["number"]),
                };
                let body = text(&issue["body"]).to_string();
                let Some(mark) = self.marked_at(&id)? else {
                    self.skipped.push(format!(
                        "{name}: the label agent:ready was not set by an owner"
                    ));
                    continue;
                };
                if self.edited_after(&id, mark)? {
                    self.skipped.push(format!(
                        "{name}: edited after it was marked; remove the label and set it again"
                    ));
                    continue;
                }
                if !self.open_dependencies(&id, &body)?.is_empty() {
                    self.skipped
                        .push(format!("{name}: waits for an issue it depends on"));
                    continue;
                }
                let priority =
                    (0..4).find(|n| labels.contains(&format!("priority: P{n}").as_str()));
                found.push(Issue {
                    title: text(&issue["title"]).to_string(),
                    ready_since: mark,
                    priority: priority.map_or(0, |n| 4 - n),
                    vacation: labels.contains(&VACATION),
                    dependencies: text::dependencies(&body),
                    scope: text::scope(&body),
                    id,
                    body,
                });
            }
        }
        Ok(found)
    }

    fn issue(&mut self, id: &IssueId) -> Result<IssueState, Error> {
        let repo = self.repository(id)?;
        let issue = self.api.get(&format!("{repo}/issues/{}", id.number))?;
        if text(&issue["state"]) != "open"
            || !labels(&issue).contains(&READY)
            || self.marked_at(id)?.is_none()
        {
            return Ok(IssueState::Withdrawn);
        }
        let body = text(&issue["body"]).to_string();
        Ok(IssueState::Ready {
            title: text(&issue["title"]).to_string(),
            open_dependencies: self.open_dependencies(id, &body)?,
            body,
        })
    }

    fn claim(&mut self, id: &IssueId, task: i64) -> Result<(), Error> {
        let marker = format!("<!-- hobnix-agent:claim task={task} -->");
        let comments = self.comments(id)?;
        if self.own_comment(&comments, &marker).is_none() {
            self.comment(
                id,
                &format!("{marker}\nTaken by Hobnix Agents as task {task}."),
            )?;
        }
        self.set_state_label(id, Label::Working)
    }

    /// `agent:ready` is the person's and stays: removing it cancels.
    fn set_state_label(&mut self, id: &IssueId, label: Label) -> Result<(), Error> {
        let repo = self.repository(id)?;
        let path = format!("{repo}/issues/{}", id.number);
        let issue = self.api.get(&path)?;
        let there = labels(&issue);
        for (state, name) in STATE_LABELS {
            if state == label && !there.contains(&name) {
                self.api
                    .post(&format!("{path}/labels"), &json!({"labels": [name]}))?;
            } else if state != label && there.contains(&name) {
                self.api.delete(&format!("{path}/labels/{name}"))?;
            }
        }
        Ok(())
    }

    fn post_question(&mut self, id: &IssueId, question: &Question) -> Result<u64, Error> {
        let marker = format!("<!-- hobnix-agent:question id={} -->", question.id);
        let comments = self.comments(id)?;
        if let Some(there) = self.own_comment(&comments, &marker) {
            return Ok(there);
        }
        let repo = self.repository(id)?;
        let issue = self.api.get(&format!("{repo}/issues/{}", id.number))?;
        // the one mention of the comment: an assigned person who is listed
        let mention = issue["assignees"]
            .as_array()
            .and_then(|a| a.iter().find(|u| self.owner(u)))
            .map(|u| format!("@{}\n\n", text(&u["login"])))
            .unwrap_or_default();
        let mut body = format!("{marker}\n{mention}{}\n\n", harmless(&question.text, 4000));
        for (n, option) in question.options.iter().enumerate() {
            body.push_str(&format!("{}. {}\n", n + 1, harmless(option, 200)));
        }
        body.push_str(
            "\nReply with the option number or in your own words.\n<!-- hobnix-agent:waiting -->",
        );
        self.comment(id, &body)
    }

    /// G7: newer than the question, by a listed user, never edited. An edited one is asked for again.
    fn answer(
        &mut self,
        id: &IssueId,
        _question_id: &str,
        comment: u64,
    ) -> Result<Option<Answer>, Error> {
        let comments = self.comments(id)?;
        let theirs: Vec<&Value> = comments
            .iter()
            .filter(|c| number(&c["id"]) > comment && self.owner(&c["user"]))
            .filter(|c| number(&c["performed_via_github_app"]["id"]) != self.config.app_id)
            .collect();
        for c in theirs {
            if text(&c["created_at"]) == text(&c["updated_at"]) {
                return Ok(Some(Answer {
                    text: text(&c["body"]).to_string(),
                    user_id: number(&c["user"]["id"]),
                }));
            }
            let marker = format!("<!-- hobnix-agent:edited comment={} -->", number(&c["id"]));
            if self.own_comment(&comments, &marker).is_none() {
                self.comment(id, &format!("{marker}\nThat answer was edited, so it does not count. Please post it again."))?;
            }
        }
        Ok(None)
    }

    fn mark_answered(&mut self, id: &IssueId, comment: u64) -> Result<(), Error> {
        let repo = self.repository(id)?;
        let path = format!("{repo}/issues/comments/{comment}");
        let body = text(&self.api.get(&path)?["body"]).to_string();
        if !body.ends_with("_Answered._") {
            self.api
                .patch(&path, &json!({"body": format!("{body}\n\n_Answered._")}))?;
        }
        Ok(())
    }

    fn source(&mut self, id: &IssueId) -> Result<Source, Error> {
        self.repository(id)?;
        let token = self.api.token()?;
        let (bundle, base) = self.git(id).source(
            &token,
            &self.config.base_branch,
            &format!("source-{}.bundle", id.number),
        )?;
        Ok(Source {
            bundle: bundle.to_string_lossy().into_owned(),
            base,
        })
    }

    fn push_bundle(
        &mut self,
        id: &IssueId,
        branch: &str,
        base: &str,
        bundle: &str,
        released: Option<&str>,
    ) -> Result<Push, Error> {
        self.repository(id)?;
        if base.len() < 7 || !base.chars().all(|c| c.is_ascii_hexdigit()) {
            return Err(Error(
                "no commit is recorded that the task started from".into(),
            ));
        }
        let allowed = |c: char| c.is_ascii_alphanumeric() || "-/".contains(c);
        if !branch.starts_with("agent/") || !branch.chars().all(allowed) {
            return Err(Error(format!("not a task branch: {branch}")));
        }
        let token = self.api.token()?;
        let git = self.git(id);
        git.push(
            &token,
            &Wanted {
                base: &self.config.base_branch,
                start: base,
                branch,
                bundle: Path::new(bundle),
                max: self.config.max_bundle,
                held: &self.config.held,
                released,
            },
        )
    }

    /// G10: opened as a draft and marked ready at once, because CI runs nothing on a draft.
    fn open_pr(&mut self, id: &IssueId, pr: &PullRequest) -> Result<u64, Error> {
        let repo = self.repository(id)?;
        let owner = id.repository.split('/').next().unwrap_or_default();
        let there = self.api.get(&format!(
            "{repo}/pulls?state=open&head={owner}:{}",
            pr.branch
        ))?;
        let found = match there.as_array().and_then(|a| a.first()) {
            Some(found) => found.clone(),
            None => {
                let issue = self.api.get(&format!("{repo}/issues/{}", id.number))?;
                let steps = text::section(text(&issue["body"]), "Hardware test").to_string();
                let body = text::pr_body(
                    &harmless(&pr.body, 60_000),
                    id.number,
                    &harmless(&steps, 4000),
                );
                self.api.post(
                    &format!("{repo}/pulls"),
                    &json!({"title": harmless(&pr.title, 256), "head": pr.branch, "base": self.config.base_branch, "body": body, "draft": true}),
                )?
            }
        };
        let number = number(&found["number"]);
        self.api.post(
            &format!("{repo}/issues/{number}/labels"),
            &json!({"labels": ["agent-pr"]}),
        )?;
        if found["draft"].as_bool() == Some(true) {
            self.api.graphql(
                "mutation($id: ID!) { markPullRequestReadyForReview(input: {pullRequestId: $id}) { clientMutationId } }",
                json!({"id": found["node_id"]}),
            )?;
        }
        Ok(number)
    }

    fn pr_state(&mut self, id: &IssueId, pr: u64) -> Result<PrState, Error> {
        let repo = self.repository(id)?;
        let found = self.api.get(&format!("{repo}/pulls/{pr}"))?;
        if found["merged"].as_bool() == Some(true) {
            return Ok(PrState::Merged);
        }
        match text(&found["state"]) {
            "closed" => Ok(PrState::Closed),
            "open" => {
                let work = match self.requested_changes(&repo, pr)? {
                    Some(work) => Some(work),
                    None => self.ci_failure(&repo, text(&found["head"]["sha"]))?,
                };
                Ok(PrState::Open { work })
            }
            _ => Err(Error(
                "GitHub did not say the state of the pull request".into(),
            )),
        }
    }
}

#[cfg(test)]
mod tests;
