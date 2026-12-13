use anyhow::{Context, Result, ensure};
use std::{
    fs, io,
    path::{Path, PathBuf},
};

const CONFIG_NAME: &str = "fileroach.toml";

pub fn config_path(explicit: Option<&Path>) -> Result<PathBuf> {
    find_config(explicit)?.context(
        "no fileroach.toml found. Run fileroach config --help for an example or select a file with --config",
    )
}

pub(crate) fn find_config(explicit: Option<&Path>) -> Result<Option<PathBuf>> {
    if let Some(path) = explicit {
        let path = path
            .canonicalize()
            .with_context(|| format!("open config {}", path.display()))?;
        ensure!(
            path.is_file(),
            "config {} must be a regular file",
            path.display()
        );
        return Ok(Some(path));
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
                return Ok(Some(path));
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error).context("look for Fileroach configuration"),
        }
    }
    Ok(None)
}
