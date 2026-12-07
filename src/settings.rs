use anyhow::{Context, Result};
use bento::Direction;
use serde::{Deserialize, Serialize};
use std::{fs, io, path::Path};

#[derive(Default, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct Settings {
    pub peer: Option<String>,
    pub direction: Direction,
    pub ignore: Vec<String>,
}

impl Settings {
    pub fn load(root: &Path, peer: Option<String>) -> Result<Self> {
        let path = root.join("bento.toml");
        let mut settings = match fs::read_to_string(&path) {
            Ok(contents) => toml::from_str::<Self>(&contents)
                .with_context(|| format!("parse {}", path.display()))?,
            Err(error) if error.kind() == io::ErrorKind::NotFound => Self::default(),
            Err(error) => return Err(error).with_context(|| format!("read {}", path.display())),
        };
        if peer.is_some() {
            settings.peer = peer;
        }
        Ok(settings)
    }
}
