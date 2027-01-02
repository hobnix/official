//! The runtime adapter (ADR 0053, 0055; hobnix/core#1376): one Claude Code session per task, in an Incus VM of its own.
//!
//! The server sends the source in as a git bundle and takes a bundle out. **No GitHub credential goes into the VM**, and the
//! program never reads the Claude login: it asks `claude auth status` in the sign-in VM. No value from the VM or from an issue
//! goes into a command line; the prompt is a file.
//!
//! The image is not here: the adapter expects one with `claude` and `git`. The network and the profile are made by `setup`
//! and checked by `verify` before every look at the sign-in (V6, V7).

mod host;
mod image;
mod network;
mod record;
mod settings;
mod stream;

use std::path::PathBuf;
use std::time::Duration;

use agents_runtime::{Error, Events, Message, Runtime, Start, Status};
use serde_json::Value;

pub use crate::host::{Host, Incus, Output};
pub use crate::network::{Network, proxy_url};
use crate::record::{Record, plain};
use crate::stream::End;

const REPO: &str = "/srv/task/repo";
const SOURCE: &str = "/srv/task/source.bundle";
/// What the session writes for the server: question.json, pr.json, handoff.md.
const OUT: &str = "/var/lib/agent/out";
const EVENTS: &str = "/var/lib/agent/events.jsonl";
const PROMPT: &str = "/var/lib/agent/prompt";
const RESULT: &str = "/var/lib/agent/out/result.bundle";
const UNIT: &str = "agent-session";
const VM_PREFIX: &str = "agent-t";
const MAX_CHUNK: u64 = 4 << 20;
const MAX_END: u64 = 1 << 20;
const MAX_FILE: u64 = 64 * 1024;
/// A session that fails this often in a row is given up: the orchestrator starts a new one.
const MAX_FAILURES: u32 = 2;
/// How long a VM gets to shut down before it is switched off.
const STOP_SECONDS: &str = "90";
/// What stays free on the server beside a new task VM (ADR 0055 V3).
const MEMORY_RESERVE_GIB: u64 = 2;
const DISK_RESERVE_GIB: u64 = 20;
/// Makes the swap file of a task VM (`$1` = its size) and turns it on. Run after every boot: a file that is there is kept.
const SWAP: &str = "set -eu
if swapon --show=NAME --noheadings | grep -qx /swapfile; then exit 0; fi
if [ ! -e /swapfile ]; then
    fallocate -l \"$1\" /swapfile.new
    chmod 600 /swapfile.new
    mkswap /swapfile.new >/dev/null
    mv /swapfile.new /swapfile
fi
swapon /swapfile";

#[derive(Debug, Clone)]
pub struct Config {
    pub image: String,
    /// Incus profiles of a task VM.
    pub profile: String,
    /// The VM in which the person signs in (ADR 0053 R1).
    pub signin_vm: String,
    pub cpus: u32,
    pub memory: String,
    /// Swap file on the disk of a task VM, in GiB; 0 = none.
    pub swap_gib: u32,
    pub disk: String,
    /// The storage pool of the task VMs, asked for its free space.
    pub pool: String,
    /// The unprivileged user of the VM that Claude runs as.
    pub uid: u32,
    pub gid: u32,
    pub home: String,
    /// The shared volume with the login (R2).
    pub claude_config_dir: String,
    pub model: Option<String>,
    pub effort: Option<String>,
    /// Test runner and build tools the session may call, as permission rules.
    pub allow: Vec<String>,
    pub state_dir: PathBuf,
    pub max_bundle: u64,
    /// How long to wait between two tries while a VM boots.
    pub boot_wait: Duration,
}

pub struct VmRuntime<H> {
    config: Config,
    host: H,
}

#[derive(PartialEq, Eq)]
enum Vm {
    Missing,
    Stopped,
    Running,
}

impl<H: Host> VmRuntime<H> {
    pub fn new(config: Config, host: H) -> Result<Self, Error> {
        std::fs::create_dir_all(&config.state_dir)
            .map_err(|e| Error::Other(format!("state folder: {e}")))?;
        Ok(Self { config, host })
    }

    fn run(&mut self, args: &[&str], max: u64) -> Result<Output, Error> {
        let out = self.host.incus(args, max)?;
        if out.code != 0 {
            // the words of the VM are not passed on
            let verb = args.first().copied().unwrap_or_default();
            return Err(Error::Other(format!(
                "incus {verb} failed (exit {})",
                out.code
            )));
        }
        Ok(out)
    }

    /// A command in the VM, as the unprivileged user or as root.
    fn exec(&mut self, vm: &str, root: bool, command: &[&str], max: u64) -> Result<Output, Error> {
        let (uid, gid) = if root {
            (0, 0)
        } else {
            (self.config.uid, self.config.gid)
        };
        let (uid, gid, home) = (
            uid.to_string(),
            gid.to_string(),
            format!("HOME={}", self.config.home),
        );
        let mut args = vec![
            "exec", vm, "--user", &uid, "--group", &gid, "--env", &home, "--",
        ];
        args.extend_from_slice(command);
        self.host.incus(&args, max)
    }

    fn must(&mut self, vm: &str, root: bool, command: &[&str]) -> Result<Output, Error> {
        let out = self.exec(vm, root, command, MAX_FILE)?;
        if out.code != 0 {
            let program = command.first().copied().unwrap_or_default();
            return Err(Error::Other(format!(
                "{program} failed in {vm} (exit {})",
                out.code
            )));
        }
        Ok(out)
    }

    fn state(&mut self, vm: &str) -> Result<Vm, Error> {
        let list = self
            .run(&["list", "--format", "csv", "-c", "ns"], MAX_CHUNK)?
            .text();
        Ok(list
            .lines()
            .filter_map(|l| l.split_once(','))
            .find(|(name, _)| *name == vm)
            .map_or(Vm::Missing, |(_, state)| {
                if state == "RUNNING" {
                    Vm::Running
                } else {
                    Vm::Stopped
                }
            }))
    }

    /// V3: no task VM is started when the server cannot give it its memory and keep a reserve, or its pool is nearly full. What
    /// cannot be read does not hold a task back.
    fn room_for(&mut self, vm: &str) -> Result<(), Error> {
        if self.state(vm)? == Vm::Running {
            return Ok(());
        }
        let wanted: u64 = self
            .config
            .memory
            .trim_end_matches("GiB")
            .parse()
            .unwrap_or(0);
        let needed = wanted + MEMORY_RESERVE_GIB;
        if let Some(free) = self.host.free_memory().map(|bytes| bytes >> 30)
            && free < needed
        {
            return Err(Error::Other(format!(
                "not enough free memory for a task VM: {free} GiB free, {needed} GiB needed"
            )));
        }
        let path = format!("/1.0/storage-pools/{}/resources", self.config.pool);
        let answer = self.host.incus(&["query", &path], MAX_FILE)?;
        let space: Value = serde_json::from_slice(&answer.out).unwrap_or(Value::Null);
        if let (Some(total), Some(used)) = (
            space["space"]["total"].as_u64(),
            space["space"]["used"].as_u64(),
        ) {
            let free = total.saturating_sub(used) >> 30;
            if free < DISK_RESERVE_GIB {
                return Err(Error::Other(format!(
                    "the storage pool is nearly full: {free} GiB free, {DISK_RESERVE_GIB} GiB needed"
                )));
            }
        }
        Ok(())
    }

    /// Starts an existing VM and waits for its agent.
    fn boot(&mut self, vm: &str) -> Result<(), Error> {
        if self.state(vm)? != Vm::Running {
            self.run(&["start", vm], MAX_FILE)?;
        }
        for _ in 0..90 {
            if self.exec(vm, true, &["true"], MAX_FILE)?.code == 0 {
                return Ok(());
            }
            std::thread::sleep(self.config.boot_wait);
        }
        Err(Error::Other(format!("{vm} does not answer")))
    }

    fn active(&mut self, vm: &str) -> Result<bool, Error> {
        let out = self.exec(vm, true, &["systemctl", "is-active", UNIT], MAX_FILE)?;
        Ok(matches!(out.text().trim(), "active" | "activating"))
    }

    fn size(&mut self, vm: &str, path: &str) -> Result<u64, Error> {
        let out = self.exec(vm, false, &["stat", "-c", "%s", path], MAX_FILE)?;
        Ok(out.text().trim().parse().unwrap_or(0))
    }

    /// The bytes of the event file from `from`, at most `max`.
    fn read_events(&mut self, vm: &str, from: u64, max: u64) -> Result<Vec<u8>, Error> {
        let start = format!("+{}", from.saturating_add(1));
        Ok(self
            .exec(vm, false, &["tail", "-c", &start, EVENTS], max)?
            .out)
    }

    /// Puts a file of the server into the VM.
    fn push(&mut self, vm: &str, from: &str, to: &str, root: bool) -> Result<(), Error> {
        let (uid, gid) = if root {
            (0, 0)
        } else {
            (self.config.uid, self.config.gid)
        };
        let (uid, gid) = (uid.to_string(), gid.to_string());
        let target = format!("{vm}{to}");
        self.run(
            &[
                "file",
                "push",
                "--create-dirs",
                "--uid",
                &uid,
                "--gid",
                &gid,
                "--mode",
                "0644",
                from,
                &target,
            ],
            MAX_FILE,
        )?;
        Ok(())
    }

    fn push_text(&mut self, vm: &str, text: &str, to: &str, root: bool) -> Result<(), Error> {
        let local = self.config.state_dir.join(format!("{}.push", plain(vm)?));
        std::fs::write(&local, text).map_err(|e| Error::Other(format!("{e}")))?;
        let pushed = self.push(vm, &local.to_string_lossy(), to, root);
        let _ = std::fs::remove_file(&local);
        pushed
    }

    fn create(&mut self, vm: &str) -> Result<(), Error> {
        if self.state(vm)? == Vm::Missing {
            let c = &self.config;
            let (cpus, memory, disk) = (
                format!("limits.cpu={}", c.cpus),
                format!("limits.memory={}", c.memory),
                format!("root,size={}", c.disk),
            );
            let (image, profile) = (c.image.clone(), c.profile.clone());
            self.run(
                &[
                    "init", &image, vm, "--vm", "-p", &profile, "-c", &cpus, "-c", &memory, "-d",
                    &disk,
                ],
                MAX_FILE,
            )?;
        }
        self.boot(vm)?;
        self.swap(vm)
    }

    /// Swap inside a task VM (ADR 0055 V3): a build that needs more than the memory limit gets slower instead of being killed.
    fn swap(&mut self, vm: &str) -> Result<(), Error> {
        if self.config.swap_gib == 0 {
            return Ok(());
        }
        let size = format!("{}G", self.config.swap_gib);
        self.must(vm, true, &["sh", "-c", SWAP, "sh", &size])?;
        Ok(())
    }

    /// The clone of `develop` on the task's branch, unless it is there: a second start must not undo work.
    fn prepare(&mut self, start: &Start) -> Result<(), Error> {
        let vm = start.vm.as_str();
        let owner = format!("{}:{}", self.config.uid, self.config.gid);
        for folder in ["/srv/task", "/var/lib/agent", OUT] {
            self.must(vm, true, &["mkdir", "-p", folder])?;
            self.must(vm, true, &["chown", &owner, folder])?;
        }
        let marker = format!("{REPO}/.git/agents-ready");
        if self
            .exec(vm, false, &["test", "-e", &marker], MAX_FILE)?
            .code
            == 0
        {
            return Ok(());
        }
        self.push(vm, &start.source, SOURCE, false)?;
        self.must(vm, false, &["rm", "-rf", REPO])?;
        self.must(vm, false, &["git", "clone", "--quiet", SOURCE, REPO])?;
        self.must(
            vm,
            false,
            &[
                "git",
                "-C",
                REPO,
                "checkout",
                "--quiet",
                "-B",
                &start.branch,
                &start.base,
            ],
        )?;
        self.must(vm, false, &["touch", &marker])?;
        Ok(())
    }

    /// Starts `claude` as a unit of the VM. The prompt is its standard input: no text of an issue is an argument.
    fn launch(&mut self, vm: &str, session: &str, resume: bool, prompt: &str) -> Result<(), Error> {
        let settings = settings::managed(&self.config.allow).to_string();
        self.push_text(
            vm,
            &settings,
            "/etc/claude-code/managed-settings.json",
            true,
        )?;
        self.push_text(vm, prompt, PROMPT, false)?;
        let c = self.config.clone();
        let mut command: Vec<String> = [
            "systemd-run",
            "--quiet",
            "--collect",
            &format!("--unit={UNIT}"),
            &format!("--uid={}", c.uid),
            &format!("--gid={}", c.gid),
            &format!("--working-directory={REPO}"),
            &format!("--property=StandardInput=file:{PROMPT}"),
            &format!("--property=StandardOutput=append:{EVENTS}"),
            &format!("--setenv=HOME={}", c.home),
            &format!("--setenv=CLAUDE_CONFIG_DIR={}", c.claude_config_dir),
            "--setenv=DISABLE_AUTOUPDATER=1",
        ]
        .map(str::to_string)
        .to_vec();
        for name in ["HTTPS_PROXY", "HTTP_PROXY"] {
            command.push(format!("--setenv={name}={}", proxy_url()));
        }
        let flag = if resume { "--resume" } else { "--session-id" };
        command.extend(
            [
                "/bin/sh",
                "-c",
                "exec claude \"$@\"",
                "claude",
                "-p",
                flag,
                session,
                "--output-format",
                "stream-json",
                "--verbose",
                "--permission-mode",
                "dontAsk",
            ]
            .map(str::to_string),
        );
        for (flag, value) in [("--model", &c.model), ("--effort", &c.effort)] {
            if let Some(value) = value {
                command.push(flag.into());
                command.push(value.clone());
            }
        }
        let command: Vec<&str> = command.iter().map(String::as_str).collect();
        self.must(vm, true, &command)?;
        Ok(())
    }

    fn question(&mut self, vm: &str) -> Result<Option<Status>, Error> {
        let path = format!("{OUT}/question.json");
        let out = self.exec(vm, false, &["cat", &path], MAX_FILE)?;
        if out.code != 0 {
            return Ok(None);
        }
        let v: Value = serde_json::from_slice(&out.out).unwrap_or(Value::Null);
        let Some(text) = v["text"].as_str().filter(|t| !t.trim().is_empty()) else {
            return Ok(None);
        };
        Ok(Some(Status::Asked {
            text: text.chars().take(4000).collect(),
            options: v["options"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .take(6)
                .map(|o| o.chars().take(200).collect())
                .collect(),
        }))
    }

    /// The commits of the session as a bundle on the server, if there are any.
    fn finished(&mut self, session: &str, record: &Record) -> Result<Option<Status>, Error> {
        let vm = record.vm.as_str();
        let range = format!("{}..{}", record.base, record.branch);
        if self
            .exec(
                vm,
                false,
                &[
                    "git", "-C", REPO, "bundle", "create", "--quiet", RESULT, &range,
                ],
                MAX_FILE,
            )?
            .code
            != 0
        {
            return Ok(None);
        }
        let file = self
            .config
            .state_dir
            .join(format!("{}.bundle", plain(session)?));
        let (uid, gid) = (self.config.uid.to_string(), self.config.gid.to_string());
        let args = [
            "exec", vm, "--user", &uid, "--group", &gid, "--", "cat", RESULT,
        ];
        let whole = self
            .host
            .incus_to_file(&args, &file, self.config.max_bundle)?;
        // a bundle over the limit is left cut: the check of the bundle refuses it by its size
        if !whole {
            let longer = std::fs::OpenOptions::new()
                .write(true)
                .open(&file)
                .and_then(|f| f.set_len(self.config.max_bundle + 1));
            longer.map_err(|e| Error::Other(format!("{e}")))?;
        }
        let path = format!("{OUT}/pr.json");
        let out = self.exec(vm, false, &["cat", &path], MAX_FILE)?;
        let v: Value = serde_json::from_slice(&out.out).unwrap_or(Value::Null);
        let title = v["title"].as_str().filter(|t| !t.trim().is_empty());
        Ok(Some(Status::Finished {
            bundle: file.to_string_lossy().into_owned(),
            title: title.unwrap_or(&record.branch).chars().take(200).collect(),
            body: v["body"]
                .as_str()
                .unwrap_or_default()
                .chars()
                .take(20_000)
                .collect(),
        }))
    }

    fn record(&self, session: &str) -> Result<Option<Record>, Error> {
        Record::load(&self.config.state_dir, session)
    }

    /// Only the exit status is read: 0 signed in, 1 not.
    fn signed_in(&mut self, vm: &str) -> Result<(), Error> {
        let dir = format!("CLAUDE_CONFIG_DIR={}", self.config.claude_config_dir);
        let command = ["env", &dir, "claude", "auth", "status"];
        match self.exec(vm, false, &command, MAX_FILE)?.code {
            0 => Ok(()),
            1 => Err(Error::Auth),
            code => Err(Error::Other(format!("claude auth status: exit {code}"))),
        }
    }
}

/// What every prompt ends with: where the session writes, so that the server finds it (R13, R14).
fn instructions(branch: &str) -> String {
    format!(
        "\n\nHow to work here:\n\
         - Commit your work on the branch {branch}. You cannot push; the server takes the commits.\n\
         - To ask the owner, write {OUT}/question.json as {{\"text\": \"...\", \"options\": [\"...\"]}} and end your turn.\n\
         - When the work is done and committed, write {OUT}/pr.json as {{\"title\": \"...\", \"body\": \"...\"}} and end your turn.\n\
         - Keep {OUT}/handoff.md up to date: objective, done, state, files, remaining, blockers, decisions, tests run, next step.\n"
    )
}

impl<H: Host> Runtime for VmRuntime<H> {
    fn ready(&mut self) -> Result<(), Error> {
        // before anything boots: no VM of the agents runs on a network that is not closed
        self.verify()?;
        let vm = self.config.signin_vm.clone();
        let before = self.state(&vm)?;
        if before == Vm::Missing {
            return Err(Error::Auth);
        }
        let checked = self.boot(&vm).and_then(|()| self.signed_in(&vm));
        // it takes memory only for the check; one that already ran is left alone: a person may be signing in there
        if before == Vm::Stopped {
            let stopped = self.stop_vm(&vm);
            return checked.and(stopped);
        }
        checked
    }

    fn start(&mut self, start: &Start) -> Result<(), Error> {
        plain(&start.vm)?;
        let allowed = |s: &str| {
            !s.is_empty()
                && !s.starts_with('-')
                && s.chars()
                    .all(|c| c.is_ascii_alphanumeric() || "-/_".contains(c))
        };
        if !allowed(&start.branch) || !allowed(&start.base) {
            return Err(Error::Other("not a branch or commit".into()));
        }
        let mut record = self.record(&start.session_id)?.unwrap_or_default();
        record.vm = start.vm.clone();
        record.branch = start.branch.clone();
        record.base = start.base.clone();
        record.save(&self.config.state_dir, &start.session_id)?;
        self.room_for(&start.vm)?;
        self.create(&start.vm)?;
        // the unit may run, or have run, while the record does not know it yet
        if !self.active(&start.vm)? && self.size(&start.vm, EVENTS)? == 0 {
            self.prepare(start)?;
            let prompt = format!("{}{}", start.prompt, instructions(&start.branch));
            self.launch(&start.vm, plain(&start.session_id)?, false, &prompt)?;
        }
        record.launched = true;
        record.save(&self.config.state_dir, &start.session_id)
    }

    fn resume(&mut self, session_id: &str, message: Option<&Message>) -> Result<(), Error> {
        let Some(mut record) = self.record(session_id)?.filter(|r| r.launched) else {
            return Err(Error::Crashed("the session was never started".into()));
        };
        if record.failures >= MAX_FAILURES {
            return Err(Error::Crashed("the session keeps failing".into()));
        }
        let vm = record.vm.clone();
        if self.state(&vm)? == Vm::Missing {
            return Err(Error::Crashed("the VM is gone".into()));
        }
        self.room_for(&vm)?;
        self.boot(&vm)?;
        self.swap(&vm)?;
        if self.active(&vm)? {
            return Ok(());
        }
        let new = message.filter(|m| !record.delivered.contains(&m.id));
        let prompt = new.map_or("Continue where you stopped.", |m| m.text.as_str());
        let question = format!("{OUT}/question.json");
        self.must(&vm, false, &["rm", "-f", &question])?;
        record.turn_start = self.size(&vm, EVENTS)?;
        record.save(&self.config.state_dir, session_id)?;
        let prompt = format!("{prompt}{}", instructions(&record.branch));
        self.launch(&vm, plain(session_id)?, true, &prompt)?;
        if let Some(m) = new {
            record.delivered.push(m.id.clone());
        }
        record.save(&self.config.state_dir, session_id)
    }

    fn stop(&mut self, session_id: &str) -> Result<(), Error> {
        match self.record(session_id)? {
            Some(record) => self.stop_vm(&record.vm),
            None => Ok(()),
        }
    }

    fn status(&mut self, session_id: &str) -> Result<Status, Error> {
        let Some(mut record) = self.record(session_id)?.filter(|r| r.launched) else {
            return Ok(Status::Missing);
        };
        let vm = record.vm.clone();
        match self.state(&vm)? {
            Vm::Missing => return Ok(Status::Missing),
            Vm::Stopped => return Ok(Status::Stopped),
            Vm::Running => {}
        }
        if self.active(&vm)? {
            return Ok(Status::Running);
        }
        let size = self.size(&vm, EVENTS)?;
        let from = record.turn_start.max(size.saturating_sub(MAX_END));
        let end = stream::end(&self.read_events(&vm, from, MAX_END)?);
        let found = match end {
            End::Failed(e @ (Error::Limit { .. } | Error::Auth)) => return Err(e),
            End::Success => match self.question(&vm)? {
                Some(asked) => Some(asked),
                None => self.finished(session_id, &record)?,
            },
            End::Failed(_) | End::None => None,
        };
        if let Some(status) = found {
            record.failures = 0;
            record.save(&self.config.state_dir, session_id)?;
            return Ok(status);
        }
        // counted once per turn
        if end != End::None && record.turn_start < size {
            record.failures += 1;
            record.turn_start = size;
            record.save(&self.config.state_dir, session_id)?;
        }
        Ok(Status::Stopped)
    }

    fn events(&mut self, session_id: &str, since: u64) -> Result<Events, Error> {
        let none = Events {
            events: Vec::new(),
            offset: since,
        };
        let Some(record) = self.record(session_id)?.filter(|r| r.launched) else {
            return Ok(none);
        };
        if self.state(&record.vm)? != Vm::Running {
            return Ok(none);
        }
        let data = self.read_events(&record.vm, since, MAX_CHUNK)?;
        // only whole lines; a line longer than a chunk is skipped, or nothing after it would ever be read
        let used = match data.iter().rposition(|b| *b == b'\n') {
            Some(last) => last + 1,
            None if data.len() as u64 >= MAX_CHUNK => data.len(),
            None => return Ok(none),
        };
        Ok(Events {
            events: stream::events(data.get(..used).unwrap_or_default()),
            offset: since + used as u64,
        })
    }

    fn fingerprint(&mut self, session_id: &str) -> Result<String, Error> {
        let Some(record) = self.record(session_id)? else {
            return Err(Error::Other("no such session".into()));
        };
        let listed = self.exec(
            &record.vm,
            false,
            &[
                "find",
                REPO,
                "-name",
                ".git",
                "-prune",
                "-o",
                "-name",
                "target",
                "-prune",
                "-o",
                "-type",
                "f",
                "-printf",
                "%T@ %s %p\\n",
            ],
            MAX_CHUNK,
        )?;
        let head = self.exec(
            &record.vm,
            false,
            &["git", "-C", REPO, "rev-parse", "HEAD"],
            MAX_FILE,
        )?;
        let mut lines: Vec<&[u8]> = listed.out.split(|b| *b == b'\n').collect();
        lines.sort_unstable();
        // FNV-1a: it only has to change when a file does
        let hash = lines
            .iter()
            .copied()
            .chain([head.out.as_slice()])
            .flat_map(|l| l.iter().chain(b"\n"))
            .fold(0xcbf2_9ce4_8422_2325_u64, |h, b| {
                (h ^ u64::from(*b)).wrapping_mul(0x100_0000_01b3)
            });
        Ok(format!("{hash:016x}"))
    }

    fn vms(&mut self) -> Result<Vec<String>, Error> {
        let list = self
            .run(&["list", "--format", "csv", "-c", "n"], MAX_CHUNK)?
            .text();
        Ok(list
            .lines()
            .filter(|n| n.starts_with(VM_PREFIX))
            .map(str::to_string)
            .collect())
    }

    fn stop_vm(&mut self, vm: &str) -> Result<(), Error> {
        if self.state(plain(vm)?)? == Vm::Running {
            // a VM that just booted can miss the request to shut down and `incus stop` would wait for it (hobnix/core#2000)
            let clean = self
                .host
                .incus(&["stop", vm, "--timeout", STOP_SECONDS], MAX_FILE)?;
            if clean.code != 0 {
                // what the guest has not written yet would be lost; a guest that does not answer has no say
                let _ = self.exec(vm, true, &["sync"], MAX_FILE);
                self.run(&["stop", vm, "--force"], MAX_FILE)?;
            }
        }
        Ok(())
    }

    fn delete_vm(&mut self, vm: &str) -> Result<(), Error> {
        // only a task VM, whatever is asked
        if !plain(vm)?.starts_with(VM_PREFIX) {
            return Err(Error::Other(format!("{vm} is not a task VM")));
        }
        if self.state(vm)? != Vm::Missing {
            self.run(&["delete", "--force", vm], MAX_FILE)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;
