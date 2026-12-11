use super::DEFAULT_ROOT_IGNORES;
use anyhow::{Context, Result, ensure};
use fileroach::policy_matcher;
use serde::Serialize;
use std::{collections::BTreeSet, io, path::Path, process::Command};

#[derive(Serialize)]
pub(super) struct Policy {
    pub ignore: Vec<String>,
    narrowed: Vec<String>,
    excluded_tracked: Vec<String>,
}

impl Policy {
    pub fn print(&self) {
        println!("Root ignore rules {:?}", self.ignore);
        if !self.narrowed.is_empty() {
            println!(
                "Narrowed {:?} to include tracked files. Future matching names sync unless excluded.",
                self.narrowed
            );
        }
        if !self.excluded_tracked.is_empty() {
            println!(
                "Other configured or reserved rules exclude tracked paths {:?}",
                self.excluded_tracked
            );
        }
    }
}

fn git(root: &Path) -> Command {
    let mut command = Command::new("git");
    command.arg("-C").arg(root);
    for key in [
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_INDEX_FILE",
        "GIT_COMMON_DIR",
    ] {
        command.env_remove(key);
    }
    command
}

fn paths(root: &Path, selection: &str, pathspec: &[&str]) -> Result<Vec<String>> {
    let out = git(root)
        .args(["ls-files", "-z", selection, "--"])
        .args(pathspec)
        .output()?;
    ensure!(
        out.status.success(),
        "could not read Git paths under {}",
        root.display()
    );
    Ok(out
        .stdout
        .split(|b| *b == 0)
        .filter(|p| !p.is_empty())
        .filter_map(|p| std::str::from_utf8(p).ok().map(str::to_owned))
        .collect())
}

pub(super) fn initial(root: &Path, original: Option<&str>) -> Result<Policy> {
    let mut policy = Policy {
        ignore: DEFAULT_ROOT_IGNORES.iter().map(|s| s.to_string()).collect(),
        narrowed: Vec::new(),
        excluded_tracked: Vec::new(),
    };
    match git(root)
        .args(["rev-parse", "--is-inside-work-tree"])
        .output()
    {
        Ok(out) if out.status.success() && out.stdout == b"true\n" => {}
        Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e.into()),
        _ => {
            for ancestor in root.ancestors() {
                ensure!(
                    !ancestor.join(".git").try_exists()?,
                    "Git could not inspect this checkout; make its index readable with git before bootstrapping"
                );
            }
            return Ok(policy);
        }
    }
    let tracked = paths(root, "--cached", &["."])?;
    let mut exclusions = fileroach::DEFAULT_IGNORES
        .iter()
        .map(|s| s.to_string())
        .collect::<Vec<_>>();
    if let Some(config) = original {
        let doc = toml::from_str::<toml::Value>(config)?;
        if let Some(values) = doc.get("ignore").and_then(toml::Value::as_array) {
            exclusions.extend(
                values
                    .iter()
                    .filter_map(toml::Value::as_str)
                    .map(str::to_owned),
            );
        }
    }
    let excluded = policy_matcher(&exclusions)?;
    policy.excluded_tracked = tracked.iter().filter(|p| excluded(p)).cloned().collect();
    for rule in [".env", ".env.*"] {
        let matches = policy_matcher(&[rule.to_owned()])?;
        if tracked.iter().any(|p| matches(p)) {
            policy.ignore.retain(|s| s != rule);
            policy.narrowed.push(rule.to_owned());
        }
    }
    if policy.narrowed.is_empty() {
        return Ok(policy);
    }
    // Include Git-ignored untracked secrets too. Limit the Git walk to env names.
    let untracked = paths(
        root,
        "--others",
        &[":(icase,glob)**/.env*", ":(icase,glob)**/.env*/**"],
    )?;
    let narrowed = policy_matcher(&policy.narrowed)?;
    let mut exact = BTreeSet::new();
    for path in untracked.iter().filter(|p| narrowed(p)) {
        let mut prefix = String::new();
        for part in path.split('/') {
            if !prefix.is_empty() {
                prefix.push('/');
            }
            prefix.push_str(part);
            if narrowed(&prefix) {
                // A directory containing tracked files must stay traversable.
                if tracked.iter().any(|p| p.starts_with(&format!("{prefix}/"))) {
                    continue;
                }
                exact.insert(globset::escape(&prefix));
                break;
            }
        }
    }
    let matches = policy_matcher(&exact.iter().cloned().collect::<Vec<_>>())?;
    ensure!(
        !tracked.iter().any(|p| matches(p)),
        "cannot exclude an untracked env path without also excluding a tracked path under this root; move the untracked file or configure the root manually"
    );
    policy.ignore.extend(exact);
    fileroach::validate_ignores(&policy.ignore).context("validate generated ignore rules")?;
    Ok(policy)
}
