//! The adapter against a GitHub that is a few lines of HTTP on this machine, and against real git repositories in a folder.

use std::collections::BTreeMap;
use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use aws_lc_rs::encoding::AsDer as _;
use aws_lc_rs::rsa::{KeyPair, KeySize};

use super::*;
use crate::git::is_held;
use crate::text::base64;

struct Dir(PathBuf);

impl Dir {
    fn new() -> Self {
        static N: AtomicUsize = AtomicUsize::new(0);
        let path = std::env::temp_dir().join(format!(
            "agents-gh-{}-{}",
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

#[derive(Debug, Clone)]
struct Request {
    line: String,
    headers: String,
    body: Value,
}

/// `METHOD /path` without the page numbers -> (status, body). Unknown = 404.
#[derive(Clone, Default)]
struct Server {
    routes: Arc<Mutex<BTreeMap<String, (u16, Value)>>>,
    seen: Arc<Mutex<Vec<Request>>>,
}

impl Server {
    fn start() -> (Self, String) {
        let server = Self::default();
        let listener = TcpListener::bind("127.0.0.1:0").expect("a port");
        let address = format!("http://{}", listener.local_addr().expect("address"));
        let own = server.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                own.serve(stream);
            }
        });
        server.on(
            "POST /app/installations/2/access_tokens",
            201,
            json!({"token": "tkn"}),
        );
        (server, address)
    }

    fn serve(&self, mut stream: TcpStream) {
        let mut reader = BufReader::new(stream.try_clone().expect("clone"));
        let mut line = String::new();
        if reader.read_line(&mut line).is_err() {
            return;
        }
        let (mut headers, mut length) = (String::new(), 0);
        loop {
            let mut header = String::new();
            if reader.read_line(&mut header).is_err() || header.trim().is_empty() {
                break;
            }
            let lower = header.to_lowercase();
            if let Some(n) = lower.strip_prefix("content-length:") {
                length = n.trim().parse().unwrap_or(0);
            }
            headers.push_str(&lower);
        }
        let mut body = vec![0; length];
        let _ = reader.read_exact(&mut body);
        let line = line.trim().trim_end_matches(" HTTP/1.1").to_string();
        let key = line
            .split("per_page=")
            .next()
            .unwrap_or_default()
            .trim_end_matches(['?', '&'])
            .to_string();
        self.seen.lock().expect("lock").push(Request {
            line: line.clone(),
            headers: headers.clone(),
            body: serde_json::from_slice(&body).unwrap_or(Value::Null),
        });
        let (status, value) = self
            .routes
            .lock()
            .expect("lock")
            .get(&key)
            .cloned()
            .unwrap_or((404, Value::Null));
        let status = if headers.contains("if-none-match: \"same\"") {
            304
        } else {
            status
        };
        let text = if status == 304 {
            String::new()
        } else {
            value.to_string()
        };
        let _ = write!(
            stream,
            "HTTP/1.1 {status} X\r\nContent-Length: {}\r\nETag: \"same\"\r\nConnection: close\r\n\r\n{text}",
            text.len()
        );
    }

    fn on(&self, route: &str, status: u16, body: Value) {
        self.routes
            .lock()
            .expect("lock")
            .insert(route.into(), (status, body));
    }

    fn requests(&self, start: &str) -> Vec<Request> {
        self.seen
            .lock()
            .expect("lock")
            .iter()
            .filter(|r| r.line.starts_with(start))
            .cloned()
            .collect()
    }
}

/// A key made for this run: none is committed.
fn pem() -> String {
    let key = KeyPair::generate(KeySize::Rsa2048).expect("a key");
    let der = key.as_der().expect("der");
    format!(
        "-----BEGIN PRIVATE KEY-----\n{}\n-----END PRIVATE KEY-----\n",
        base64(der.as_ref(), false)
    )
}

fn config(api: &str, dir: &Dir) -> Config {
    Config {
        api: api.into(),
        remote: format!("{}/remotes/", dir.0.display()),
        app_id: 1,
        installation_id: 2,
        owners: vec![7],
        repositories: vec!["o/r".into()],
        base_branch: "develop".into(),
        held: vec!["scripts/firewall".into()],
        state_dir: dir.0.join("state"),
        git_dir: dir.0.join("git"),
        git_user: None,
        max_bundle: 1 << 20,
    }
}

fn world() -> (Server, GitHub, Dir) {
    let (server, api) = Server::start();
    let dir = Dir::new();
    let github = GitHub::new(config(&api, &dir), &pem()).expect("adapter");
    (server, github, dir)
}

fn id() -> IssueId {
    IssueId {
        forge: "github".into(),
        repository: "o/r".into(),
        number: 5,
    }
}

fn issue(labels: &[&str]) -> Value {
    json!({
        "number": 5, "state": "open", "title": "Do it", "body": "Depends on: none\n\n**Scope** (paths):\nrust/\n",
        "assignees": [{"id": 7, "login": "boss"}],
        "labels": labels.iter().map(|l| json!({"name": l})).collect::<Vec<_>>(),
    })
}

fn labeled(by: u64) -> Value {
    json!([{"event": "labeled", "label": {"name": "agent:ready"}, "actor": {"id": by}, "created_at": "2026-12-28T10:00:00Z"}])
}

fn comment(id: u64, user: u64, body: &str, edited: bool) -> Value {
    json!({"id": id, "user": {"id": user}, "body": body, "created_at": "a", "updated_at": if edited { "b" } else { "a" },
           "performed_via_github_app": null})
}

#[test]
fn an_issue_is_taken_only_with_a_mark_of_a_listed_person_and_an_unchanged_text() {
    let (server, mut github, _dir) = world();
    let list = "GET /repos/o/r/issues?state=open&labels=agent:ready";
    server.on(
        list,
        200,
        json!([issue(&["agent:ready", "priority: P1", "agent:vacation"])]),
    );
    let events = "GET /repos/o/r/issues/5/events";
    let edited = |at: Value| json!({"data": {"repository": {"issue": {"lastEditedAt": at}}}});
    server.on("POST /graphql", 200, edited(Value::Null));

    server.on(events, 200, labeled(99));
    assert!(
        github.eligible_issues().expect("read").is_empty(),
        "a stranger's mark"
    );

    let (server, mut github, _dir) = world();
    server.on(
        list,
        200,
        json!([issue(&["agent:ready", "priority: P1", "agent:vacation"])]),
    );
    server.on(events, 200, labeled(7));
    server.on("POST /graphql", 200, edited(json!("2026-12-28T11:00:00Z")));
    assert!(
        github.eligible_issues().expect("read").is_empty(),
        "edited after the mark"
    );
    server.on("POST /graphql", 200, edited(json!("2026-12-28T09:00:00Z")));
    let found = github.eligible_issues().expect("read");
    assert_eq!(found.len(), 1);
    assert_eq!(
        (found[0].priority, found[0].vacation, found[0].scope.clone()),
        (3, true, vec!["rust/".to_string()])
    );
    assert_eq!(found[0].ready_since, 1_798_452_000);
}

#[test]
fn a_removed_mark_or_a_closed_issue_is_withdrawn() {
    let (server, mut github, _dir) = world();
    server.on("GET /repos/o/r/issues/5", 200, issue(&["agent:working"]));
    assert_eq!(github.issue(&id()).expect("read"), IssueState::Withdrawn);
}

#[test]
fn the_app_signs_its_request_and_the_token_is_asked_for_once() {
    let (server, mut github, _dir) = world();
    github.ready().expect("token");
    github.ready().expect("token");
    let asked = server.requests("POST /app/installations/2/access_tokens");
    assert_eq!(asked.len(), 1);
    assert!(asked[0].headers.contains("authorization: bearer ey"));
}

#[test]
fn an_unchanged_answer_comes_from_the_cache_also_after_a_restart() {
    let (server, mut github, dir) = world();
    server.on("GET /repos/o/r/issues/5", 200, issue(&[]));
    github.issue(&id()).expect("read");
    let mut again = GitHub::new(config(&github.config.api, &dir), &pem()).expect("adapter");
    server.on("GET /repos/o/r/issues/5", 500, Value::Null);
    // the server answers 304 to the ETag
    assert_eq!(again.issue(&id()).expect("cached"), IssueState::Withdrawn);
}

#[test]
fn only_a_listed_and_unedited_comment_answers() {
    let (server, mut github, _dir) = world();
    let comments = "GET /repos/o/r/issues/5/comments";
    server.on("POST /repos/o/r/issues/5/comments", 201, json!({"id": 50}));
    server.on(
        comments,
        200,
        json!([comment(11, 99, "2", false), comment(12, 7, "1", true)]),
    );
    assert_eq!(github.answer(&id(), "q-5-1", 10).expect("read"), None);
    let asked_again = server.requests("POST /repos/o/r/issues/5/comments");
    assert!(
        asked_again[0].body["body"]
            .as_str()
            .expect("text")
            .contains("post it again")
    );

    let (server, mut github, _dir) = world();
    server.on(
        comments,
        200,
        json!([comment(9, 7, "old", false), comment(13, 7, "2", false)]),
    );
    let answer = github
        .answer(&id(), "q-5-1", 10)
        .expect("read")
        .expect("there");
    assert_eq!((answer.text.as_str(), answer.user_id), ("2", 7));
    drop(server);
}

#[test]
fn a_question_is_posted_once_with_one_mention() {
    let (server, mut github, _dir) = world();
    server.on("GET /repos/o/r/issues/5", 200, issue(&[]));
    server.on("GET /repos/o/r/issues/5/comments", 200, json!([]));
    server.on("POST /repos/o/r/issues/5/comments", 201, json!({"id": 50}));
    let question = Question {
        id: "q-5-1".into(),
        text: "Ask @everyone?".into(),
        options: vec!["yes".into()],
    };
    assert_eq!(github.post_question(&id(), &question).expect("posted"), 50);
    let body = server.requests("POST /repos/o/r/issues/5/comments")[0].body["body"]
        .as_str()
        .expect("text")
        .to_string();
    assert!(body.contains("@boss") && !body.contains("@everyone") && body.contains("1. yes"));
}

#[test]
fn ci_and_a_listed_review_are_work() {
    let (server, mut github, _dir) = world();
    server.on(
        "GET /repos/o/r/pulls/3",
        200,
        json!({"state": "open", "merged": false, "head": {"sha": "abc"}}),
    );
    server.on(
        "GET /repos/o/r/pulls/3/reviews",
        200,
        json!([{"id": 1, "user": {"id": 99}, "state": "CHANGES_REQUESTED"}]),
    );
    server.on(
        "GET /repos/o/r/commits/abc/status",
        200,
        json!({"statuses": []}),
    );
    let run = |status: &str, conclusion: &str| json!({"name": "ci-ok", "status": status, "conclusion": conclusion, "output": {"summary": "boom"}});
    server.on(
        "GET /repos/o/r/commits/abc/check-runs",
        200,
        json!({"check_runs": [run("in_progress", ""), run("completed", "failure")]}),
    );
    assert_eq!(
        github.pr_state(&id(), 3).expect("read"),
        PrState::Open { work: None },
        "CI still runs"
    );

    let (server2, mut github, _dir) = world();
    server2.on(
        "GET /repos/o/r/pulls/3",
        200,
        json!({"state": "open", "merged": false, "head": {"sha": "abc"}}),
    );
    server2.on(
        "GET /repos/o/r/pulls/3/reviews",
        200,
        json!([{"id": 4, "user": {"id": 7}, "state": "CHANGES_REQUESTED", "body": "rename it"}]),
    );
    server2.on("GET /repos/o/r/pulls/3/comments", 200, json!([]));
    let PrState::Open { work: Some(work) } = github.pr_state(&id(), 3).expect("read") else {
        panic!("work expected");
    };
    assert_eq!(
        (work.id.as_str(), work.text.as_str()),
        ("review-4", "rename it")
    );
}

#[test]
fn a_pull_request_is_opened_as_a_draft_labelled_and_marked_ready() {
    let (server, mut github, _dir) = world();
    server.on(
        "GET /repos/o/r/pulls?state=open&head=o:agent/5-do-it",
        200,
        json!([]),
    );
    server.on(
        "GET /repos/o/r/issues/5",
        200,
        json!({"body": "**Hardware test** (steps):\nnone"}),
    );
    server.on(
        "POST /repos/o/r/pulls",
        201,
        json!({"number": 30, "draft": true, "node_id": "PR_1"}),
    );
    server.on("POST /repos/o/r/issues/30/labels", 200, json!([]));
    server.on("POST /graphql", 200, json!({"data": {}}));
    let pr = PullRequest {
        branch: "agent/5-do-it".into(),
        title: "fix: it".into(),
        body: "Done.\n\n🤖 Generated with [Claude Code](https://claude.com/claude-code)".into(),
    };
    assert_eq!(github.open_pr(&id(), &pr).expect("opened"), 30);
    let sent = server.requests("POST /repos/o/r/pulls")[0].body.clone();
    let body = sent["body"].as_str().expect("text");
    assert!(
        body.contains("Closes #5") && body.contains("## Hardware test") && !body.contains("Claude")
    );
    assert_eq!(
        (sent["draft"].clone(), sent["base"].clone()),
        (json!(true), json!("develop"))
    );
    assert_eq!(server.requests("POST /graphql").len(), 1);
}

#[test]
fn the_labels_follow_the_state_and_the_mark_stays() {
    let (server, mut github, _dir) = world();
    server.on(
        "GET /repos/o/r/issues/5",
        200,
        issue(&["agent:ready", "agent:working"]),
    );
    server.on("POST /repos/o/r/issues/5/labels", 200, json!([]));
    server.on(
        "DELETE /repos/o/r/issues/5/labels/agent:working",
        200,
        json!([]),
    );
    github.set_state_label(&id(), Label::Blocked).expect("set");
    assert_eq!(
        server.requests("POST /repos/o/r/issues/5/labels")[0].body,
        json!({"labels": ["agent:blocked"]})
    );
    assert_eq!(server.requests("DELETE").len(), 1);
}

#[test]
fn another_repository_and_a_plain_http_address_are_refused() {
    let (_server, mut github, dir) = world();
    let mut other = id();
    other.repository = "someone/else".into();
    assert!(github.issue(&other).is_err());
    assert!(GitHub::new(config("http://example.org", &dir), &pem()).is_err());
}

#[test]
fn held_paths() {
    let extra = vec!["scripts/firewall/".to_string()];
    for held in [
        ".github/workflows/ci.yml",
        "web/.claude/x",
        "CLAUDE.md",
        "packages/claude.MD",
        "scripts/firewall/a",
    ] {
        assert!(is_held(held, &extra), "{held}");
    }
    for free in ["docs/github.md", "scripts/firewall-notes", "src/claude.rs"] {
        assert!(!is_held(free, &extra), "{free}");
    }
}

/// `git` in a folder, for the set-up of a test.
fn git(folder: &std::path::Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .args(["-c", "user.name=t", "-c", "user.email=t@example.org", "-C"])
        .arg(folder)
        .args(args)
        .output()
        .expect("git");
    assert!(
        out.status.success(),
        "{args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// A remote with a `develop`, and a clone of it on the task's branch: what a task VM holds.
fn repositories(dir: &Dir) -> (PathBuf, PathBuf) {
    let remote = dir.0.join("remotes/o/r.git");
    let work = dir.0.join("work");
    std::fs::create_dir_all(&remote).expect("folder");
    std::fs::create_dir_all(&work).expect("folder");
    git(&remote, &["init", "--bare", "--quiet", "-b", "develop"]);
    git(&work, &["init", "--quiet", "-b", "develop"]);
    std::fs::write(work.join("a"), "1").expect("write");
    git(&work, &["add", "a"]);
    git(&work, &["commit", "--quiet", "-m", "first"]);
    git(
        &work,
        &["push", "--quiet", remote.to_str().expect("path"), "develop"],
    );
    git(&work, &["checkout", "--quiet", "-b", "agent/5-do-it"]);
    (remote, work)
}

fn commit(work: &std::path::Path, file: &str, message: &str) {
    let path = work.join(file);
    std::fs::create_dir_all(path.parent().expect("parent")).expect("folder");
    std::fs::write(&path, message).expect("write");
    git(work, &["add", "-f", file]);
    git(work, &["commit", "--quiet", "-m", message]);
}

fn bundle(dir: &Dir, work: &std::path::Path, refs: &[&str]) -> String {
    let file = dir.0.join("t.bundle");
    let mut args = vec!["bundle", "create", file.to_str().expect("path")];
    args.extend_from_slice(refs);
    git(work, &args);
    file.to_string_lossy().into_owned()
}

#[test]
fn a_clean_bundle_is_pushed_and_the_token_does_not_stay() {
    let (_server, mut github, dir) = world();
    let (remote, work) = repositories(&dir);
    commit(&work, "b", "feat: b");
    let file = bundle(&dir, &work, &["develop..agent/5-do-it"]);
    let pushed = push(&mut github, &dir, &file, None).expect("push");
    assert_eq!(pushed, Push::Done);
    assert_eq!(
        git(&remote, &["rev-parse", "agent/5-do-it"]),
        git(&work, &["rev-parse", "HEAD"])
    );
    assert!(!dir.0.join("git/auth").exists());
}

#[test]
fn a_bundle_that_breaks_a_rule_is_not_pushed() {
    let (_server, mut github, dir) = world();
    let (remote, work) = repositories(&dir);
    commit(
        &work,
        "b",
        "feat: b\n\nCo-Authored-By: Claude <x@example.org>",
    );
    let file = bundle(&dir, &work, &["develop..agent/5-do-it"]);
    assert!(matches!(
        push(&mut github, &dir, &file, None),
        Ok(Push::Refused(_))
    ));
    // another branch beside the task's
    git(&work, &["branch", "other"]);
    let file = bundle(&dir, &work, &["develop..agent/5-do-it", "other"]);
    assert!(matches!(
        push(&mut github, &dir, &file, None),
        Ok(Push::Refused(_))
    ));
    assert!(git(&remote, &["branch", "--list", "agent/*"]).is_empty());
}

#[test]
fn a_held_path_needs_the_release_of_that_head_also_when_taken_back() {
    let (_server, mut github, dir) = world();
    let (remote, work) = repositories(&dir);
    commit(&work, ".github/workflows/x.yml", "ci");
    git(&work, &["rm", "--quiet", ".github/workflows/x.yml"]);
    git(&work, &["commit", "--quiet", "-m", "take it back"]);
    commit(&work, "c", "feat: c");
    let file = bundle(&dir, &work, &["develop..agent/5-do-it"]);
    let Push::Held { head, paths } = push(&mut github, &dir, &file, None).expect("read") else {
        panic!("held expected");
    };
    assert_eq!(paths, vec![".github/workflows/x.yml"]);
    let other = push(&mut github, &dir, &file, Some("0000")).expect("read");
    assert!(matches!(other, Push::Held { .. }));
    assert_eq!(
        push(&mut github, &dir, &file, Some(&head)).expect("push"),
        Push::Done
    );
    assert_eq!(git(&remote, &["rev-parse", "agent/5-do-it"]), head);
}

#[test]
fn a_branch_a_person_added_to_is_never_forced() {
    let (_server, mut github, dir) = world();
    let (remote, work) = repositories(&dir);
    commit(&work, "b", "feat: b");
    git(
        &work,
        &[
            "push",
            "--quiet",
            remote.to_str().expect("path"),
            "agent/5-do-it",
        ],
    );
    git(
        &work,
        &["commit", "--quiet", "--amend", "-m", "feat: b, rewritten"],
    );
    let file = bundle(&dir, &work, &["develop..agent/5-do-it"]);
    assert!(push(&mut github, &dir, &file, None).is_err());
}

#[test]
fn a_held_path_added_by_the_merge_commit_itself_is_found() {
    let (_server, mut github, dir) = world();
    let (_remote, work) = repositories(&dir);
    commit(&work, "b", "feat: b");
    git(&work, &["checkout", "--quiet", "-b", "side", "develop"]);
    commit(&work, "c", "feat: c");
    git(&work, &["checkout", "--quiet", "agent/5-do-it"]);
    git(&work, &["merge", "--quiet", "--no-commit", "side"]);
    commit(&work, ".github/x", "merge");
    let file = bundle(&dir, &work, &["develop..agent/5-do-it"]);
    let pushed = push(&mut github, &dir, &file, None).expect("read");
    assert!(matches!(pushed, Push::Held { paths, .. } if paths == [".github/x"]));
}

/// The push of the task's branch, which started from the first commit of `develop`.
fn push(github: &mut GitHub, dir: &Dir, file: &str, released: Option<&str>) -> Result<Push, Error> {
    let base = git(&dir.0.join("remotes/o/r.git"), &["rev-parse", "develop"]);
    github.push_bundle(&id(), "agent/5-do-it", &base, file, released)
}

#[test]
fn the_source_is_a_bundle_that_clones_and_a_push_must_descend_from_it() {
    let (_server, mut github, dir) = world();
    let (remote, work) = repositories(&dir);
    let source = github.source(&id()).expect("source");
    assert_eq!(source.base, git(&remote, &["rev-parse", "develop"]));
    let clone = dir.0.join("clone");
    git(
        &dir.0,
        &[
            "clone",
            "--quiet",
            &source.bundle,
            clone.to_str().expect("path"),
        ],
    );
    assert_eq!(git(&clone, &["rev-parse", "HEAD"]), source.base);
    commit(&work, "b", "feat: b");
    let file = bundle(&dir, &work, &["develop..agent/5-do-it"]);
    let elsewhere = github
        .push_bundle(&id(), "agent/5-do-it", "1111111", &file, None)
        .expect("read");
    assert!(matches!(elsewhere, Push::Refused(_)));
}
