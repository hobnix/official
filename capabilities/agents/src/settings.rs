//! What the person sets (no secret is among it: the App key is a package secret, ADR 0057). One JSON file in the state directory.

use std::io::Write as _;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

use serde::{Deserialize, Serialize};

/// Present while the agents run by themselves: the timer's unit starts nothing without it (module.nix).
const MARKER: &str = "automatic";

pub const KEYS: [&str; 13] = [
    "automatic",
    "app-id",
    "installation-id",
    "owners",
    "repositories",
    "base-branch",
    "uplink",
    "pool",
    "slots",
    "memory",
    "swap",
    "model",
    "effort",
];

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Settings {
    pub app_id: u64,
    pub installation_id: u64,
    /// GitHub user ids whose marks, answers and reviews count.
    pub owners: Vec<u64>,
    /// `owner/name`
    pub repositories: Vec<String>,
    pub base_branch: String,
    /// The bridge of the server the proxy goes out on.
    pub uplink: String,
    /// The storage pool of the task VMs.
    pub pool: String,
    /// Tasks at once (ADR 0055: at most two).
    pub slots: u32,
    /// Memory of one task VM, in GiB (ADR 0055 V3: 4 as a start).
    pub memory: u32,
    /// Swap file of one task VM on its own disk, in GiB; 0 = none.
    pub swap: u32,
    pub model: String,
    pub effort: String,
    /// A run every two minutes, by the package's timer.
    pub automatic: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            app_id: 0,
            installation_id: 0,
            owners: Vec::new(),
            repositories: Vec::new(),
            base_branch: "develop".into(),
            uplink: String::new(),
            pool: String::new(),
            slots: 1,
            memory: 4,
            swap: 4,
            model: String::new(),
            effort: String::new(),
            automatic: false,
        }
    }
}

/// A word for a command line: a name of a bridge, a pool, a branch or a model.
fn word(value: &str) -> Result<String, String> {
    let ok = !value.is_empty()
        && value.len() <= 100
        && value.starts_with(|c: char| c.is_ascii_alphanumeric())
        && value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_./".contains(c))
        && !value.contains("..");
    ok.then(|| value.to_string())
        .ok_or_else(|| format!("not a name: {value}"))
}

fn number(value: &str) -> Result<u64, String> {
    value
        .parse()
        .ok()
        .filter(|n| *n > 0)
        .ok_or_else(|| format!("not a number: {value}"))
}

fn list(value: &str) -> impl Iterator<Item = &str> {
    value.split(',').map(str::trim).filter(|v| !v.is_empty())
}

impl Settings {
    pub fn load(path: &Path) -> Result<Self, String> {
        match std::fs::read(path) {
            Ok(text) => serde_json::from_slice(&text).map_err(|e| format!("settings: {e}")),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(format!("settings: {e}")),
        }
    }

    pub fn save(&self, path: &Path) -> Result<(), String> {
        let text = serde_json::to_vec_pretty(self).map_err(|e| format!("settings: {e}"))?;
        let new = path.with_extension("new");
        std::fs::OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .mode(0o600)
            .open(&new)
            .and_then(|mut f| f.write_all(&text).and_then(|()| f.sync_all()))
            .and_then(|()| std::fs::rename(&new, path))
            .and_then(|()| {
                let marker = path.with_file_name(MARKER);
                if self.automatic {
                    std::fs::write(marker, "")
                } else {
                    match std::fs::remove_file(marker) {
                        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
                        _ => Ok(()),
                    }
                }
            })
            .map_err(|e| format!("settings: {e}"))
    }

    pub fn set(&mut self, key: &str, value: &str) -> Result<(), String> {
        match key {
            "automatic" => {
                self.automatic = match value {
                    "on" => true,
                    "off" => false,
                    _ => return Err("automatic: on or off".into()),
                };
            }
            "app-id" => self.app_id = number(value)?,
            "installation-id" => self.installation_id = number(value)?,
            "owners" => self.owners = list(value).map(number).collect::<Result<_, _>>()?,
            "repositories" => {
                let repositories: Vec<String> = list(value).map(word).collect::<Result<_, _>>()?;
                if let Some(bad) = repositories.iter().find(|r| r.split('/').count() != 2) {
                    return Err(format!("not owner/name: {bad}"));
                }
                self.repositories = repositories;
            }
            "base-branch" => self.base_branch = word(value)?,
            "uplink" => self.uplink = word(value)?,
            "pool" => self.pool = word(value)?,
            "slots" => {
                self.slots = u32::try_from(number(value)?)
                    .ok()
                    .filter(|n| *n <= 2)
                    .ok_or("at most 2 task VMs run at once")?;
            }
            "memory" => {
                self.memory = u32::try_from(number(value)?)
                    .ok()
                    .filter(|n| (4..=32).contains(n))
                    .ok_or("memory of a task VM: 4 to 32 (GiB)")?;
            }
            "swap" => {
                self.swap = value
                    .parse()
                    .ok()
                    .filter(|n| *n <= 16)
                    .ok_or("swap of a task VM: 0 (none) to 16 (GiB)")?;
            }
            "model" => self.model = word(value)?,
            "effort" => self.effort = word(value)?,
            _ => {
                return Err(format!(
                    "not a setting: {key} (one of: {})",
                    KEYS.join(", ")
                ));
            }
        }
        Ok(())
    }

    /// For the command and its `sys` row: one value a key, `-` for none.
    pub fn shown(&self) -> serde_json::Value {
        let text = |v: String| if v.is_empty() { "-".to_string() } else { v };
        let number = |n: u64| if n == 0 { String::new() } else { n.to_string() };
        let owners: Vec<String> = self.owners.iter().map(u64::to_string).collect();
        serde_json::json!({
            "app-id": text(number(self.app_id)),
            "installation-id": text(number(self.installation_id)),
            "owners": text(owners.join(",")),
            "repositories": text(self.repositories.join(",")),
            "base-branch": text(self.base_branch.clone()),
            "uplink": text(self.uplink.clone()),
            "pool": text(self.pool.clone()),
            "slots": self.slots.to_string(),
            "memory": self.memory.to_string(),
            "swap": self.swap.to_string(),
            "model": text(self.model.clone()),
            "effort": text(self.effort.clone()),
            "automatic": if self.automatic { "on" } else { "off" },
        })
    }

    /// What is still to set before a tick can do anything.
    pub fn missing(&self) -> Vec<&'static str> {
        [
            ("app-id", self.app_id == 0),
            ("installation-id", self.installation_id == 0),
            ("owners", self.owners.is_empty()),
            ("repositories", self.repositories.is_empty()),
            ("uplink", self.uplink.is_empty()),
            ("pool", self.pool.is_empty()),
        ]
        .into_iter()
        .filter_map(|(key, missing)| missing.then_some(key))
        .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn running_by_itself_is_off_until_it_is_turned_on_and_leaves_a_marker() {
        let dir = std::env::temp_dir().join(format!("agents-marker-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("folder");
        let path = dir.join("settings.json");
        let mut s = Settings::default();
        assert!(!s.automatic && s.set("automatic", "yes").is_err());
        s.set("automatic", "on").expect("on");
        s.save(&path).expect("saved");
        assert!(dir.join(super::MARKER).exists());
        s.set("automatic", "off").expect("off");
        s.save(&path).expect("saved");
        s.save(&path).expect("again");
        assert!(!dir.join(super::MARKER).exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn set_checks_and_the_file_keeps() {
        let path =
            std::env::temp_dir().join(format!("agents-settings-{}.json", std::process::id()));
        let mut s = Settings::load(&path).expect("none yet");
        assert_eq!(s.missing().len(), 6);
        for (key, value) in [
            ("app-id", "1"),
            ("installation-id", "2"),
            ("owners", "3, 4"),
            ("repositories", "hobnix/core"),
            ("uplink", "br-home"),
            ("pool", "apps"),
        ] {
            s.set(key, value).expect(key);
        }
        for (key, value) in [
            ("slots", "3"),
            ("memory", "2"),
            ("memory", "64"),
            ("memory", "6GiB"),
            ("swap", "17"),
            ("swap", "-1"),
            ("repositories", "core"),
            ("pool", "a b"),
            ("uplink", "-x"),
            ("token", "x"),
        ] {
            assert!(s.set(key, value).is_err(), "{key} {value}");
        }
        assert!(s.missing().is_empty());
        assert_eq!((s.memory, s.swap), (4, 4), "the defaults");
        s.set("swap", "0").expect("no swap");
        s.set("memory", "6").expect("memory");
        let shown = s.shown();
        assert_eq!(shown["owners"], "3,4");
        assert!(
            KEYS.iter().all(|k| shown[k].is_string()),
            "every key is shown as text"
        );
        s.save(&path).expect("save");
        assert_eq!(Settings::load(&path).expect("read"), s);
        let _ = std::fs::remove_file(path);
    }
}
