use crate::{
    config_edit, config_path,
    native::{Config, read_config},
};
use anyhow::{Context, Result, ensure};
use clap::Args;
use std::path::Path;
use toml_edit::{DocumentMut, Item, Table, value};

#[derive(Args)]
pub struct Options {
    /// Select a receiving root. Required for multi-root configs.
    #[arg(long, value_name = "NAME")]
    root: Option<String>,
    /// Write structured output as JSON.
    #[arg(long)]
    json: bool,
}

pub(super) const S3: &str = r#"Amazon S3 • Run on the receiver in the directory containing fileroach.toml.
Install AWS CLI v2 if needed — https://aws.amazon.com/cli/
Use an expiring SSO or assumed-role profile. For a new SSO profile run

  aws configure sso --profile fileroach

Use your profile and region. For an existing private versioned bucket, set BUCKET to its
name and skip both creation and versioning commands. Use a name without dots.

  CONFIG="$PWD/fileroach.toml"
  export AWS_PROFILE=fileroach AWS_REGION=us-west-2
  aws sso login --profile "$AWS_PROFILE"
  BUCKET="fileroach-$(openssl rand -hex 10)"
  aws s3 mb "s3://$BUCKET" --region "$AWS_REGION"
  aws s3api put-bucket-versioning --bucket "$BUCKET" --versioning-configuration Status=Enabled
  fileroach bootstrap "s3://$BUCKET" --region "$AWS_REGION" --config "$CONFIG"

Creation needs s3:CreateBucket and s3:PutBucketVersioning. Allow up to 15 minutes
for versioning to propagate. Sync needs s3:ListBucketVersions on the bucket,
s3:GetObjectVersion and s3:PutObject on fr2-* objects. Keep public access blocked
and retain noncurrent versions. Skip sso login for an assumed role."#;

pub(super) const VERCEL: &str = r#"Private Vercel Blob • Start on the receiver beside fileroach.toml.
Install the CLI if needed with npm install -g vercel. Choose a dedicated
project and keep its linked directory outside synced folders.

  CONFIG="$PWD/fileroach.toml"
  mkdir -p "$HOME/.config/fileroach/vercel"
  cd "$HOME/.config/fileroach/vercel"
  vercel whoami || vercel login
  vercel teams ls
  printf 'Team slug: '
  read -r TEAM
  vercel link --scope "$TEAM"
  vercel blob list-stores --scope "$TEAM"

If the linked project already has a private store, reuse it. Otherwise run

  vercel blob create-store fileroach-inbox --scope "$TEAM" --access private --environment development --yes

Copy the store ID from the output. Run these commands in the linked directory.

  printf 'Private store ID: '
  read -r STORE
  vercel env run -e development -- fileroach bootstrap "vercel-blob://$STORE" --config "$CONFIG"

Use a project with access to the store in Development. The receiver uses
Vercel OIDC. Restart through vercel env run when that token expires."#;

pub(super) const LIMITS: &str =
    "Grants last up to 24 hours and can expire earlier. Reconnect to renew.
No fixed upload count or byte allowance. Local disk, workspace metadata limits,
provider quotas and charges apply. A leaked PUT URL can incur repeated charges.
Allow up to 64 MiB of temporary disk for discovery plus space for the files.
Each listing pass allows five minutes of listing requests. Retry on timeout.";

pub(super) const NOTES: &str =
    "The receiver checks access with two 32-byte objects that remain in the store.
Keep uploads until recovery finishes. Provider charges may apply.
The sender needs no cloud login. For multiple roots, add --root NAME.";

impl Options {
    pub(super) fn run(
        &self,
        explicit: Option<&Path>,
        url: &str,
        region: Option<&str>,
    ) -> Result<()> {
        let path = config_path(explicit)?;
        let file = path.to_str().context("config path needs UTF-8")?;
        let source = read_config(&path)?;
        let config = Config::parse(&path, &source, explicit.is_some())?;
        let (name, configured) = config.inbox_target(self.root.as_deref(), url, region)?;
        let s3 = url.starts_with("s3://");
        let updated = if configured {
            source.clone()
        } else {
            insert_store(&source, name, url, region)?
        };
        let candidate = Config::parse(&path, &updated, explicit.is_some())?;
        let (_, enabled) = candidate.inbox_target(Some(name), url, region)?;
        ensure!(enabled, "could not select the store for this root");
        let scheme = if s3 { "s3" } else { "vercel-blob" };
        let guide = if s3 {
            "Check AWS_PROFILE, session expiration, bucket versioning, permissions and region."
        } else {
            "Check the private store ID and refresh Vercel OIDC from the linked project."
        };
        eprintln!(
            "{LIMITS}\nChecking upload and read access. Two 32-byte test objects will remain in the store."
        );
        candidate.check_inbox(name).with_context(|| format!(
                "store check failed. Configuration unchanged. {guide} Run fileroach bootstrap {scheme}:// --help for setup commands."
            ))?;
        let lock = config_edit::lock_directory(&path)?;
        if source != updated {
            config_edit::replace(&path, &source, &updated)?;
        } else {
            ensure!(
                read_config(&path)? == source,
                "configuration changed during setup. Retry"
            );
        }
        drop(lock);
        let mut start = Vec::new();
        if !s3 && std::env::var_os("VERCEL_OIDC_TOKEN_FILE").is_none() {
            start.extend(["vercel", "env", "run", "-e", "development", "--"]);
        }
        start.extend(["fileroach", "sync", "--config", file]);
        if self.json {
            println!(
                "{}",
                serde_json::json!({"type":"store_bootstrapped", "root":name, "config":file, "store":url, "changed":source!=updated, "local_start":start})
            );
        } else {
            println!(
                "Store verified for root {name:?}. Start or restart the receiver in this shell.\n\n  {}\n\nKeep fileroach sync running on the sender. Run fileroach status there and wait for inbox ready before disconnecting.",
                super::shell_command(&start)
            );
        }
        Ok(())
    }
}

// Preserve comments and all other roots, including those inheriting a default.
fn insert_store(source: &str, name: &str, url: &str, region: Option<&str>) -> Result<String> {
    let mut doc = source.parse::<DocumentMut>()?;
    let stores = doc
        .entry("stores")
        .or_insert(Item::Table(Table::new()))
        .as_table_mut()
        .context("use [stores.NAME] tables for inbox setup")?;
    let existing = stores.iter().find_map(|(key, item)| {
        (item.get("url").and_then(Item::as_str) == Some(url)
            && item.get("region").and_then(Item::as_str) == region)
            .then(|| key.to_owned())
    });
    let key = existing.unwrap_or_else(|| {
        let provider = if url.starts_with("s3://") {
            "s3"
        } else {
            "vercel"
        };
        let mut key = provider.to_owned();
        for i in 2.. {
            if !stores.contains_key(&key) {
                break;
            }
            key = format!("{provider}{i}");
        }
        let mut store = Table::new();
        store["url"] = value(url);
        if let Some(region) = region {
            store["region"] = value(region);
        }
        stores.insert(&key, Item::Table(store));
        key
    });
    let root = doc["roots"][name]
        .as_table_like_mut()
        .context("expected a root table")?;
    if let Some(old) = root.get_mut("inbox").and_then(Item::as_value_mut) {
        let decor = old.decor().clone();
        *old = key.into();
        *old.decor_mut() = decor;
    } else {
        root.insert("inbox", value(key));
    }
    Ok(doc.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_changes_selected_root_and_preserves_policy() -> Result<()> {
        let source = r#"inbox = "inbox"
[stores.inbox]
url = "s3://old"
[roots."dev.box"]
inbox = false # policy
[roots.keep]
peer = "other"
"#;
        let result = insert_store(source, "dev.box", "s3://new", Some("us-west-2"))?;
        assert!(result.contains("# policy"));
        let doc = result.parse::<DocumentMut>()?;
        assert_eq!(doc["roots"]["dev.box"]["inbox"].as_str(), Some("s3"));
        assert_eq!(doc["stores"]["s3"]["region"].as_str(), Some("us-west-2"));
        assert_eq!(doc["stores"]["inbox"]["url"].as_str(), Some("s3://old"));
        assert_eq!(doc["inbox"].as_str(), Some("inbox"));
        assert!(doc["roots"]["keep"].get("inbox").is_none());
        Ok(())
    }
}
