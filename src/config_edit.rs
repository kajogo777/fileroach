use crate::native::Config;
use anyhow::{Context, Result, ensure};
use clap::Subcommand;
use std::{fs, io::Write, path::Path};

#[derive(Subcommand)]
pub enum Action {
    /// Validate and format the source TOML, preserving comments.
    Fmt {
        /// Fail if the configuration needs formatting, without writing it.
        #[arg(long)]
        check: bool,
    },
}

impl Action {
    pub fn run(self, path: &Path, explicit: bool, json: bool) -> Result<()> {
        let Self::Fmt { check } = self;
        let source =
            fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
        ensure!(
            Config::parse(path, &source, explicit)?.is_some(),
            "{} needs a symmetric peer configuration",
            path.display()
        );
        let formatted = taplo::formatter::format(&source, Default::default());
        let changed = formatted != source;
        if changed {
            ensure!(
                !check,
                "{} needs formatting. Run fileroach config fmt.",
                path.display()
            );
            rewrite(path, &source, &formatted)?;
        }
        if json {
            println!(
                "{}",
                serde_json::json!({
                    "type": "config_formatted", "file": path, "changed": changed
                })
            );
        } else if changed {
            println!("Formatted {}", path.display());
        } else {
            println!("{} is valid and formatted.", path.display());
        }
        Ok(())
    }
}

fn rewrite(path: &Path, source: &str, formatted: &str) -> Result<()> {
    ensure!(
        toml::from_str::<toml::Value>(source)? == toml::from_str::<toml::Value>(formatted)?,
        "formatter changed the meaning of {}",
        path.display()
    );
    let parent = path.parent().context("config needs a parent directory")?;
    let mut stage = tempfile::Builder::new()
        .prefix(".fileroach-config-")
        .tempfile_in(parent)?;
    stage.write_all(formatted.as_bytes())?;
    stage
        .as_file()
        .set_permissions(fs::metadata(path)?.permissions())?;
    stage.as_file().sync_all()?;
    ensure!(
        fs::read_to_string(path)? == source,
        "{} changed during formatting. Run the formatter again.",
        path.display()
    );
    stage
        .persist(path)
        .with_context(|| format!("replace {}", path.display()))?;
    fs::File::open(parent)?.sync_all()?;
    Ok(())
}
