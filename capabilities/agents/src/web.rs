//! The changes of the Agents page: `hs sys ext agents plan|start <what> ...`. The core's web interface reads the rows as key and value.

use crate::settings::Settings;

/// The options of `settings` on the page. An empty value keeps the setting: a form cannot show the current values in its fields.
const OPTIONS: [&str; 8] = [
    "app-id",
    "installation-id",
    "owners",
    "repositories",
    "uplink",
    "pool",
    "slots",
    "memory",
];

#[derive(Debug, PartialEq, Eq)]
pub enum Change {
    /// The filled fields, as key and value.
    Settings(Vec<(String, String)>),
    Setup,
    Image,
    SignIn,
    Tick,
}

/// One line: a key and its value.
pub type Row = [String; 2];

pub fn row(key: &str, value: impl Into<String>) -> Row {
    [key.to_string(), value.into()]
}

pub fn refused(reason: impl Into<String>) -> Vec<Row> {
    vec![row("status", "refused"), row("reason", reason)]
}

/// The words after `plan` or `start`, checked against the settings as they are. The error is the reason of the refusal.
pub fn change(what: &str, rest: &[String], settings: &Settings) -> Result<Change, String> {
    if what == "settings" {
        return new_values(rest, settings);
    }
    if !rest.is_empty() {
        return Err(format!("{what} takes no options"));
    }
    let change = match what {
        "setup" => Change::Setup,
        "image" => Change::Image,
        "signin" => Change::SignIn,
        "tick" => Change::Tick,
        _ => return Err(format!("not a change: {what}")),
    };
    let missing: Vec<&str> = settings
        .missing()
        .into_iter()
        .filter(|key| change == Change::Tick || matches!(*key, "uplink" | "pool"))
        .collect();
    if missing.is_empty() {
        Ok(change)
    } else {
        Err(format!("Set this first: {}", missing.join(", ")))
    }
}

fn new_values(rest: &[String], settings: &Settings) -> Result<Change, String> {
    let mut tried = settings.clone();
    let mut filled = Vec::new();
    let mut words = rest.iter();
    while let Some(word) = words.next() {
        let key = word
            .strip_prefix("--")
            .filter(|key| OPTIONS.contains(key))
            .ok_or_else(|| format!("unknown option: {word}"))?;
        let value = words.next().ok_or_else(|| format!("no value for {word}"))?;
        if !value.is_empty() {
            tried.set(key, value).map_err(|e| format!("{key}: {e}"))?;
            filled.push((key.to_string(), value.clone()));
        }
    }
    if filled.is_empty() {
        return Err("Nothing to change: fill in at least one field.".into());
    }
    Ok(Change::Settings(filled))
}

/// What the plan dialog shows.
pub fn plan(change: &Change, settings: &Settings) -> Vec<Row> {
    let mut rows = vec![row("status", "ok")];
    let mut long = "yes";
    match change {
        Change::Settings(values) => {
            long = "no";
            rows.push(row("heading", "Change the settings of the agents"));
            let now = settings.shown();
            for (key, value) in values {
                let old = now[key.as_str()].as_str().unwrap_or("-");
                rows.push(row("step", format!("{key}: {old} -> {value}")));
            }
        }
        Change::Setup => rows.extend([
            row("heading", "Make the closed network of the task VMs"),
            row(
                "step",
                "a network of its own, its rules, a volume for the Claude sign-in and a proxy",
            ),
            row("note", "Safe to run again."),
        ]),
        Change::Image => rows.extend([
            row("heading", "Build the image of the task VMs"),
            row(
                "step",
                "a VM is made, the tools and Claude Code are installed in it, and it is saved",
            ),
            row("warn", "This takes a long time and needs the internet."),
        ]),
        Change::SignIn => rows.extend([
            row("heading", "Start the sign-in VM"),
            row("step", "a small VM in which you sign in to Claude"),
            row("note", "Then run these two commands on the server:"),
            row(
                "command",
                "sudo incus exec agent-signin --user 1000 --group 1000 -t -- agents-login",
            ),
            row("command", "sudo incus stop agent-signin"),
        ]),
        Change::Tick => rows.extend([
            row("heading", "Look at every task once"),
            row(
                "step",
                "issues marked agent:ready are taken up and each task takes its next step",
            ),
            row(
                "warn",
                "A running task spends the usage of your Claude account.",
            ),
        ]),
    }
    rows.push(row("long", long));
    rows
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(list: &[&str]) -> Vec<String> {
        list.iter().map(ToString::to_string).collect()
    }

    fn has(rows: &[Row], key: &str, value: &str) -> bool {
        rows.contains(&row(key, value))
    }

    #[test]
    fn only_the_filled_fields_change() {
        let settings = Settings::default();
        let form = words(&["--app-id", "7", "--installation-id", "", "--pool", ""]);
        let change = change("settings", &form, &settings).expect("allowed");
        assert_eq!(
            change,
            Change::Settings(vec![("app-id".into(), "7".into())])
        );
        let rows = plan(&change, &settings);
        assert!(has(&rows, "step", "app-id: - -> 7"));
        assert!(has(&rows, "long", "no"));
    }

    #[test]
    fn a_form_that_changes_nothing_or_holds_a_wrong_value_is_refused() {
        let settings = Settings::default();
        let empty = words(&["--app-id", ""]);
        assert!(change("settings", &empty, &settings).is_err());
        let wrong = words(&["--slots", "3"]);
        let reason = change("settings", &wrong, &settings).expect_err("refused");
        assert!(reason.starts_with("slots: "), "{reason}");
        for bad in [["--model", "x"], ["--evil", "1"]] {
            assert!(change("settings", &words(&bad), &settings).is_err());
        }
    }

    #[test]
    fn a_step_is_refused_until_its_settings_are_there() {
        let mut settings = Settings::default();
        let reason = change("setup", &[], &settings).expect_err("refused");
        assert_eq!(reason, "Set this first: uplink, pool");
        settings.set("uplink", "br0").expect("set");
        settings.set("pool", "apps").expect("set");
        for what in ["setup", "image", "signin"] {
            assert!(change(what, &[], &settings).is_ok(), "{what}");
        }
        let reason = change("tick", &[], &settings).expect_err("refused");
        assert!(reason.contains("app-id"), "{reason}");
        assert!(change("setup", &words(&["x"]), &settings).is_err());
        assert!(change("remove", &[], &settings).is_err());
    }
}
