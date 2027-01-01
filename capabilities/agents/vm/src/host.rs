//! The one place that starts `incus`. Every call has a time limit and a limit on what is read back: the other end is a VM
//! that a build of the repository may have taken over.

use std::io::{Read as _, Write as _};
use std::process::{Command, Stdio};

use agents_runtime::Error;

/// Seconds a single `incus` call may take (a VM is created from a local image).
const TIME_LIMIT: &str = "600";
/// Building the image: the steps inside the build VM, and packing its disk.
const BUILD_TIME_LIMIT: &str = "2400";

fn time_limit(args: &[&str]) -> &'static str {
    if args.contains(&crate::image::SCRIPT) || args.first() == Some(&"publish") {
        BUILD_TIME_LIMIT
    } else {
        TIME_LIMIT
    }
}

pub struct Output {
    pub code: i32,
    pub out: Vec<u8>,
}

impl Output {
    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.out).into_owned()
    }
}

pub trait Host {
    /// Memory of the server that a new VM could have, in bytes. `None` when it cannot be read.
    fn free_memory(&mut self) -> Option<u64>;
    /// Runs `incus` with these arguments. More than `max` bytes of output are cut off.
    fn incus(&mut self, args: &[&str], max: u64) -> Result<Output, Error>;
    /// The same, with the output written to a file of the server. False when there was more than `max`.
    fn incus_to_file(
        &mut self,
        args: &[&str],
        file: &std::path::Path,
        max: u64,
    ) -> Result<bool, Error>;
}

pub struct Incus {
    pub program: String,
}

impl Incus {
    fn spawn(&self, args: &[&str]) -> Result<std::process::Child, Error> {
        Command::new("timeout")
            .arg(time_limit(args))
            .arg(&self.program)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| Error::Other(format!("incus: {e}")))
    }
}

fn copy(
    child: &mut std::process::Child,
    to: &mut dyn std::io::Write,
    max: u64,
) -> Result<u64, Error> {
    let out = child
        .stdout
        .take()
        .ok_or_else(|| Error::Other("incus: no output".into()))?;
    let n = std::io::copy(&mut out.take(max + 1), to)
        .map_err(|e| Error::Other(format!("incus: {e}")))?;
    if n > max {
        let _ = child.kill();
    }
    Ok(n)
}

/// `MemAvailable`, and what ZFS would give back of its cache: the kernel does not count that as available.
fn available(meminfo: &str, arcstats: &str) -> Option<u64> {
    let free: u64 = meminfo
        .lines()
        .find_map(|l| l.strip_prefix("MemAvailable:"))?
        .split_whitespace()
        .next()?
        .parse()
        .ok()?;
    let arc = |name: &str| {
        arcstats.lines().find_map(|l| {
            let mut words = l.split_whitespace();
            (words.next() == Some(name)).then(|| words.nth(1)?.parse::<u64>().ok())?
        })
    };
    let cache = arc("size")
        .unwrap_or(0)
        .saturating_sub(arc("c_min").unwrap_or(0));
    Some(free * 1024 + cache)
}

impl Host for Incus {
    fn free_memory(&mut self) -> Option<u64> {
        let read = |path| std::fs::read_to_string(path).unwrap_or_default();
        available(
            &read("/proc/meminfo"),
            &read("/proc/spl/kstat/zfs/arcstats"),
        )
    }

    fn incus(&mut self, args: &[&str], max: u64) -> Result<Output, Error> {
        let mut child = self.spawn(args)?;
        let mut out = Vec::new();
        let n = copy(&mut child, &mut out, max)?;
        let status = child
            .wait()
            .map_err(|e| Error::Other(format!("incus: {e}")))?;
        out.truncate(usize::try_from(max).unwrap_or(usize::MAX));
        let code = if n > max {
            0
        } else {
            status.code().unwrap_or(-1)
        };
        Ok(Output { code, out })
    }

    fn incus_to_file(
        &mut self,
        args: &[&str],
        file: &std::path::Path,
        max: u64,
    ) -> Result<bool, Error> {
        let mut to = std::fs::File::create(file).map_err(|e| Error::Other(format!("{e}")))?;
        let mut child = self.spawn(args)?;
        let n = copy(&mut child, &mut to, max)?;
        let status = child
            .wait()
            .map_err(|e| Error::Other(format!("incus: {e}")))?;
        to.flush().map_err(|e| Error::Other(format!("{e}")))?;
        if n <= max && !status.success() {
            return Err(Error::Other("incus: the file could not be read".into()));
        }
        Ok(n <= max)
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn free_memory_counts_the_cache_of_zfs() {
        let meminfo = "MemTotal: 100 kB\nMemAvailable:       10 kB\n";
        assert_eq!(super::available(meminfo, ""), Some(10 * 1024));
        let arc = "name type data\nc_min 4 1000\nsize 4 5000\n";
        assert_eq!(super::available(meminfo, arc), Some(10 * 1024 + 4000));
        assert_eq!(super::available("", arc), None);
    }
}
