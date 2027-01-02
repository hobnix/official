//! The changes of the Agents page: `hs sys ext agents plan|start <what> ...`. The core's web interface reads the rows as key and value.

use crate::settings::Settings;

/// The options of `settings` on the page. An empty value keeps the setting: a form cannot show the current values in its fields.
const OPTIONS: [&str; 10] = [
    "automatic",
    "app-id",
    "installation-id",
    "owners",
    "repositories",
    "uplink",
    "pool",
    "slots",
    "memory",
    "swap",
];

/// The filled fields of the settings form, as key and value.
pub type Values = Vec<(String, String)>;

/// One line: a key and its value.
pub type Row = [String; 2];

pub fn row(key: &str, value: impl Into<String>) -> Row {
    [key.to_string(), value.into()]
}

pub fn refused(reason: impl Into<String>) -> Vec<Row> {
    vec![row("status", "refused"), row("reason", reason)]
}

/// The words after `plan` or `start`, checked against the settings as they are. The error is the reason of the refusal. The other steps of
/// the page are operations of package.toml, which run as jobs.
pub fn change(what: &str, rest: &[String], settings: &Settings) -> Result<Values, String> {
    if what != "settings" {
        return Err(format!("not a change: {what}"));
    }
    new_values(rest, settings)
}

fn new_values(rest: &[String], settings: &Settings) -> Result<Values, String> {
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
    Ok(filled)
}

/// What the plan dialog shows.
pub fn plan(values: &Values, settings: &Settings) -> Vec<Row> {
    let mut rows = vec![
        row("status", "ok"),
        row("heading", "Change the settings of the agents"),
    ];
    let now = settings.shown();
    for (key, value) in values {
        let old = now[key.as_str()].as_str().unwrap_or("-");
        rows.push(row("step", format!("{key}: {old} -> {value}")));
    }
    rows.push(row("long", "no"));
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
        assert_eq!(change, vec![("app-id".to_string(), "7".to_string())]);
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
    fn only_the_settings_are_a_change_of_this_path() {
        let settings = Settings::default();
        for what in ["setup", "image", "signin", "tick", "remove"] {
            assert!(change(what, &[], &settings).is_err(), "{what}");
        }
    }
}
