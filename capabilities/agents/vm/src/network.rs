//! The network of the task VMs (ADR 0055 V6, V7): a bridge with no NAT, no routing and no DNS, rules on every VM's card that
//! allow the proxy and nothing else, and the proxy in a container of its own with a second card to the outside.
//!
//! `setup` makes it, `verify` reads it back. **No task starts unless `verify` passes**: a network that was changed by hand or
//! only half made stops the agents instead of letting a VM out.

use agents_runtime::Error;
use serde_json::{Value, json};

use crate::{Host, VmRuntime};

const NETWORK: &str = "agentsbr0";
const BRIDGE: &str = "10.77.77.1/24";
const PROXY_ADDRESS: &str = "10.77.77.2";
const PROXY_PORT: &str = "3128";
const ACL: &str = "agents-vms";
const PROXY_VM: &str = "agent-proxy";
const VOLUME: &str = "agents-claude";
const PROXY_UNIT: &str = "agents-proxy";

/// What `verify` and `setup` hold the bridge to.
const BRIDGE_CONFIG: [(&str, &str); 7] = [
    ("ipv4.address", BRIDGE),
    ("ipv4.nat", "false"),
    ("ipv4.routing", "false"),
    ("ipv4.firewall", "true"),
    ("ipv6.address", "none"),
    ("dns.mode", "none"),
    // no name server at all: the proxy resolves
    ("raw.dnsmasq", "port=0"),
];
/// The card of a task VM, beside its parent network.
const CARD: [(&str, &str); 6] = [
    ("security.acls", ACL),
    ("security.acls.default.egress.action", "drop"),
    ("security.acls.default.ingress.action", "drop"),
    // no VM reaches another one, or takes another's address
    ("security.port_isolation", "true"),
    ("security.ipv4_filtering", "true"),
    ("security.ipv6_filtering", "true"),
];

#[derive(Debug, Clone)]
pub struct Network {
    /// Where the proxy goes out: an existing bridge of the server.
    pub uplink: String,
    /// The storage pool of the VMs' disks and the Claude config volume.
    pub pool: String,
    /// The image of the proxy container.
    pub proxy_image: String,
    /// The program that serves the proxy (`agents --proxy`), a file of the server.
    pub program: String,
    /// The host names the proxy lets through.
    pub hosts: Vec<String>,
}

/// The address the VMs reach the proxy at.
pub fn proxy_url() -> String {
    format!("http://{PROXY_ADDRESS}:{PROXY_PORT}")
}

fn wrong(what: &str) -> Error {
    Error::Other(format!("the task network is not as it must be: {what}"))
}

impl<H: Host> VmRuntime<H> {
    fn query(&mut self, path: &str) -> Result<Option<Value>, Error> {
        let out = self.host.incus(&["query", path], crate::MAX_CHUNK)?;
        if out.code != 0 {
            return Ok(None);
        }
        serde_json::from_slice(&out.out)
            .map(Some)
            .map_err(|_| Error::Other(format!("incus query {path}: not JSON")))
    }

    /// Makes what is missing and sets every value again. Safe to repeat.
    pub fn setup(&mut self, network: &Network) -> Result<(), Error> {
        if self.query(&format!("/1.0/networks/{NETWORK}"))?.is_none() {
            self.run(
                &["network", "create", NETWORK, "--type=bridge"],
                crate::MAX_FILE,
            )?;
        }
        for (key, value) in BRIDGE_CONFIG {
            self.run(
                &["network", "set", NETWORK, &format!("{key}={value}")],
                crate::MAX_FILE,
            )?;
        }
        // made anew, so that no rule added by hand stays
        if self.query(&format!("/1.0/network-acls/{ACL}"))?.is_none() {
            self.run(&["network", "acl", "create", ACL], crate::MAX_FILE)?;
        }
        let rules = format!(
            "{{\"egress\":[{{\"action\":\"allow\",\"protocol\":\"tcp\",\"destination\":\"{PROXY_ADDRESS}/32\",\
             \"destination_port\":\"{PROXY_PORT}\",\"state\":\"enabled\"}}],\"ingress\":[]}}"
        );
        self.run(
            &[
                "query",
                "-X",
                "PATCH",
                "-d",
                &rules,
                &format!("/1.0/network-acls/{ACL}"),
            ],
            crate::MAX_FILE,
        )?;

        let pool = network.pool.clone();
        if self
            .query(&format!(
                "/1.0/storage-pools/{pool}/volumes/custom/{VOLUME}"
            ))?
            .is_none()
        {
            self.run(
                &[
                    "storage",
                    "volume",
                    "create",
                    &pool,
                    VOLUME,
                    "security.shifted=true",
                ],
                crate::MAX_FILE,
            )?;
        }
        let profile = self.config.profile.clone();
        if self.query(&format!("/1.0/profiles/{profile}"))?.is_none() {
            self.run(&["profile", "create", &profile], crate::MAX_FILE)?;
        }
        let mut card = vec!["type=nic".to_string(), format!("network={NETWORK}")];
        card.extend(CARD.iter().map(|(k, v)| format!("{k}={v}")));
        let disks = [
            ("eth0", card),
            (
                "root",
                vec!["type=disk".into(), "path=/".into(), format!("pool={pool}")],
            ),
            (
                "claude",
                vec![
                    "type=disk".into(),
                    format!("pool={pool}"),
                    format!("source={VOLUME}"),
                    format!("path={}", self.config.claude_config_dir),
                ],
            ),
        ];
        // One write of the whole profile, and only when it differs: removing a device first would take it from the VMs that run, and Incus
        // refuses to remove the root disk while a VM relies on it.
        let devices: serde_json::Map<String, Value> = disks
            .iter()
            .map(|(name, settings)| {
                let device = settings
                    .iter()
                    .filter_map(|s| s.split_once('='))
                    .map(|(key, value)| (key.to_string(), Value::from(value)))
                    .collect();
                ((*name).to_string(), Value::Object(device))
            })
            .collect();
        let wanted = json!({"config": {}, "description": "", "devices": devices});
        let path = format!("/1.0/profiles/{profile}");
        let there = self.query(&path)?.unwrap_or(Value::Null);
        if there["devices"] != wanted["devices"] || there["config"] != wanted["config"] {
            self.run(
                &["query", "-X", "PUT", "-d", &wanted.to_string(), &path],
                crate::MAX_FILE,
            )?;
        }
        self.proxy(network)
    }

    /// The container of the proxy, with the program and the list as they are now.
    fn proxy(&mut self, network: &Network) -> Result<(), Error> {
        if self.state(PROXY_VM)? == crate::Vm::Missing {
            self.run(
                &[
                    "init",
                    &network.proxy_image,
                    PROXY_VM,
                    "--no-profiles",
                    "-s",
                    &network.pool,
                ],
                crate::MAX_FILE,
            )?;
            let inside = format!("network={NETWORK}");
            let address = format!("ipv4.address={PROXY_ADDRESS}");
            self.run(
                &[
                    "config",
                    "device",
                    "add",
                    PROXY_VM,
                    "eth0",
                    "nic",
                    &inside,
                    &address,
                    "name=eth0",
                ],
                crate::MAX_FILE,
            )?;
            let outside = format!("parent={}", network.uplink);
            self.run(
                &[
                    "config",
                    "device",
                    "add",
                    PROXY_VM,
                    "eth1",
                    "nic",
                    "nictype=bridged",
                    &outside,
                    "name=eth1",
                ],
                crate::MAX_FILE,
            )?;
            self.run(
                &["config", "set", PROXY_VM, "boot.autostart=true"],
                crate::MAX_FILE,
            )?;
        }
        self.boot(PROXY_VM)?;
        // Stopped before the copy: a program that runs cannot be written over. A unit that is not there stops with an error: that is fine.
        let _ = self.exec(
            PROXY_VM,
            true,
            &["systemctl", "stop", PROXY_UNIT],
            crate::MAX_FILE,
        )?;
        let target = format!("{PROXY_VM}/usr/local/bin/agents");
        self.run(
            &[
                "file",
                "push",
                "--create-dirs",
                "--mode",
                "0755",
                &network.program,
                &target,
            ],
            crate::MAX_FILE,
        )?;
        // a Debian image configures its first card only; without this the proxy has no way out
        let outside = "[Match]\nName=eth1\n[Network]\nDHCP=ipv4\n[DHCPv4]\nRouteMetric=100\n";
        self.push_text(PROXY_VM, outside, "/etc/systemd/network/eth1.network", true)?;
        self.must(
            PROXY_VM,
            true,
            &["systemctl", "restart", "systemd-networkd"],
        )?;
        let list = network.hosts.join("\n") + "\n";
        self.push_text(PROXY_VM, &list, "/etc/agents-proxy.hosts", true)?;
        let listen = format!("{PROXY_ADDRESS}:{PROXY_PORT}");
        self.must(
            PROXY_VM,
            true,
            &[
                "systemd-run",
                "--quiet",
                "--collect",
                &format!("--unit={PROXY_UNIT}"),
                "--property=DynamicUser=yes",
                "--property=Restart=always",
                "/usr/local/bin/agents",
                "--proxy",
                &listen,
                "/etc/agents-proxy.hosts",
            ],
        )?;
        Ok(())
    }

    /// Reads the network back. Anything that differs, and anything more, is an error.
    pub fn verify(&mut self) -> Result<(), Error> {
        let bridge = self
            .query(&format!("/1.0/networks/{NETWORK}"))?
            .ok_or_else(|| wrong("no bridge"))?;
        for (key, value) in BRIDGE_CONFIG {
            if bridge["config"][key] != value {
                return Err(wrong(&format!("the bridge's {key}")));
            }
        }
        let acl = self
            .query(&format!("/1.0/network-acls/{ACL}"))?
            .ok_or_else(|| wrong("no rules"))?;
        let egress = acl["egress"]
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or_default();
        let only_the_proxy = matches!(egress, [rule] if rule["action"] == "allow"
            && rule["protocol"] == "tcp"
            && rule["destination"] == format!("{PROXY_ADDRESS}/32")
            && rule["destination_port"] == PROXY_PORT);
        if !only_the_proxy || acl["ingress"].as_array().is_some_and(|a| !a.is_empty()) {
            return Err(wrong("the rules allow something else than the proxy"));
        }
        let profile = self.config.profile.clone();
        let profile = self
            .query(&format!("/1.0/profiles/{profile}"))?
            .ok_or_else(|| wrong("no profile"))?;
        let devices = profile["devices"]
            .as_object()
            .ok_or_else(|| wrong("no devices"))?;
        let card = devices
            .get("eth0")
            .ok_or_else(|| wrong("no network card"))?;
        if card["network"] != NETWORK || CARD.iter().any(|(k, v)| card[*k] != *v) {
            return Err(wrong("the network card of the task VMs"));
        }
        // V1: no other disk, share, socket or device of the server
        let only = |name: &str, device: &Value| match name {
            "eth0" => true,
            "root" => {
                device["type"] == "disk" && device["path"] == "/" && device["source"].is_null()
            }
            "claude" => device["type"] == "disk" && device["source"] == VOLUME,
            _ => false,
        };
        if let Some((name, _)) = devices.iter().find(|(n, d)| !only(n, d)) {
            return Err(wrong(&format!("the profile has the device {name}")));
        }
        if profile["config"].as_object().is_some_and(|c| !c.is_empty()) {
            return Err(wrong("the profile has settings of its own"));
        }
        if self.state(PROXY_VM)? != crate::Vm::Running
            || self
                .exec(
                    PROXY_VM,
                    true,
                    &["systemctl", "is-active", PROXY_UNIT],
                    crate::MAX_FILE,
                )?
                .code
                != 0
        {
            return Err(wrong("the proxy does not run"));
        }
        Ok(())
    }
}
