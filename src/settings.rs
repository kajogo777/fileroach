use anyhow::{Context, Result, ensure};
use fileroach::{DEFAULT_IGNORES, Direction, validate_ignores};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fs, io,
    path::{Component, Path, PathBuf},
};

const CONFIG_NAMES: [&str; 2] = ["fileroach.toml", "bento.toml"];

pub fn workspace(explicit: Option<&Path>) -> Result<PathBuf> {
    if let Some(path) = explicit {
        return Ok(path.to_owned());
    }
    let cwd = std::env::current_dir().context("open current directory")?;
    for directory in cwd.ancestors() {
        for name in CONFIG_NAMES {
            match fs::symlink_metadata(directory.join(name)) {
                Ok(_) => return Ok(directory.to_owned()),
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error).context("look for workspace configuration"),
            }
        }
    }
    Ok(cwd)
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Settings {
    #[serde(alias = "peer")]
    remote: Option<String>,
    direction: Direction,
    ignore: Vec<String>,
    roots: BTreeMap<String, Root>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Root {
    local: PathBuf,
    remote: PathBuf,
    direction: Option<Direction>,
    #[serde(default)]
    ignore: Vec<String>,
}

#[derive(Serialize)]
pub struct EffectiveSettings {
    pub remote: Option<String>,
    pub built_in_ignore: &'static [&'static str],
    pub roots: BTreeMap<String, EffectiveRoot>,
}

#[derive(Serialize)]
pub struct EffectiveRoot {
    pub local: PathBuf,
    pub remote: Option<String>,
    pub direction: Direction,
    pub ignore: Vec<String>,
}

impl EffectiveSettings {
    pub fn redact_remote(&mut self) {
        if let Some(remote) = self.remote.take() {
            self.remote = Some(redact(&remote));
        }
    }

    pub fn load(base: &Path, remote: Option<String>) -> Result<Self> {
        let base = base
            .canonicalize()
            .with_context(|| format!("open workspace {}", base.display()))?;
        let mut path = base.join(CONFIG_NAMES[0]);
        let contents = match fs::read_to_string(&path) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                path = base.join(CONFIG_NAMES[1]);
                fs::read_to_string(&path)
            }
            result => result,
        };
        let settings = match contents {
            Ok(contents) => toml::from_str::<Settings>(&contents)
                .with_context(|| format!("parse {}", path.display()))?,
            Err(error) if error.kind() == io::ErrorKind::NotFound => Settings::default(),
            Err(error) => return Err(error).with_context(|| format!("read {}", path.display())),
        };
        validate_ignores(&settings.ignore).context("validate workspace ignores")?;
        let mut roots: BTreeMap<String, EffectiveRoot> = BTreeMap::new();
        if settings.roots.is_empty() {
            roots.insert(
                String::new(),
                EffectiveRoot {
                    local: base,
                    remote: None,
                    direction: settings.direction,
                    ignore: settings.ignore,
                },
            );
        } else {
            for (name, root) in settings.roots {
                ensure!(
                    !name.is_empty() && !name.contains([':', '/', '\0']),
                    "invalid root name {name:?}"
                );
                ensure!(
                    !root.remote.as_os_str().is_empty()
                        && root
                            .remote
                            .components()
                            .all(|component| matches!(component, Component::Normal(_))),
                    "remote path for root {name:?} must be strictly beneath the authorized directory"
                );
                let remote = root
                    .remote
                    .components()
                    .map(|p| p.as_os_str().to_str())
                    .collect::<Option<Vec<_>>>()
                    .context("remote root must use UTF-8")?
                    .join("/");
                let local = base
                    .join(root.local)
                    .canonicalize()
                    .with_context(|| format!("open local directory for root {name:?}"))?;
                ensure!(local.is_dir(), "local root {name:?} must be a directory");
                ensure!(
                    local.starts_with(&base),
                    "local root {name:?} must be beneath the selected workspace"
                );
                for (other, entry) in &roots {
                    let remote_path = Path::new(&remote);
                    let other_remote = Path::new(entry.remote.as_deref().expect("explicit root"));
                    ensure!(
                        !local.starts_with(&entry.local) && !entry.local.starts_with(&local),
                        "local roots {name:?} and {other:?} overlap"
                    );
                    ensure!(
                        !remote_path.starts_with(other_remote)
                            && !other_remote.starts_with(remote_path),
                        "remote roots {name:?} and {other:?} overlap"
                    );
                }
                let mut ignore = settings.ignore.clone();
                ignore.extend(root.ignore);
                validate_ignores(&ignore)
                    .with_context(|| format!("validate ignores for root {name:?}"))?;
                roots.insert(
                    name,
                    EffectiveRoot {
                        local,
                        remote: Some(remote),
                        direction: root.direction.unwrap_or(settings.direction),
                        ignore,
                    },
                );
            }
        }
        Ok(Self {
            remote: remote.or(settings.remote),
            built_in_ignore: DEFAULT_IGNORES,
            roots,
        })
    }
}

fn redact(endpoint: &str) -> String {
    let Some((scheme, rest)) = endpoint.split_once("://") else {
        return endpoint.to_owned();
    };
    let rest = rest.split(['?', '#']).next().unwrap_or(rest);
    let split = rest.find('/').unwrap_or(rest.len());
    let (authority, path) = rest.split_at(split);
    let authority = match authority.rsplit_once('@') {
        Some((user, host)) if user.contains(':') || scheme != "ssh" => format!("<redacted>@{host}"),
        _ => authority.to_owned(),
    };
    format!("{scheme}://{authority}{path}")
}

#[cfg(test)]
mod tests {
    use super::{EffectiveSettings, fs, redact};

    #[test]
    fn config_falls_back_to_bento_and_prefers_fileroach() {
        let workspace = tempfile::tempdir().unwrap();
        let base = workspace.path();
        fs::write(base.join("bento.toml"), "peer = 'local:/legacy'").unwrap();
        let legacy = EffectiveSettings::load(base, None).unwrap();
        assert_eq!(legacy.remote.as_deref(), Some("local:/legacy"));
        assert!(legacy.built_in_ignore.contains(&"bento.toml"));
        fs::write(base.join("fileroach.toml"), "remote = 'local:/current'").unwrap();
        let current = EffectiveSettings::load(base, None).unwrap();
        assert_eq!(current.remote.as_deref(), Some("local:/current"));
        assert!(current.built_in_ignore.contains(&"fileroach.toml"));
    }

    #[test]
    fn effective_remote_redacts_explicit_credentials() {
        assert_eq!(
            redact("https://user:secret@host/path?token=private"),
            "https://<redacted>@host/path"
        );
        assert_eq!(
            redact("ssh://developer@host/project"),
            "ssh://developer@host/project"
        );
    }

    #[test]
    fn configured_local_roots_stay_within_the_selected_workspace() {
        let workspace = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let base = workspace.path();
        std::os::unix::fs::symlink(outside.path(), base.join("linked")).unwrap();
        fs::write(
            base.join("fileroach.toml"),
            "[roots.project]\nlocal = 'linked'\nremote = 'project'\n",
        )
        .unwrap();
        let error = EffectiveSettings::load(base, None).err().unwrap();
        assert!(error.to_string().contains("beneath the selected workspace"));
    }
}
