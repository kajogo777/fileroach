use anyhow::{Context, Result, bail, ensure};
use fileroach::{DEFAULT_IGNORES, Direction, validate_ignores};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fs, io,
    path::{Component, Path, PathBuf},
};

const CONFIG_NAME: &str = "fileroach.toml";
const MAX_ROOTS: usize = 64;

pub fn config_path(explicit: Option<&Path>) -> Result<PathBuf> {
    if let Some(path) = explicit {
        let path = path
            .canonicalize()
            .with_context(|| format!("open config {}", path.display()))?;
        ensure!(
            path.is_file(),
            "config {} must be a regular file",
            path.display()
        );
        return Ok(path);
    }
    let cwd = std::env::current_dir().context("open current directory")?;
    for directory in cwd.ancestors() {
        let path = directory.join(CONFIG_NAME);
        match fs::symlink_metadata(&path) {
            Ok(meta) => {
                ensure!(
                    meta.is_file(),
                    "select {} explicitly with --config",
                    path.display()
                );
                return Ok(path);
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error).context("look for Fileroach configuration"),
        }
    }
    bail!(
        "no fileroach.toml found. Run fileroach config --help for an example or select a file with --config"
    )
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Settings {
    #[serde(default)]
    ignore: Vec<String>,
    roots: BTreeMap<String, Root>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(untagged)]
pub enum Endpoint {
    Address(String),
    Command(Vec<String>),
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Root {
    #[serde(skip)]
    pub config_dir: PathBuf,
    pub local: PathBuf,
    pub remote: String,
    pub remote_endpoint: Endpoint,
    #[serde(default)]
    pub direction: Direction,
    #[serde(default)]
    pub ignore: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub token_env: Option<String>,
}

#[derive(Serialize)]
pub struct EffectiveSettings {
    pub built_in_ignore: &'static [&'static str],
    pub roots: BTreeMap<String, Root>,
}

impl EffectiveSettings {
    pub fn load(path: &Path, explicit: bool) -> Result<Self> {
        let base = path.parent().context("config needs a parent directory")?;
        let contents =
            fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
        let settings: Settings =
            toml::from_str(&contents).with_context(|| format!("parse {}", path.display()))?;
        ensure!(
            !settings.roots.is_empty(),
            "configure at least one [roots.NAME] entry"
        );
        ensure!(
            settings.roots.len() <= MAX_ROOTS,
            "configure at most {MAX_ROOTS} roots"
        );
        validate_ignores(&settings.ignore).context("validate shared ignores")?;
        let mut roots: BTreeMap<String, Root> = BTreeMap::new();
        let mut destinations = BTreeMap::<String, (String, PathBuf)>::new();
        for (name, mut root) in settings.roots {
            ensure!(
                !name.is_empty()
                    && !name.contains([':', '/', '\0'])
                    && !name.chars().any(char::is_control),
                "invalid root name {name:?}"
            );
            let remote = Path::new(&root.remote);
            ensure!(
                root.remote == "."
                    || (!root.remote.is_empty()
                        && remote
                            .components()
                            .all(|part| matches!(part, Component::Normal(_)))),
                "remote path for root {name:?} must be . or relative to its endpoint"
            );
            if root.remote != "." {
                root.remote = remote
                    .components()
                    .map(|part| part.as_os_str().to_str().expect("UTF-8 path"))
                    .collect::<Vec<_>>()
                    .join("/");
            }
            root.local = base
                .join(&root.local)
                .canonicalize()
                .with_context(|| format!("open local directory for root {name:?}"))?;
            ensure!(
                root.local.is_dir(),
                "local root {name:?} must be a directory"
            );
            ensure!(
                explicit || root.local.starts_with(base),
                "local root {name:?} is outside the config directory. Select this file explicitly with --config"
            );
            root.config_dir = base.into();
            root.remote_endpoint.validate(explicit)?;
            let network = matches!(&root.remote_endpoint, Endpoint::Address(addr) if crate::transport::is_network_peer(addr));
            ensure!(
                network == root.token_env.is_some(),
                "root {name:?} needs token_env for an authenticated network endpoint only"
            );
            if let Some(var) = &root.token_env {
                ensure!(
                    !var.is_empty() && !var.contains(['=', '\0']),
                    "invalid token_env for root {name:?}"
                );
            }

            let (host, remote) =
                crate::transport::destination(&root.remote_endpoint, root.remote_child())?;
            ensure!(
                host != "local:" || !overlap(&root.local, &remote),
                "local root {name:?} overlaps its remote directory"
            );
            for (other, entry) in &roots {
                ensure!(
                    !overlap(&root.local, &entry.local),
                    "local roots {name:?} and {other:?} overlap"
                );
                let (other_host, other_remote) = &destinations[other];
                ensure!(
                    host != *other_host || !overlap(&remote, other_remote),
                    "remote roots {name:?} and {other:?} overlap at the same endpoint"
                );
                ensure!(
                    (host != "local:" || !overlap(&remote, &entry.local))
                        && (other_host != "local:" || !overlap(other_remote, &root.local)),
                    "a local transport destination overlaps another local root"
                );
            }
            destinations.insert(name.clone(), (host, remote));
            let mut ignore = settings.ignore.clone();
            ignore.append(&mut root.ignore);
            if let Ok(relative) = path.strip_prefix(&root.local) {
                let name = relative
                    .to_str()
                    .context("config inside a root needs a UTF-8 filename")?;
                // A basename rule is intentional. Even a renamed copy of a centrally
                // selected config should not be copied within the same root.
                let name = Path::new(name)
                    .file_name()
                    .and_then(|name| name.to_str())
                    .context("config filename")?;
                if !DEFAULT_IGNORES.contains(&name) {
                    ignore.push(globset::escape(name));
                }
            }
            validate_ignores(&ignore)
                .with_context(|| format!("validate ignores for root {name:?}"))?;
            root.ignore = ignore;
            roots.insert(name, root);
        }
        Ok(Self {
            built_in_ignore: DEFAULT_IGNORES,
            roots,
        })
    }
}

fn overlap(a: &Path, b: &Path) -> bool {
    a.starts_with(b) || b.starts_with(a)
}

impl Root {
    pub fn remote_child(&self) -> Option<&str> {
        (self.remote != ".").then_some(self.remote.as_str())
    }
}

impl Endpoint {
    fn validate(&self, explicit: bool) -> Result<()> {
        match self {
            Self::Address(value) => {
                ensure!(
                    !value.is_empty() && !value.chars().any(char::is_control),
                    "invalid remote_endpoint"
                );
                if crate::transport::is_network_peer(value) {
                    ensure!(
                        explicit,
                        "select the config with --config to authorize an authenticated network endpoint"
                    );
                }
                crate::transport::validate_endpoint(value)
            }
            Self::Command(argv) => {
                ensure!(
                    explicit,
                    "select the config with --config to authorize a process transport"
                );
                ensure!(
                    argv.first().is_some_and(|program| !program.is_empty()),
                    "remote_endpoint must begin with a program"
                );
                Ok(())
            }
        }
    }

    pub fn display(&self) -> String {
        match self {
            Self::Address(endpoint) => redact(endpoint),
            Self::Command(_) => "process transport".into(),
        }
    }

    pub fn redact(&mut self) {
        match self {
            Self::Address(endpoint) => *endpoint = redact(endpoint),
            Self::Command(argv) => argv.truncate(1),
        }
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
