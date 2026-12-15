use crate::native::Config;
use anyhow::{Context, Result, ensure};
use clap::Subcommand;
use std::{fs, io::Write, path::Path};
use toml_edit::DocumentMut;

#[derive(Subcommand)]
pub enum Action {
    /// Validate and format the source TOML, preserving comments.
    Fmt {
        /// Fail if the configuration needs formatting, without writing it.
        #[arg(long)]
        check: bool,
    },
}

// Only replace whitespace at assignment boundaries. Keep inline comments,
// multiline arrays and strings, quoted keys and table decorations intact.
fn format_config(source: &str) -> Result<String> {
    fn assignments(table: &mut toml_edit::Table) {
        for (mut key, item) in table.iter_mut() {
            if let Some(child) = item.as_table_mut() {
                assignments(child);
            } else if let Some(value) = item.as_value_mut() {
                key.leaf_decor_mut().set_suffix(" ");
                value.decor_mut().set_prefix(" ");
            }
        }
    }
    let mut doc = source.parse::<DocumentMut>()?;
    assignments(doc.as_table_mut());
    Ok(doc.to_string())
}

impl Action {
    pub fn run(self, path: &Path, explicit: bool, json: bool) -> Result<()> {
        let Self::Fmt { check } = self;
        let _lock = lock_directory(path)?;
        let source = crate::native::read_config(path)?;
        Config::parse(path, &source, explicit)?;
        let formatted = format_config(&source)?;
        let changed = formatted != source;
        if changed {
            ensure!(
                !check,
                "{} needs formatting. Run fileroach config fmt.",
                path.display()
            );
            ensure!(
                toml::from_str::<toml::Value>(&source)?
                    == toml::from_str::<toml::Value>(&formatted)?,
                "formatter changed the meaning of {}",
                path.display()
            );
            replace(path, &source, &formatted)?;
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

pub(crate) fn lock_directory(path: &Path) -> Result<fs::File> {
    // Serialize cooperating edits without leaving a lock file next to the config.
    let parent = path.parent().context("config needs a parent directory")?;
    let directory = fs::File::open(parent)?;
    directory
        .lock()
        .with_context(|| format!("lock {}", parent.display()))?;
    Ok(directory)
}

pub(crate) fn append_bootstrap(
    path: &Path,
    source: &str,
    addition: &str,
    explicit: bool,
) -> Result<String> {
    let mut document = source.parse::<DocumentMut>()?;
    let mut addition = addition.parse::<DocumentMut>()?;
    for section in ["peers", "roots"] {
        let items = addition
            .remove(section)
            .context("incomplete bootstrap config")?;
        if let Some(existing) = document.get_mut(section) {
            let existing = existing
                .as_table_like_mut()
                .context("expected a config table")?;
            for (name, item) in items
                .as_table_like()
                .context("expected a bootstrap table")?
                .iter()
            {
                ensure!(
                    !existing.contains_key(name),
                    "{section}.{name} already exists"
                );
                existing.insert(name, item.clone());
            }
        } else {
            document[section] = items;
        }
    }
    let updated = document.to_string();
    Config::parse(path, &updated, explicit)?;
    Ok(updated)
}

pub(crate) fn replace(path: &Path, source: &str, updated: &str) -> Result<()> {
    let parent = path.parent().context("config needs a parent directory")?;
    let mut stage = tempfile::Builder::new()
        .prefix(".fileroach-config-")
        .tempfile_in(parent)?;
    stage.write_all(updated.as_bytes())?;
    let metadata = fs::symlink_metadata(path)?;
    ensure!(metadata.is_file(), "config must be a regular file");
    stage.as_file().set_permissions(metadata.permissions())?;
    stage.as_file().sync_all()?;
    ensure!(
        fs::symlink_metadata(path)?.is_file() && crate::native::read_config(path)? == source,
        "{} changed during the edit. Retry with the current config.",
        path.display()
    );
    stage
        .persist(path)
        .with_context(|| format!("replace {}", path.display()))?;
    fs::File::open(parent)?.sync_all()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{encode_public_key, native::bootstrap_config};

    #[test]
    fn formatting_is_idempotent_and_preserves_multiline_content() -> Result<()> {
        let source = r#"# header
ignore=[
  "x", # inline
  "y",
]
[roots."my.root"]
local="""a=b
c=d""" # keep
peer   =  "remote"
"#;
        let formatted = format_config(source)?;
        assert!(formatted.contains("ignore = ["));
        assert!(formatted.contains("peer = \"remote\""));
        for text in ["# header", "# inline", "# keep", "a=b\nc=d"] {
            assert!(formatted.contains(text));
        }
        assert_eq!(format_config(&formatted)?, formatted);
        assert_eq!(
            toml::from_str::<toml::Value>(source)?,
            toml::from_str::<toml::Value>(&formatted)?
        );
        Ok(())
    }

    #[test]
    fn append_preserves_existing_config_and_comments() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let path = tmp.path().join("fileroach.toml");
        let api = tmp.path().join("api");
        let tests = tmp.path().join("tests");
        fs::create_dir(&api)?;
        fs::create_dir(&tests)?;
        let old = format!(
            "# Keep this policy\nignore = [\".scratch\"]\n\n[peers.devbox]\npublic_key = \"{}\"\n\n\
             [roots.api]\nlocal = \"api\"\npeer = \"devbox\" # original pair\n",
            encode_public_key([0x11; 32]),
        );
        let ignore = [".git", ".env", ".env.*"].map(fileroach::IgnoreRule::from);
        let addition = bootstrap_config(
            [("tests", tests.as_path(), &ignore[..])],
            "runner",
            &encode_public_key([0x22; 32]),
            None,
            None,
        )?;
        let updated = append_bootstrap(&path, &old, &addition, true)?;
        // An otherwise valid config can cross the reader's limit when a
        // second root or the endpoint is appended.
        let near_limit = format!("#{}\n{old}", "x".repeat(1024 * 1024 - old.len() - 3));
        Config::parse(&path, &near_limit, true)?;
        let error = append_bootstrap(&path, &near_limit, &addition, true).unwrap_err();
        assert!(error.to_string().contains("1 MiB"));
        assert!(updated.contains("# Keep this policy"));
        assert!(updated.contains("# original pair"));
        let parsed: toml::Value = toml::from_str(&updated)?;
        let original: toml::Value = toml::from_str(&old)?;
        assert_eq!(parsed["ignore"], original["ignore"]);
        assert_eq!(parsed["peers"]["devbox"], original["peers"]["devbox"]);
        assert_eq!(parsed["roots"]["api"], original["roots"]["api"]);
        assert_eq!(parsed["roots"]["tests"]["peer"].as_str(), Some("runner"));
        assert_eq!(
            parsed["roots"]["tests"]["ignore"],
            toml::Value::try_from(ignore)?,
        );
        assert!(
            append_bootstrap(&path, &updated, &addition, true)
                .unwrap_err()
                .to_string()
                .contains("already exists")
        );

        let overlapping = bootstrap_config(
            [("other", api.as_path(), &[][..])],
            "third",
            &encode_public_key([0x33; 32]),
            None,
            None,
        )?;
        assert!(
            append_bootstrap(&path, &old, &overlapping, true)
                .unwrap_err()
                .to_string()
                .contains("overlap")
        );

        fs::write(&path, &old)?;
        assert!(replace(&path, "stale source", &updated).is_err());
        assert_eq!(fs::read_to_string(&path)?, old);
        replace(&path, &old, &updated)?;
        assert_eq!(fs::read_to_string(&path)?, updated);
        Ok(())
    }

    #[test]
    fn append_accepts_inline_tables() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let path = tmp.path().join("fileroach.toml");
        let api = tmp.path().join("api");
        let tests = tmp.path().join("tests");
        fs::create_dir(&api)?;
        fs::create_dir(&tests)?;
        let old = format!(
            "peers = {{ devbox = {{ public_key = \"{}\" }} }}\nroots = {{ api = {{ local = \"api\", peer = \"devbox\" }} }}\n",
            encode_public_key([0x11; 32])
        );
        let addition = bootstrap_config(
            [("tests", tests.as_path(), &[][..])],
            "runner",
            &encode_public_key([0x22; 32]),
            None,
            None,
        )?;
        let updated: toml::Value =
            toml::from_str(&append_bootstrap(&path, &old, &addition, true)?)?;
        assert_eq!(updated["roots"]["tests"]["peer"].as_str(), Some("runner"));
        Ok(())
    }
}
