//! The adapter against a stand-in VM: a folder of this machine. `git`, `cat` and the other file commands really run, on paths
//! below that folder; `systemd-run`, `systemctl` and `claude` are played by the test.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use serde_json::{Value, json};

use super::*;

#[derive(Default)]
struct State {
    /// name -> running
    vms: BTreeMap<String, bool>,
    /// The `systemd-run` commands.
    launches: Vec<Vec<String>>,
    active: bool,
    /// Every `incus` command, as one line.
    calls: Vec<String>,
    signed_in: bool,
    broken_build: bool,
    /// A guest that does not act on the request to shut down.
    deaf: bool,
    free_memory: Option<u64>,
    /// What `incus query` answers, kept up to date by the commands that change it.
    api: BTreeMap<String, Value>,
}

#[derive(Clone)]
struct Fake {
    root: PathBuf,
    state: Arc<Mutex<State>>,
}

impl Fake {
    fn inside(&self, path: &str) -> String {
        let mut path = path.to_string();
        for top in ["/srv/task", "/var/lib/agent", "/etc/claude-code"] {
            path = path.replace(top, &format!("{}{top}", self.root.display()));
        }
        path
    }

    fn command(&self, command: &[&str]) -> Output {
        let done = |code, out: &str| Output {
            code,
            out: out.as_bytes().to_vec(),
        };
        let mut state = self.state.lock().expect("lock");
        match command {
            ["true"] | ["chown", ..] => done(0, ""),
            // the swap file: never run on this machine
            ["sh", "-c", ..] => done(0, ""),
            // never run on this machine
            ["sh", script] => done(
                i32::from(state.broken_build && script.starts_with("/root/")),
                "",
            ),
            ["systemctl", "restart", ..] => done(0, ""),
            ["systemctl", "stop", ..] => {
                let was = std::mem::take(&mut state.active);
                done(if was { 0 } else { 5 }, "")
            }
            ["systemctl", ..] if state.active => done(0, "active\n"),
            ["systemctl", ..] => done(3, "inactive\n"),
            ["systemd-run", ..] => {
                state
                    .launches
                    .push(command.iter().map(|s| (*s).to_string()).collect());
                state.active = true;
                done(0, "")
            }
            ["env", _, "claude", "auth", "status"] => done(i32::from(!state.signed_in), ""),
            [program, args @ ..] => {
                let out = Command::new(program)
                    .args(args.iter().map(|a| self.inside(a)))
                    .env("GIT_CONFIG_GLOBAL", "/dev/null")
                    .output()
                    .expect("runs");
                Output {
                    code: out.status.code().unwrap_or(-1),
                    out: out.stdout,
                }
            }
            [] => done(1, ""),
        }
    }
}

impl Fake {
    fn put(&self, path: &str, value: Value) {
        self.state
            .lock()
            .expect("lock")
            .api
            .insert(path.into(), value);
    }
}

impl Host for Fake {
    fn free_memory(&mut self) -> Option<u64> {
        self.state.lock().expect("lock").free_memory
    }

    fn incus(&mut self, args: &[&str], max: u64) -> Result<Output, Error> {
        self.state.lock().expect("lock").calls.push(args.join(" "));
        let ok = |out: String| Output {
            code: 0,
            out: out.into_bytes(),
        };
        let mut out = match args {
            ["query", path] => match self.state.lock().expect("lock").api.get(*path) {
                Some(v) => ok(v.to_string()),
                None => Output {
                    code: 1,
                    out: Vec::new(),
                },
            },
            ["query", "-X", "PATCH" | "PUT", "-d", body, path] => {
                let body: Value = serde_json::from_str(body).expect("json");
                self.state
                    .lock()
                    .expect("lock")
                    .api
                    .insert((*path).into(), body);
                ok(String::new())
            }
            ["network", "create", name, ..] => {
                self.put(&format!("/1.0/networks/{name}"), json!({"config": {}}));
                ok(String::new())
            }
            ["network", "set", name, pair] => {
                let (key, value) = pair.split_once('=').expect("pair");
                let mut state = self.state.lock().expect("lock");
                state
                    .api
                    .get_mut(&format!("/1.0/networks/{name}"))
                    .expect("made")["config"][key] = value.into();
                ok(String::new())
            }
            ["network", "acl", "create", name] => {
                self.put(&format!("/1.0/network-acls/{name}"), json!({}));
                ok(String::new())
            }
            ["storage", "volume", "create", pool, name, ..] => {
                self.put(
                    &format!("/1.0/storage-pools/{pool}/volumes/custom/{name}"),
                    json!({}),
                );
                ok(String::new())
            }
            ["profile", "create", name] => {
                self.put(
                    &format!("/1.0/profiles/{name}"),
                    json!({"config": {}, "devices": {}}),
                );
                ok(String::new())
            }
            ["config", ..] => ok(String::new()),
            ["publish", vm, "--alias", alias, "--reuse"] => {
                assert!(
                    !self.state.lock().expect("lock").vms[*vm],
                    "published while stopped"
                );
                self.put(&format!("/1.0/images/aliases/{alias}"), json!({}));
                ok(String::new())
            }
            ["list", _, _, _, columns] => {
                let state = self.state.lock().expect("lock");
                ok(state
                    .vms
                    .iter()
                    .map(|(n, on)| match *columns {
                        "n" => format!("{n}\n"),
                        _ => format!("{n},{}\n", if *on { "RUNNING" } else { "STOPPED" }),
                    })
                    .collect())
            }
            ["init", _, vm, ..] => {
                self.state
                    .lock()
                    .expect("lock")
                    .vms
                    .insert((*vm).into(), false);
                ok(String::new())
            }
            ["stop", _, "--timeout", _] if self.state.lock().expect("lock").deaf => Output {
                code: 1,
                out: Vec::new(),
            },
            ["start", vm]
            | ["stop", vm]
            | ["stop", vm, "--timeout", _]
            | ["stop", vm, "--force"] => {
                let mut state = self.state.lock().expect("lock");
                state.vms.insert((*vm).into(), args[0] == "start");
                // the one unit flag stands for the other VMs: the sign-in VM runs none, and stopping it ends none
                if args[0] == "stop" && *vm != "agent-signin" {
                    state.active = false;
                }
                ok(String::new())
            }
            ["delete", _, vm] => {
                self.state.lock().expect("lock").vms.remove(*vm);
                ok(String::new())
            }
            ["file", "push", .., from, to] => {
                let path = to.find('/').map(|at| &to[at..]).expect("a path");
                // as Linux does: the file of a program that runs cannot be written over
                if path == "/usr/local/bin/agents" && self.state.lock().expect("lock").active {
                    return Ok(Output {
                        code: 1,
                        out: Vec::new(),
                    });
                }
                // always below the stand-in's folder, whatever the path: a test never writes to this machine
                let to = self.root.join(path.trim_start_matches('/'));
                std::fs::create_dir_all(to.parent().expect("parent")).expect("folder");
                std::fs::copy(from, to).expect("copy");
                ok(String::new())
            }
            ["exec", ..] => {
                let at = args.iter().position(|a| *a == "--").expect("a command");
                self.command(&args[at + 1..])
            }
            _ => panic!("unknown: {args:?}"),
        };
        out.out.truncate(usize::try_from(max).expect("fits"));
        Ok(out)
    }

    fn incus_to_file(&mut self, args: &[&str], file: &Path, max: u64) -> Result<bool, Error> {
        let out = self.incus(args, u64::from(u32::MAX))?;
        let whole = out.out.len() as u64 <= max;
        std::fs::write(file, &out.out).expect("write");
        Ok(whole)
    }
}

struct World {
    runtime: VmRuntime<Fake>,
    fake: Fake,
    dir: PathBuf,
}

impl Drop for World {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn git(folder: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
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

const SESSION: &str = "0b8e5c2a-0000-4000-8000-000000000001";

impl World {
    fn new() -> (Self, Start) {
        static N: AtomicUsize = AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "agents-vm-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let origin = dir.join("origin");
        std::fs::create_dir_all(&origin).expect("folder");
        git(&origin, &["init", "--quiet", "-b", "develop"]);
        std::fs::write(origin.join("a"), "1").expect("write");
        git(&origin, &["add", "a"]);
        git(&origin, &["commit", "--quiet", "-m", "first"]);
        let source = dir.join("source.bundle");
        git(
            &origin,
            &[
                "bundle",
                "create",
                "--quiet",
                source.to_str().expect("path"),
                "HEAD",
                "develop",
            ],
        );
        let fake = Fake {
            root: dir.join("vm"),
            state: Arc::default(),
        };
        fake.state.lock().expect("lock").signed_in = true;
        let config = Config {
            image: "agents".into(),
            profile: "agents".into(),
            signin_vm: "agent-signin".into(),
            cpus: 4,
            memory: "8GiB".into(),
            swap_gib: 4,
            disk: "80GiB".into(),
            pool: "default".into(),
            uid: 1000,
            gid: 100,
            home: "/home/agent".into(),
            claude_config_dir: "/var/lib/claude".into(),
            model: Some("sonnet".into()),
            effort: None,
            allow: vec!["Bash(cargo *)".into()],
            state_dir: dir.join("state"),
            max_bundle: 1 << 20,
            boot_wait: Duration::ZERO,
        };
        let start = Start {
            session_id: SESSION.into(),
            vm: "agent-t1".into(),
            prompt: "Do the issue. --dangerously".into(),
            source: source.to_string_lossy().into_owned(),
            base: git(&origin, &["rev-parse", "HEAD"]),
            branch: "agent/5-do-it".into(),
        };
        let runtime = VmRuntime::new(config, fake.clone()).expect("runtime");
        (Self { runtime, fake, dir }, start)
    }

    fn vm(&self, path: &str) -> PathBuf {
        PathBuf::from(self.fake.inside(path))
    }

    /// The process ends, with this as its last line.
    fn turn_ends(&self, last: &str) {
        self.fake.state.lock().expect("lock").active = false;
        let path = self.vm(EVENTS);
        let mut data = std::fs::read_to_string(&path).unwrap_or_default();
        data.push_str(last);
        data.push('\n');
        std::fs::write(path, data).expect("events");
    }

    fn commit(&self) {
        let repo = self.vm(REPO);
        std::fs::write(repo.join("b"), "2").expect("write");
        git(&repo, &["add", "b"]);
        git(&repo, &["commit", "--quiet", "-m", "feat: b"]);
    }

    fn launches(&self) -> Vec<Vec<String>> {
        self.fake.state.lock().expect("lock").launches.clone()
    }
}

const DONE: &str = r#"{"type":"result","subtype":"success","is_error":false}"#;

#[test]
fn a_start_prepares_the_branch_and_launches_once_without_issue_text_in_the_command() {
    let (mut w, start) = World::new();
    assert_eq!(w.runtime.status(SESSION).expect("status"), Status::Missing);
    w.runtime.start(&start).expect("start");
    w.runtime.start(&start).expect("again");
    assert_eq!(w.launches().len(), 1);
    let command = w.launches()[0].join(" ");
    assert!(command.contains("-p --session-id 0b8e5c2a") && command.contains("--model sonnet"));
    assert!(!command.contains("Do the issue"));
    assert_eq!(
        git(&w.vm(REPO), &["branch", "--show-current"]),
        "agent/5-do-it"
    );
    let prompt = std::fs::read_to_string(w.vm(PROMPT)).expect("prompt");
    assert!(prompt.starts_with("Do the issue") && prompt.contains("question.json"));
    let settings =
        std::fs::read_to_string(w.vm("/etc/claude-code/managed-settings.json")).expect("settings");
    assert!(settings.contains("\"defaultMode\":\"dontAsk\"") && settings.contains("Bash(cargo *)"));
    assert!(settings.contains("Edit(//") && settings.contains("CLAUDE.md"));
    assert_eq!(w.runtime.status(SESSION).expect("status"), Status::Running);
}

#[test]
fn a_task_vm_gets_its_swap_after_every_boot() {
    let (mut w, start) = World::new();
    w.runtime.start(&start).expect("start");
    w.runtime.stop(SESSION).expect("stop");
    w.runtime.resume(SESSION, None).expect("resume");
    let calls = w.fake.state.lock().expect("lock").calls.clone();
    let swap: Vec<&String> = calls
        .iter()
        .filter(|c| c.contains("swapon /swapfile"))
        .collect();
    assert_eq!(swap.len(), 2, "{swap:?}");
    assert!(
        swap.iter()
            .all(|c| c.starts_with("exec agent-t1 --user 0 ") && c.ends_with(" sh 4G"))
    );
}

#[test]
fn a_task_waits_while_the_server_has_no_room_for_its_vm() {
    let (mut w, start) = World::new();
    w.fake.state.lock().expect("lock").free_memory = Some(9 << 30);
    let refused = w.runtime.start(&start).expect_err("no room").to_string();
    assert!(refused.contains("9 GiB free, 10 GiB needed"), "{refused}");
    assert!(w.launches().is_empty());
    w.fake.state.lock().expect("lock").free_memory = Some(10 << 30);
    w.fake.put(
        "/1.0/storage-pools/default/resources",
        json!({"space": {"total": 100_u64 << 30, "used": 90_u64 << 30}}),
    );
    let full = w.runtime.start(&start).expect_err("full").to_string();
    assert!(full.contains("nearly full"), "{full}");
    w.fake.put(
        "/1.0/storage-pools/default/resources",
        json!({"space": {"total": 100_u64 << 30, "used": 10_u64 << 30}}),
    );
    w.runtime.start(&start).expect("room");
    assert_eq!(w.launches().len(), 1);
}

#[test]
fn a_vm_that_does_not_shut_down_is_switched_off() {
    let (mut w, start) = World::new();
    w.runtime.start(&start).expect("start");
    w.fake.state.lock().expect("lock").deaf = true;
    w.runtime.stop(SESSION).expect("stop");
    let calls = w.fake.state.lock().expect("lock").calls.clone();
    assert!(calls.iter().any(|c| c == "stop agent-t1 --timeout 90"));
    assert!(calls.iter().any(|c| c == "stop agent-t1 --force"));
    assert_eq!(w.runtime.status(SESSION).expect("status"), Status::Stopped);
}

#[test]
fn finished_work_comes_back_as_a_bundle_of_the_task_branch() {
    let (mut w, start) = World::new();
    w.runtime.start(&start).expect("start");
    w.commit();
    std::fs::write(
        w.vm(OUT).join("pr.json"),
        r#"{"title":"feat: b","body":"adds b"}"#,
    )
    .expect("write");
    w.turn_ends(DONE);
    let Status::Finished {
        bundle,
        title,
        body,
    } = w.runtime.status(SESSION).expect("status")
    else {
        panic!("finished expected");
    };
    assert_eq!((title.as_str(), body.as_str()), ("feat: b", "adds b"));
    let heads = git(&w.dir.join("origin"), &["bundle", "list-heads", &bundle]);
    assert!(heads.ends_with("refs/heads/agent/5-do-it"), "{heads}");
}

#[test]
fn a_question_is_read_and_its_answer_is_delivered_once() {
    let (mut w, start) = World::new();
    w.runtime.start(&start).expect("start");
    std::fs::write(
        w.vm(OUT).join("question.json"),
        r#"{"text":"Which?","options":["a","b"]}"#,
    )
    .expect("write");
    w.turn_ends(DONE);
    assert_eq!(
        w.runtime.status(SESSION).expect("status"),
        Status::Asked {
            text: "Which?".into(),
            options: vec!["a".into(), "b".into()]
        }
    );
    w.runtime.stop(SESSION).expect("stop");
    assert_eq!(w.runtime.status(SESSION).expect("status"), Status::Stopped);
    let answer = Message {
        id: "q-1-1".into(),
        text: "take a".into(),
    };
    w.runtime.resume(SESSION, Some(&answer)).expect("resume");
    w.runtime.resume(SESSION, Some(&answer)).expect("again");
    assert_eq!(w.launches().len(), 2);
    assert!(w.launches()[1].join(" ").contains("-p --resume 0b8e5c2a"));
    assert!(
        std::fs::read_to_string(w.vm(PROMPT))
            .expect("prompt")
            .starts_with("take a")
    );
    assert!(!w.vm(OUT).join("question.json").exists());
}

#[test]
fn an_old_result_does_not_end_the_next_turn() {
    let (mut w, start) = World::new();
    w.runtime.start(&start).expect("start");
    w.commit();
    w.turn_ends(DONE);
    assert!(matches!(
        w.runtime.status(SESSION).expect("status"),
        Status::Finished { .. }
    ));
    w.runtime.resume(SESSION, None).expect("resume");
    w.fake.state.lock().expect("lock").active = false;
    assert_eq!(w.runtime.status(SESSION).expect("status"), Status::Stopped);
}

#[test]
fn a_limit_is_reported_and_a_session_that_keeps_failing_is_given_up() {
    let (mut w, start) = World::new();
    w.runtime.start(&start).expect("start");
    w.turn_ends(r#"{"type":"result","subtype":"success","is_error":true,"api_error_status":429}"#);
    assert_eq!(
        w.runtime.status(SESSION),
        Err(Error::Limit { reset_at: None })
    );
    for _ in 0..2 {
        w.runtime.resume(SESSION, None).expect("resume");
        w.turn_ends(r#"{"type":"result","subtype":"error_during_execution","is_error":true}"#);
        assert_eq!(w.runtime.status(SESSION).expect("status"), Status::Stopped);
        assert_eq!(
            w.runtime.status(SESSION).expect("counted once"),
            Status::Stopped
        );
    }
    assert!(matches!(
        w.runtime.resume(SESSION, None),
        Err(Error::Crashed(_))
    ));
}

#[test]
fn events_are_read_from_an_offset_in_whole_lines() {
    let (mut w, start) = World::new();
    w.runtime.start(&start).expect("start");
    let line = r#"{"type":"assistant","message":{"content":[{"type":"tool_use","name":"Edit","input":{}}]}}"#;
    std::fs::write(w.vm(EVENTS), format!("{line}\n{{\"type\":")).expect("events");
    let read = w.runtime.events(SESSION, 0).expect("events");
    assert_eq!(read.events.len(), 1);
    assert_eq!(read.offset, line.len() as u64 + 1);
    assert!(
        w.runtime
            .events(SESSION, read.offset)
            .expect("events")
            .events
            .is_empty()
    );
}

#[test]
fn the_fingerprint_changes_with_a_file_and_only_task_vms_are_deleted() {
    let (mut w, start) = World::new();
    w.runtime.start(&start).expect("start");
    let before = w.runtime.fingerprint(SESSION).expect("print");
    assert_eq!(w.runtime.fingerprint(SESSION).expect("print"), before);
    std::fs::write(w.vm(REPO).join("a"), "changed").expect("write");
    assert_ne!(w.runtime.fingerprint(SESSION).expect("print"), before);
    w.fake
        .state
        .lock()
        .expect("lock")
        .vms
        .insert("important".into(), true);
    assert_eq!(w.runtime.vms().expect("vms"), vec!["agent-t1"]);
    assert!(w.runtime.delete_vm("important").is_err());
    w.runtime.delete_vm("agent-t1").expect("deleted");
    assert_eq!(w.runtime.status(SESSION).expect("status"), Status::Missing);
}

fn network(w: &World) -> Network {
    let program = w.dir.join("agents");
    std::fs::write(&program, "program").expect("write");
    Network {
        uplink: "br-home".into(),
        pool: "apps".into(),
        proxy_image: "proxy".into(),
        program: program.to_string_lossy().into_owned(),
        hosts: vec!["github.com".into()],
    }
}

#[test]
fn ready_needs_a_closed_network_the_sign_in_vm_and_a_login() {
    let (mut w, _start) = World::new();
    assert!(
        matches!(w.runtime.ready(), Err(Error::Other(_))),
        "no network"
    );
    let network = network(&w);
    w.runtime.setup(&network).expect("setup");
    w.runtime.setup(&network).expect("again");
    w.runtime.verify().expect("as made");
    assert_eq!(w.runtime.ready(), Err(Error::Auth));
    w.fake
        .state
        .lock()
        .expect("lock")
        .vms
        .insert("agent-signin".into(), false);
    assert_eq!(w.runtime.ready(), Ok(()));
    let running = |w: &World| w.fake.state.lock().expect("lock").vms["agent-signin"];
    assert!(!running(&w), "stopped again");
    let start = |w: &World| {
        let mut state = w.fake.state.lock().expect("lock");
        state.vms.insert("agent-signin".into(), true);
    };
    start(&w);
    assert_eq!(w.runtime.ready(), Ok(()));
    assert!(running(&w), "one that already ran stays");
    w.fake.state.lock().expect("lock").signed_in = false;
    assert_eq!(w.runtime.ready(), Err(Error::Auth));
    assert!(running(&w), "also then");
    w.fake
        .state
        .lock()
        .expect("lock")
        .vms
        .insert("agent-signin".into(), false);
    assert_eq!(w.runtime.ready(), Err(Error::Auth));
    assert!(!running(&w), "stopped after a failed check too");
}

#[test]
fn the_image_is_built_in_a_vm_of_its_own_that_goes_again() {
    let (mut w, _start) = World::new();
    w.runtime.build_image("br-home", "apps").expect("built");
    w.runtime.build_image("br-home", "apps").expect("and again");
    let alias = format!("/1.0/images/aliases/{}", w.runtime.config.image);
    {
        let state = w.fake.state.lock().expect("lock");
        assert!(state.api.contains_key(&alias), "published");
        assert!(!state.vms.contains_key("agents-build"), "removed");
    }
    w.fake.state.lock().expect("lock").broken_build = true;
    assert!(w.runtime.build_image("br-home", "apps").is_err());
    let state = w.fake.state.lock().expect("lock");
    assert!(!state.vms["agents-build"], "kept for a look, stopped");
}

#[test]
fn the_sign_in_vm_is_made_only_in_a_closed_network() {
    let (mut w, _start) = World::new();
    assert!(w.runtime.sign_in_vm().is_err(), "no network");
    assert!(
        !w.fake
            .state
            .lock()
            .expect("lock")
            .vms
            .contains_key("agent-signin")
    );
    let network = network(&w);
    w.runtime.setup(&network).expect("setup");
    assert_eq!(w.runtime.sign_in_vm().expect("made"), "agent-signin");
    assert!(
        w.fake.state.lock().expect("lock").vms["agent-signin"],
        "runs for the person"
    );
}

type Change = fn(&mut Value);

#[test]
fn setup_writes_the_profile_once_and_in_one_step() {
    let (mut w, _start) = World::new();
    let network = network(&w);
    w.runtime.setup(&network).expect("setup");
    w.runtime.setup(&network).expect("again");
    let calls = w.fake.state.lock().expect("lock").calls.clone();
    let writes = calls
        .iter()
        .filter(|c| c.contains("PUT") && c.contains("/1.0/profiles/agents"))
        .count();
    assert_eq!(writes, 1);
    assert!(!calls.iter().any(|c| c.contains("profile device")));
}

#[test]
fn any_change_of_the_network_stops_the_agents() {
    let changes: [(&str, Change); 6] = [
        ("/1.0/networks/agentsbr0", |v| {
            v["config"]["ipv4.nat"] = "true".into()
        }),
        ("/1.0/networks/agentsbr0", |v| {
            v["config"]["raw.dnsmasq"] = Value::Null
        }),
        ("/1.0/network-acls/agents-vms", |v| {
            let extra = json!({"action": "allow", "destination": "192.168.0.0/16"});
            v["egress"].as_array_mut().expect("rules").push(extra);
        }),
        ("/1.0/profiles/agents", |v| {
            v["devices"]["eth0"]["security.port_isolation"] = "false".into()
        }),
        (
            "/1.0/profiles/agents",
            |v| v["devices"]["media"] = json!({"type": "disk", "source": "/bulk", "path": "/mnt"}),
        ),
        ("/1.0/profiles/agents", |v| {
            v["config"]["security.nesting"] = "true".into()
        }),
    ];
    for (path, change) in changes {
        let (mut w, _start) = World::new();
        let network = network(&w);
        w.runtime.setup(&network).expect("setup");
        change(
            w.fake
                .state
                .lock()
                .expect("lock")
                .api
                .get_mut(path)
                .expect("made"),
        );
        assert!(matches!(w.runtime.ready(), Err(Error::Other(_))), "{path}");
    }
}
