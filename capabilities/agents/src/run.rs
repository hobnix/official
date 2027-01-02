//! The program's side of ADR 0052 A1 and ADR 0055: it makes the two adapters from the settings and runs `setup` or one tick.

use std::path::{Path, PathBuf};
use std::time::Duration;

use agents_forge::Forge as _;
use agents_github::{Config as GitHubConfig, GitHub};
use agents_orchestration::{Settings as Limits, Store, tick};
use agents_vm::{Config as VmConfig, Incus, Network, VmRuntime};
use hobnix_pkg::{Event, EventLevel};
use hobnix_pkg_command::Ctx;
use serde_json::{Value, json};

use crate::settings::Settings;

pub const STATE: &str = "/var/lib/hs/agents";
/// Where `git` works, as `nobody` (module.nix makes it).
const GIT_DIR: &str = "/var/lib/hs-agents-git";
const NOBODY: (u32, u32) = (65534, 65534);
const PROXY_IMAGE: &str = "images:debian/13";
// A rule matches the start of a command as it is typed, so the test runner is listed in each way a repository's documents write it.
const BUILD_TOOLS: [&str; 11] = [
    "bash scripts/dev/t",
    "scripts/dev/t",
    "./scripts/dev/t",
    "bash -n",
    "shellcheck",
    "shfmt",
    "python3",
    "cargo",
    "nix-shell",
    "npm ci",
    "npm run",
];

pub fn settings_path() -> PathBuf {
    Path::new(STATE).join("settings.json")
}

fn runtime(settings: &Settings) -> Result<VmRuntime<Incus>, String> {
    let optional = |value: &str| (!value.is_empty()).then(|| value.to_string());
    let config = VmConfig {
        image: "agents-task".into(),
        profile: "agents".into(),
        signin_vm: "agent-signin".into(),
        cpus: 4,
        memory: format!("{}GiB", settings.memory),
        swap_gib: settings.swap,
        disk: "80GiB".into(),
        pool: settings.pool.clone(),
        uid: 1000,
        gid: 1000,
        home: "/home/agent".into(),
        claude_config_dir: "/var/lib/claude".into(),
        model: optional(&settings.model),
        effort: optional(&settings.effort),
        // ADR 0053 R8: the test runner and the build tools of the repositories. They run code of the repository: the VM is the boundary.
        allow: BUILD_TOOLS.map(|c| format!("Bash({c} *)")).to_vec(),
        state_dir: Path::new(STATE).join("vm"),
        max_bundle: 100 * 1024 * 1024,
        boot_wait: Duration::from_secs(2),
    };
    VmRuntime::new(
        config,
        Incus {
            program: "incus".into(),
        },
    )
    .map_err(|e| e.to_string())
}

/// The closed network, the profile and the proxy (ADR 0055 V6, V7). Safe to repeat.
pub fn setup(settings: &Settings) -> Result<(), String> {
    if settings.uplink.is_empty() || settings.pool.is_empty() {
        return Err("set first: uplink, pool".into());
    }
    let program = std::env::current_exe().map_err(|e| format!("own program: {e}"))?;
    let network = Network {
        uplink: settings.uplink.clone(),
        pool: settings.pool.clone(),
        proxy_image: PROXY_IMAGE.into(),
        program: program.to_string_lossy().into_owned(),
        hosts: agents_proxy::FIRST_HOSTS.map(str::to_string).to_vec(),
    };
    let mut runtime = runtime(settings)?;
    runtime.setup(&network).map_err(|e| e.to_string())?;
    runtime.verify().map_err(|e| e.to_string())
}

/// The image of the task VMs.
pub fn image(settings: &Settings) -> Result<(), String> {
    if settings.uplink.is_empty() || settings.pool.is_empty() {
        return Err("set first: uplink, pool".into());
    }
    runtime(settings)?
        .build_image(&settings.uplink, &settings.pool)
        .map_err(|e| e.to_string())
}

/// The VM in which the person signs in, running.
pub fn sign_in(settings: &Settings) -> Result<String, String> {
    runtime(settings)?.sign_in_vm().map_err(|e| e.to_string())
}

/// The notices of the store as events of the package; one that cannot be sent is tried at the next tick.
fn notify(ctx: &dyn Ctx, store: &Store) -> Result<(), String> {
    for notice in store.notices().map_err(|e| e.to_string())? {
        let level = if notice.kind == "task-failed" {
            EventLevel::Warn
        } else {
            EventLevel::Info
        };
        let subject = notice
            .task
            .map_or_else(|| "agents".to_string(), |t| format!("task-{t}"));
        let event = Event::new(format!("pkg.agents.{}", notice.kind), subject).level(level);
        ctx.emit(&event).map_err(|e| format!("event: {e}"))?;
        store.sent(notice.id).map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// One tick. Nothing set, or no key yet, is not a failure: it says so and does nothing. `by_timer`: nobody asked for this run, so
/// the sign-in is only checked when a task needs it.
pub fn run_tick(
    ctx: &dyn Ctx,
    settings: &Settings,
    now: i64,
    by_timer: bool,
) -> Result<Value, String> {
    if let missing @ [_, ..] = settings.missing().as_slice() {
        return Ok(json!({"state": "not-configured", "missing": missing.join(",")}));
    }
    let Some(key) = ctx.secret("app-key") else {
        return Ok(json!({"state": "no-key"}));
    };
    let state = Path::new(STATE);
    let config = GitHubConfig {
        api: "https://api.github.com".into(),
        remote: "https://github.com/".into(),
        app_id: settings.app_id,
        installation_id: settings.installation_id,
        owners: settings.owners.clone(),
        repositories: settings.repositories.clone(),
        base_branch: settings.base_branch.clone(),
        held: Vec::new(),
        state_dir: state.join("forge"),
        git_dir: PathBuf::from(GIT_DIR).join("work"),
        git_user: Some(NOBODY),
        max_bundle: 100 * 1024 * 1024,
    };
    let mut forge = GitHub::new(config, key.expose()).map_err(|e| e.to_string())?;
    let mut runtime = runtime(settings)?;
    let mut store = Store::open(Path::new(crate::tasks::STORE)).map_err(|e| e.to_string())?;
    let limits = Limits {
        max_active: settings.slots,
        eager: !by_timer,
        ..Limits::default()
    };
    let report =
        tick(&mut store, &mut runtime, &mut forge, &limits, now).map_err(|e| e.to_string())?;
    if !report.busy {
        store
            .set_skipped(&forge.skipped())
            .and_then(|()| store.set_problems(&report.errors))
            .map_err(|e| e.to_string())?;
    }
    notify(ctx, &store)?;
    Ok(json!({
        "state": if report.busy { "busy" } else { "ran" },
        "tasks": report.tasks,
        "errors": report.errors.join("; "),
    }))
}

#[cfg(test)]
mod build_tools_tests {
    use super::BUILD_TOOLS;

    #[test]
    fn the_test_runner_may_be_typed_as_the_repositories_write_it() {
        for command in ["bash scripts/dev/t", "scripts/dev/t", "./scripts/dev/t"] {
            assert!(BUILD_TOOLS.contains(&command), "{command}");
        }
    }
}
