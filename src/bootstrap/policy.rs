use super::DEFAULT_ROOT_IGNORES;
use anyhow::{Context, Result, ensure};
use fileroach::{IgnoreRule, policy_matcher};
use serde::Serialize;
use std::{io, path::Path, process::Command};

#[derive(Serialize)]
pub(super) struct Policy {
    pub ignore: Vec<IgnoreRule>,
    excluded_tracked: Vec<String>,
}

impl Policy {
    pub fn print(&self) {
        println!(
            "Root ignore rules {}",
            serde_json::to_string(&self.ignore).expect("serialize rules")
        );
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

fn tracked_paths(root: &Path) -> Result<Vec<String>> {
    let out = git(root)
        .args(["ls-files", "-z", "--cached", "--", "."])
        .output()?;
    ensure!(
        out.status.success(),
        "could not read Git paths under {}",
        root.display()
    );
    out.stdout
        .split(|b| *b == 0)
        .filter(|p| !p.is_empty())
        .map(|p| std::str::from_utf8(p).map(str::to_owned))
        .collect::<Result<_, _>>()
        .context("tracked paths must be UTF-8")
}

#[cfg(target_os = "macos")]
fn disk_spelling(root: &Path, path: &str) -> Result<String> {
    use std::fs;
    use unicode_normalization::UnicodeNormalization;

    if path.is_ascii() {
        return Ok(path.into());
    }
    let mut directory = root.to_owned();
    let mut spelling = Vec::new();
    for component in path.split('/') {
        let mut actual = component.to_owned();
        if !component.is_ascii() {
            let mut equivalent = None;
            let mut ambiguous = false;
            let entries = match fs::read_dir(&directory) {
                Ok(entries) => entries,
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                    ) =>
                {
                    return Ok(path.into());
                }
                Err(e) => return Err(e.into()),
            };
            for entry in entries {
                let Ok(name) = entry?.file_name().into_string() else {
                    continue;
                };
                if name == component {
                    equivalent = Some(name);
                    ambiguous = false;
                    break;
                }
                if name.nfd().eq(component.nfd()) {
                    ambiguous |= equivalent.replace(name).is_some();
                }
            }
            ensure!(
                !ambiguous,
                "ambiguous Unicode spelling for tracked path {path:?}"
            );
            if let Some(name) = equivalent {
                actual = name;
            }
        }
        directory.push(&actual);
        spelling.push(actual);
    }
    Ok(spelling.join("/"))
}

pub(super) fn initial(root: &Path, original: Option<&str>) -> Result<Policy> {
    let mut policy = Policy {
        ignore: DEFAULT_ROOT_IGNORES
            .iter()
            .copied()
            .map(IgnoreRule::from)
            .collect(),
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
    let tracked = tracked_paths(root)?;
    let mut exclusions: Vec<_> = fileroach::DEFAULT_IGNORES
        .iter()
        .copied()
        .map(IgnoreRule::from)
        .collect();
    exclusions.push(".git".into());
    if let Some(config) = original {
        let doc = toml::from_str::<toml::Value>(config)?;
        if let Some(values) = doc.get("ignore") {
            exclusions.extend(values.clone().try_into::<Vec<IgnoreRule>>()?);
        }
    }
    let excluded = policy_matcher(&exclusions)?;
    policy.excluded_tracked = tracked.iter().filter(|p| excluded(p)).cloned().collect();
    for rule in &mut policy.ignore {
        let IgnoreRule::Glob(pattern) = rule else {
            continue;
        };
        if pattern == ".git" {
            continue;
        }
        let matches = policy_matcher(&[IgnoreRule::Glob(pattern.clone())])?;
        let except: Vec<_> = tracked
            .iter()
            .filter(|p| !excluded(p) && matches(p))
            .cloned()
            .collect();
        #[cfg(target_os = "macos")]
        let except = except
            .iter()
            .map(|path| disk_spelling(root, path))
            .collect::<Result<Vec<_>>>()?;
        if !except.is_empty() {
            *rule = IgnoreRule::WithExceptions {
                pattern: pattern.clone(),
                except,
            };
        }
    }
    fileroach::validate_ignores(&policy.ignore)?;
    Ok(policy)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn excluded_template_keeps_the_env_default() -> Result<()> {
        let repo = tempfile::tempdir()?;
        let root = repo.path();
        ensure!(
            git(root).args(["init", "-q"]).status()?.success(),
            "git init failed"
        );
        std::fs::create_dir(root.join("private"))?;
        std::fs::write(root.join("private/.env.example"), "fixture")?;
        ensure!(
            git(root)
                .args(["add", "private/.env.example"])
                .status()?
                .success(),
            "git add failed"
        );
        let policy = initial(root, Some("ignore = ['private']"))?;
        assert_eq!(
            policy.ignore,
            DEFAULT_ROOT_IGNORES
                .iter()
                .copied()
                .map(IgnoreRule::from)
                .collect::<Vec<_>>()
        );
        assert_eq!(policy.excluded_tracked, ["private/.env.example"]);
        Ok(())
    }
}
