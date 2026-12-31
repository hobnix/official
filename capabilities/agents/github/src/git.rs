//! The bundle of a task VM (ADR 0055 V9). It is hostile data: nothing of it is checked out, built or run. It is fetched into a bare
//! repository with hooks off and every object checked, looked at, and pushed only when it holds to the rules.

use std::io::Write as _;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::Command;

use agents_forge::{Error, Push};

use crate::text::{attributes_an_ai, base64};

const MAX_COMMITS: usize = 500;
/// Always held, whatever the settings say.
const HELD_FOLDERS: [&str; 2] = [".github", ".claude"];
const HELD_FILES: [&str; 1] = ["claude.md"];

pub(crate) struct Git {
    /// The address of the repository, without the token.
    pub remote: String,
    pub dir: PathBuf,
    pub bare: PathBuf,
    /// The unprivileged user that reads the bundle (V9); none = the own user (tests).
    pub user: Option<(u32, u32)>,
}

fn failed(what: &str, why: impl std::fmt::Display) -> Error {
    Error(format!("{what}: {why}"))
}

/// Removes its file when it is dropped.
struct Temporary(PathBuf);

impl Drop for Temporary {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

impl Git {
    /// A file of this user only, gone when dropped.
    fn temporary(&self, name: &str, content: &[u8]) -> Result<Temporary, Error> {
        let path = self.dir.join(name);
        let _ = std::fs::remove_file(&path);
        let mut file = std::fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(&path)
            .map_err(|e| failed("temporary file", e))?;
        let temporary = Temporary(path);
        file.write_all(content)
            .map_err(|e| failed("temporary file", e))?;
        // on the open file, not on its name: the folder is the other user's, who could put a link there
        if let Some((uid, gid)) = self.user {
            std::os::unix::fs::fchown(&file, Some(uid), Some(gid))
                .map_err(|e| failed("chown", e))?;
        }
        Ok(temporary)
    }

    fn run(&self, args: &[&str]) -> Result<Vec<u8>, Error> {
        let mut command = Command::new("git");
        command
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("HOME", &self.dir)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_TERMINAL_PROMPT", "0")
            .current_dir(&self.dir)
            .args([
                "-c",
                "core.hooksPath=/dev/null",
                "-c",
                "transfer.fsckObjects=true",
            ])
            .args(args);
        if let Some((uid, gid)) = self.user {
            command.uid(uid).gid(gid);
        }
        let out = command.output().map_err(|e| failed("git", e))?;
        if out.status.success() {
            return Ok(out.stdout);
        }
        let what = args.iter().find(|a| {
            matches!(
                **a,
                "init"
                    | "rev-parse"
                    | "symbolic-ref"
                    | "bundle"
                    | "fetch"
                    | "merge-base"
                    | "rev-list"
                    | "log"
                    | "push"
            )
        });
        let why: String = String::from_utf8_lossy(&out.stderr)
            .chars()
            .take(300)
            .collect();
        Err(failed(&format!("git {}", what.unwrap_or(&"")), why.trim()))
    }

    /// The folder is made and given away once, while its name is still root's to choose; the repository in it is made by `git` itself,
    /// as the other user.
    fn prepare(&self) -> Result<String, Error> {
        if !self.dir.exists() {
            std::fs::DirBuilder::new()
                .mode(0o700)
                .create(&self.dir)
                .map_err(|e| failed("git folder", e))?;
            if let Some((uid, gid)) = self.user {
                std::os::unix::fs::lchown(&self.dir, Some(uid), Some(gid))
                    .map_err(|e| failed("chown", e))?;
            }
        }
        let bare = self.bare.to_string_lossy().into_owned();
        if !self.bare.join("HEAD").exists() {
            self.run(&["init", "--bare", "--quiet", &bare])?;
        }
        Ok(format!("--git-dir={bare}"))
    }

    /// Fetches or pushes with the token in a file that git includes: never in the command line or the environment.
    fn with_token(&self, token: &str, git_dir: &str, args: &[&str]) -> Result<(), Error> {
        let header = base64(format!("x-access-token:{token}").as_bytes(), false);
        let config = self.temporary(
            "auth",
            format!("[http]\n\textraHeader = AUTHORIZATION: basic {header}\n").as_bytes(),
        )?;
        let include = format!("include.path={}", config.0.display());
        let mut all = vec!["-c", include.as_str(), git_dir];
        all.extend_from_slice(args);
        self.run(&all).map(|_| ())
    }

    /// A bundle of the base branch as it is now, and its head: what a task VM starts from.
    pub fn source(
        &self,
        token: &str,
        base_branch: &str,
        name: &str,
    ) -> Result<(PathBuf, String), Error> {
        let git_dir = self.prepare()?;
        let fetch = format!("+refs/heads/{base_branch}:refs/heads/{base_branch}");
        self.with_token(
            token,
            &git_dir,
            &["fetch", "--quiet", "--no-tags", &self.remote, &fetch],
        )?;
        let head_ref = format!("refs/heads/{base_branch}");
        let head = self.run(&[&git_dir, "rev-parse", "--verify", &head_ref])?;
        let head = String::from_utf8_lossy(&head).trim().to_string();
        // HEAD of the bundle, so that a clone of it has a branch
        self.run(&[&git_dir, "symbolic-ref", "HEAD", &head_ref])?;
        let file = self.dir.join(name);
        let path = file.to_string_lossy().into_owned();
        self.run(&[
            &git_dir, "bundle", "create", "--quiet", &path, "HEAD", &head_ref,
        ])?;
        Ok((file, head))
    }

    /// Checks the bundle and pushes it, never by force. `released` is the head whose held paths a person released.
    pub fn push(&self, token: &str, wanted: &Wanted<'_>) -> Result<Push, Error> {
        let git_dir = self.prepare()?;
        let size = std::fs::metadata(wanted.bundle)
            .map_err(|e| failed("bundle", e))?
            .len();
        if size > wanted.max {
            return Ok(Push::Refused(format!(
                "the bundle has {size} bytes, more than the limit"
            )));
        }
        let content = std::fs::read(wanted.bundle).map_err(|e| failed("bundle", e))?;
        let copy = self.temporary("in.bundle", &content)?;
        let file = copy.0.to_string_lossy().into_owned();
        let branch_ref = format!("refs/heads/{}", wanted.branch);
        let heads = self.run(&[&git_dir, "bundle", "list-heads", &file])?;
        let heads = String::from_utf8_lossy(&heads);
        let lines: Vec<&str> = heads.lines().collect();
        let head = match lines.as_slice() {
            [line] => line
                .split_once(' ')
                .filter(|(_, name)| *name == branch_ref)
                .map(|(sha, _)| sha),
            _ => None,
        };
        let Some(head) = head else {
            return Ok(Push::Refused(format!(
                "the bundle must hold the branch {} and nothing else",
                wanted.branch
            )));
        };
        let base = format!("+refs/heads/{}:refs/agents/base", wanted.base);
        self.with_token(
            token,
            &git_dir,
            &["fetch", "--quiet", "--no-tags", &self.remote, &base],
        )?;
        let fetch = format!("+{branch_ref}:refs/agents/bundle");
        self.run(&[&git_dir, "fetch", "--quiet", "--no-tags", &file, &fetch])?;
        // V9: it descends from the commit the task started from
        if self
            .run(&[
                &git_dir,
                "merge-base",
                "--is-ancestor",
                wanted.start,
                "refs/agents/bundle",
            ])
            .is_err()
        {
            return Ok(Push::Refused(format!(
                "the branch does not come from the {} the task started from",
                wanted.base
            )));
        }
        let range = "refs/agents/base..refs/agents/bundle";
        let commits = self.run(&[&git_dir, "rev-list", range])?;
        let commits = String::from_utf8_lossy(&commits).lines().count();
        if commits == 0 || commits > MAX_COMMITS {
            return Ok(Push::Refused(format!("the branch has {commits} commits")));
        }
        let messages = self.run(&[&git_dir, "log", "--format=%an <%ae>%n%B", range])?;
        if String::from_utf8_lossy(&messages)
            .lines()
            .any(attributes_an_ai)
        {
            return Ok(Push::Refused(
                "a commit message names an AI tool as author: remove that line".into(),
            ));
        }
        // the paths of every commit, not only of the result: a change that is taken back is still pushed. `-c`: what a merge changed itself
        let names = self.run(&[
            &git_dir,
            "log",
            "-z",
            "-c",
            "--no-renames",
            "--name-only",
            "--format=",
            range,
        ])?;
        let mut paths: Vec<String> = names
            .split(|b| *b == 0)
            .map(|p| {
                String::from_utf8_lossy(p)
                    .trim_start_matches('\n')
                    .to_string()
            })
            .filter(|p| !p.is_empty() && is_held(p, wanted.held))
            .collect();
        paths.sort();
        paths.dedup();
        if !paths.is_empty() && wanted.released != Some(head) {
            return Ok(Push::Held {
                head: head.to_string(),
                paths,
            });
        }
        let refspec = format!("refs/agents/bundle:{branch_ref}");
        self.with_token(
            token,
            &git_dir,
            &["push", "--quiet", &self.remote, &refspec],
        )?;
        Ok(Push::Done)
    }
}

pub(crate) struct Wanted<'a> {
    pub base: &'a str,
    /// The recorded commit.
    pub start: &'a str,
    pub branch: &'a str,
    pub bundle: &'a Path,
    pub max: u64,
    /// Path prefixes of the settings, beside the ones that are always held.
    pub held: &'a [String],
    pub released: Option<&'a str>,
}

pub(crate) fn is_held(path: &str, extra: &[String]) -> bool {
    let lower = path.to_lowercase();
    let mut parts: Vec<&str> = lower.split('/').collect();
    let file = parts.pop().unwrap_or_default();
    HELD_FILES.contains(&file)
        || parts
            .iter()
            .chain([&file])
            .any(|p| HELD_FOLDERS.contains(p))
        || extra.iter().any(|prefix| {
            let prefix = prefix.trim_end_matches('/').to_lowercase();
            lower == prefix || lower.starts_with(&format!("{prefix}/"))
        })
}
