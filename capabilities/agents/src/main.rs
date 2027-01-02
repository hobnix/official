//! `hs ext agents`: what the agents do, what a person asks of them and the tick (hobnix/core#1378). The package's timer runs `tick auto` (module.nix).
//! The commands and the rows of commands.tsv come from the attributes below; `--commands-tsv` prints the rows.

mod github;
mod run;
mod settings;
mod tasks;
mod web;

use std::io::Write as _;
use std::path::Path;
use std::process::ExitCode;
use std::time::{SystemTime, UNIX_EPOCH};

use agents_orchestration::{Store, Wanted};
use hobnix_pkg_command::{Args, Commands, Ctx, Failure, Success, command, commands};
use serde_json::{Value, json};

#[derive(Args)]
struct TaskArgs {
    /// the number of the task, as `tasks` shows it
    task: u32,
}

#[derive(Args)]
struct TickArgs {
    /// `auto`: the run of the timer, which does nothing while `automatic` is off
    rest: Vec<String>,
}

#[derive(Args)]
struct RenameArgs {
    /// the number of the worker, as `workers` shows it
    worker: u32,
    /// the new name: letters, spaces and hyphens
    name: String,
}

#[derive(Args)]
struct SetArgs {
    /// automatic, app-id, installation-id, owners, repositories, base-branch, uplink, pool, slots, memory, swap, model or effort
    key: String,
    /// the value; lists are separated by commas
    value: String,
}

fn settings() -> Result<settings::Settings, Failure> {
    settings::Settings::load(&run::settings_path()).map_err(Failure::failed)
}

#[command(
    name = "settings",
    reads,
    help = "show the settings of the agents",
    help_de = "zeigt die Einstellungen der Agenten",
    sys = "the settings, as key and value"
)]
fn show_settings(_ctx: &dyn Ctx) -> Result<Success, Failure> {
    Ok(Success::data(settings()?.shown()))
}

#[command(
    name = "set",
    changes,
    help = "set one setting of the agents",
    help_de = "setzt eine Einstellung der Agenten"
)]
fn set_setting(_ctx: &dyn Ctx, args: SetArgs) -> Result<Success, Failure> {
    let mut settings = settings()?;
    settings
        .set(&args.key, &args.value)
        .map_err(Failure::bad_request)?;
    settings
        .save(&run::settings_path())
        .map_err(Failure::failed)?;
    Ok(Success::data(json!({"set": args.key})))
}

#[command(
    name = "setup",
    changes,
    timeout = 900,
    help = "make the closed network of the task VMs and its proxy",
    help_de = "legt das abgeschottete Netz der Aufgaben-VMs und seinen Proxy an"
)]
fn setup(_ctx: &dyn Ctx) -> Result<Success, Failure> {
    run::setup(&settings()?).map_err(Failure::failed)?;
    Ok(Success::data(json!({"network": "ready"})))
}

#[command(
    name = "image",
    changes,
    timeout = 3600,
    help = "build the image of the task VMs",
    help_de = "baut das Abbild der Aufgaben-VMs"
)]
fn image(_ctx: &dyn Ctx) -> Result<Success, Failure> {
    run::image(&settings()?).map_err(Failure::failed)?;
    Ok(Success::text("The image is built."))
}

#[command(
    name = "signin",
    changes,
    timeout = 900,
    help = "start the VM in which you sign in to Claude",
    help_de = "startet die VM, in der man sich bei Claude anmeldet"
)]
fn signin(_ctx: &dyn Ctx) -> Result<Success, Failure> {
    let vm = run::sign_in(&settings()?).map_err(Failure::failed)?;
    Ok(Success::text(format!(
        "Sign in:  sudo incus exec {vm} --user 1000 --group 1000 -t -- agents-login\nThen:     sudo incus stop {vm}"
    )))
}

#[command(
    name = "tick",
    changes,
    timeout = 3600,
    help = "look at every task once and take the next step",
    help_de = "sieht jede Aufgabe einmal an und macht den nächsten Schritt"
)]
fn run_tick(ctx: &dyn Ctx, args: TickArgs) -> Result<Success, Failure> {
    let by_timer = match args.rest.as_slice() {
        [] => false,
        [word] if word == "auto" => true,
        _ => return Err(Failure::bad_request("tick takes no word, or `auto`")),
    };
    let settings = settings()?;
    if by_timer && !settings.automatic {
        return Ok(Success::data(json!({"state": "off"})));
    }
    run::run_tick(ctx, &settings, now()?, by_timer)
        .map(Success::data)
        .map_err(Failure::failed)
}

fn store() -> Result<Option<Store>, Failure> {
    tasks::open(Path::new(tasks::STORE)).map_err(Failure::failed)
}

fn now() -> Result<i64, Failure> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|d| i64::try_from(d.as_secs()).ok())
        .ok_or_else(|| Failure::failed("the clock is before 1970".to_string()))
}

fn read(data: Result<Value, String>) -> Result<Success, Failure> {
    data.map(Success::data).map_err(Failure::failed)
}

#[command(
    name = "status",
    reads,
    help = "show what the agents are doing",
    help_de = "zeigt, was die Agenten tun",
    sys = "the state of the agents, as key and value"
)]
fn status(_ctx: &dyn Ctx) -> Result<Success, Failure> {
    read(tasks::status(
        store()?.as_ref(),
        env!("CARGO_PKG_VERSION"),
        settings()?.automatic,
    ))
}

#[command(
    name = "tasks",
    reads,
    help = "list the tasks of the agents",
    help_de = "listet die Aufgaben der Agenten",
    sys = "one row per task that is not over"
)]
fn task_list(_ctx: &dyn Ctx) -> Result<Success, Failure> {
    read(tasks::tasks(store()?.as_ref()))
}

#[command(
    name = "workers",
    reads,
    help = "list the workers and what they do",
    help_de = "listet die Arbeiter und was sie tun",
    sys = "one row per worker"
)]
fn worker_list(_ctx: &dyn Ctx) -> Result<Success, Failure> {
    read(tasks::workers(store()?.as_ref()))
}

fn ask(task: u32, wanted: Wanted) -> Result<Success, Failure> {
    let now = now()?;
    tasks::request(store()?.as_ref(), task, wanted, now).map_err(Failure::failed)?;
    Ok(Success::text(
        "Noted. The agents act on it at their next look.",
    ))
}

#[command(
    name = "pause",
    changes,
    help = "pause a task",
    help_de = "hält eine Aufgabe an"
)]
fn pause(_ctx: &dyn Ctx, args: TaskArgs) -> Result<Success, Failure> {
    ask(args.task, Wanted::Pause)
}

#[command(
    name = "resume",
    changes,
    help = "continue a paused task",
    help_de = "setzt eine angehaltene Aufgabe fort"
)]
fn resume(_ctx: &dyn Ctx, args: TaskArgs) -> Result<Success, Failure> {
    ask(args.task, Wanted::Resume)
}

#[command(
    name = "cancel",
    changes,
    help = "cancel a task",
    help_de = "bricht eine Aufgabe ab"
)]
fn cancel(_ctx: &dyn Ctx, args: TaskArgs) -> Result<Success, Failure> {
    ask(args.task, Wanted::Cancel)
}

#[command(
    name = "retry",
    changes,
    help = "try a failed task again",
    help_de = "versucht eine gescheiterte Aufgabe erneut"
)]
fn retry(_ctx: &dyn Ctx, args: TaskArgs) -> Result<Success, Failure> {
    ask(args.task, Wanted::Retry)
}

#[command(
    name = "rename",
    changes,
    help = "give a worker another name",
    help_de = "gibt einem Arbeiter einen anderen Namen"
)]
fn rename(_ctx: &dyn Ctx, args: RenameArgs) -> Result<Success, Failure> {
    let done = match store()? {
        Some(store) => store
            .rename_worker(i64::from(args.worker), &args.name)
            .map_err(|e| Failure::failed(e.to_string()))?,
        None => false,
    };
    if done {
        Ok(Success::text("Renamed."))
    } else {
        Err(Failure::bad_request(
            "there is no such worker, or that is not a name",
        ))
    }
}

#[command(
    name = "github",
    reads,
    help = "check that GitHub answers over HTTPS",
    help_de = "prüft, ob GitHub über HTTPS antwortet",
    timeout = 30
)]
fn github_check(_ctx: &dyn Ctx) -> Result<Success, Failure> {
    let code = github::status_of(github::RATE_LIMIT_URL)
        .map_err(|e| Failure::failed(format!("GitHub did not answer: {e}")))?;
    if code != 200 {
        return Err(Failure::failed(format!(
            "GitHub answered with status {code}"
        )));
    }
    Ok(
        Success::data(json!({ "github": "reachable", "status": code }))
            .with_text("GitHub answers over HTTPS."),
    )
}

#[derive(Args)]
struct ChangeArgs {
    /// settings
    what: String,
    /// the options of `settings`
    rest: Vec<String>,
}

#[command(
    name = "plan",
    reads,
    help = "what a change of the Agents page would do",
    help_de = "was eine Änderung der Seite Agents tun würde",
    sys = "what a change of the Agents page would do, as data"
)]
fn plan_change(_ctx: &dyn Ctx, args: ChangeArgs) -> Result<Success, Failure> {
    let settings = settings()?;
    let rows = match web::change(&args.what, &args.rest, &settings) {
        Ok(change) => web::plan(&change, &settings),
        Err(reason) => web::refused(reason),
    };
    Ok(Success::data(json!(rows)))
}

#[command(
    name = "start",
    changes,
    timeout = 3600,
    help = "make a change of the Agents page",
    help_de = "führt eine Änderung der Seite Agents aus",
    sys = "do it; answers status done"
)]
fn start_change(_ctx: &dyn Ctx, args: ChangeArgs) -> Result<Success, Failure> {
    let mut settings = settings()?;
    let change = match web::change(&args.what, &args.rest, &settings) {
        Ok(change) => change,
        Err(reason) => return Ok(Success::data(json!(web::refused(reason)))),
    };
    let done = change
        .iter()
        .try_for_each(|(key, value)| settings.set(key, value))
        .and_then(|()| settings.save(&run::settings_path()));
    let rows = match done {
        Ok(()) => vec![web::row("status", "done")],
        Err(reason) => web::refused(reason),
    };
    Ok(Success::data(json!(rows)))
}

fn table() -> Commands {
    commands!(
        package = "agents",
        script = "@/bin/agents",
        status,
        task_list,
        worker_list,
        pause,
        resume,
        cancel,
        retry,
        rename,
        show_settings,
        set_setting,
        setup,
        image,
        signin,
        run_tick,
        github_check,
        plan_change,
        start_change
    )
}

fn proxy() -> ExitCode {
    let mut args = std::env::args().skip(2);
    let Some(listen) = args.next() else {
        let _ = writeln!(
            std::io::stderr(),
            "usage: agents --proxy <address:port> [<file of host names>]"
        );
        return ExitCode::from(2);
    };
    let served = agents_proxy::hosts(args.next().as_deref().map(Path::new))
        .and_then(|hosts| agents_proxy::serve(&listen, hosts));
    match served {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            let _ = writeln!(std::io::stderr(), "proxy: {e}");
            ExitCode::FAILURE
        }
    }
}

fn main() -> ExitCode {
    // in the proxy instance (ADR 0055 V7), never started by the core: `agents --proxy <address:port> [<file of host names>]`
    if std::env::args().nth(1).as_deref() == Some("--proxy") {
        return proxy();
    }
    // for the author, never used by the core (it starts the program without arguments): the rows commands.tsv must hold
    if std::env::args().nth(1).as_deref() == Some("--commands-tsv") {
        return match std::io::stdout().write_all(table().tsv().as_bytes()) {
            Ok(()) => ExitCode::SUCCESS,
            Err(_) => ExitCode::FAILURE,
        };
    }
    table().run()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn commands_tsv_matches_the_code() {
        let checked = table().check(include_str!("../commands.tsv"));
        assert!(checked.is_ok(), "{checked:?}");
    }
}
