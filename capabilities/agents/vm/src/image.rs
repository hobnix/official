//! The image of the task VMs, built on the server from the definition beside this file (ADR 0055 V1), and the VM in which the
//! person signs in (ADR 0053 R1).

use agents_runtime::Error;

use crate::{Host, MAX_FILE, Vm, VmRuntime, proxy_url};

const DEFINITION: &str = include_str!("image.sh");
const BASE: &str = "images:debian/13/cloud";
const BUILD_VM: &str = "agents-build";
/// Where the definition lies in the build VM; `incus` gets more time for this one call (host.rs).
pub(crate) const SCRIPT: &str = "/root/agents-image.sh";
/// The disk of the build VM and of the sign-in VM. A task VM gets its own, larger size.
const SMALL_DISK: &str = "root,size=30GiB";

impl<H: Host> VmRuntime<H> {
    /// Builds the image from scratch and puts it under the alias the task VMs are made from. Safe to repeat: ADR 0055 says
    /// monthly and after a change of a pinned version. The build VM is on the uplink, not in the closed network.
    pub fn build_image(&mut self, uplink: &str, pool: &str) -> Result<(), Error> {
        self.remove(BUILD_VM)?;
        self.run(
            &[
                "init",
                BASE,
                BUILD_VM,
                "--vm",
                "--no-profiles",
                "-s",
                pool,
                "-c",
                "limits.cpu=4",
                "-c",
                "limits.memory=4GiB",
                "-d",
                SMALL_DISK,
            ],
            MAX_FILE,
        )?;
        let parent = format!("parent={uplink}");
        self.run(
            &[
                "config",
                "device",
                "add",
                BUILD_VM,
                "eth0",
                "nic",
                "nictype=bridged",
                &parent,
            ],
            MAX_FILE,
        )?;
        self.boot(BUILD_VM)?;
        let script = DEFINITION.replace("@PROXY@", &proxy_url());
        self.push_text(BUILD_VM, &script, SCRIPT, true)?;
        if self.exec(BUILD_VM, true, &["sh", SCRIPT], MAX_FILE)?.code != 0 {
            // kept for a look, stopped so that it takes no memory
            self.run(&["stop", BUILD_VM], MAX_FILE)?;
            return Err(Error::Other(format!(
                "the image was not built; see: incus start {BUILD_VM} && incus exec {BUILD_VM} -- tail -n 50 /var/log/agents-image.log"
            )));
        }
        self.run(&["stop", BUILD_VM], MAX_FILE)?;
        let alias = self.config.image.clone();
        self.run(
            &["publish", BUILD_VM, "--alias", &alias, "--reuse"],
            MAX_FILE,
        )?;
        self.remove(BUILD_VM)
    }

    fn remove(&mut self, vm: &str) -> Result<(), Error> {
        if self.state(vm)? != Vm::Missing {
            self.run(&["delete", "-f", vm], MAX_FILE)?;
        }
        Ok(())
    }

    /// Makes the sign-in VM if it is not there and starts it; it runs until the person stops it. Returns its name.
    pub fn sign_in_vm(&mut self) -> Result<String, Error> {
        // it holds the login: only ever in the closed network
        self.verify()?;
        let vm = self.config.signin_vm.clone();
        if self.state(&vm)? == Vm::Missing {
            let (image, profile) = (self.config.image.clone(), self.config.profile.clone());
            self.run(
                &[
                    "init",
                    &image,
                    &vm,
                    "--vm",
                    "-p",
                    &profile,
                    "-c",
                    "limits.cpu=2",
                    "-c",
                    "limits.memory=2GiB",
                    "-d",
                    SMALL_DISK,
                ],
                MAX_FILE,
            )?;
        }
        self.boot(&vm)?;
        // the shared volume is made owned by root
        let owner = format!("{}:{}", self.config.uid, self.config.gid);
        let folder = self.config.claude_config_dir.clone();
        self.must(&vm, true, &["chown", &owner, &folder])?;
        Ok(vm)
    }
}
