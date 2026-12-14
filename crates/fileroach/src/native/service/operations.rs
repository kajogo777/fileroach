//! Operations shared by command-line and programmatic service clients.
use super::{
    ConflictKey, ConflictPage, ConflictPreview, LiveDiff, PolicyReport, Side, SyncService,
};
use crate::{
    ConflictResolution, HistoryQuery, LocalPreview, StaleConflict,
    control::{self, Choice, Reply, Request},
};
use anyhow::{Result, bail, ensure};
use std::{collections::BTreeMap, path::Path};

/// Each selected root has either no checkpoint or a page of changes with its total count.
pub type LocalDiff = BTreeMap<String, Option<(Vec<LocalPreview>, usize)>>;

/// Connected peers report live conflicts. Offline previews cover local changes only.
pub enum Diff {
    Live(LiveDiff),
    Local(LocalDiff),
}

fn checked(reply: Reply) -> Result<Reply> {
    match reply {
        Reply::StaleConflict { .. } => Err(StaleConflict.into()),
        Reply::Error { message, .. } => bail!("{message}"),
        reply => Ok(reply),
    }
}

impl From<Side> for ConflictResolution {
    fn from(side: Side) -> Self {
        match side {
            Side::Local => Self::KeepLocal,
            Side::Remote => Self::KeepPeer,
        }
    }
}

impl SyncService {
    /// Path identifying this service and its local control socket.
    pub fn config_path(&self) -> &Path {
        &self.path
    }

    /// Read the validated configuration after resolving paths and inherited settings.
    pub fn effective_config(&self, root: Option<&str>) -> Result<impl serde::Serialize> {
        let mut config = self.config()?;
        config.select(root)?;
        Ok(config)
    }

    // Only a missing session permits offline access. A live error must not
    // cause a failed operation to run again against the offline workspace.
    pub(super) fn query(&self, request: &Request) -> Result<Option<Reply>> {
        match control::request(&self.path, request) {
            Err(e) if e.is::<control::NoSession>() => Ok(None),
            result => checked(result?).map(Some),
        }
    }

    /// Inspect path policy using the live or last observed peer rules.
    pub fn policy(&self, root: String, path: String) -> Result<PolicyReport> {
        let request = Request::Policy(crate::policy::Query { root, path });
        let reply = match (self.query(&request)?, request) {
            (Some(reply), _) => reply,
            (None, Request::Policy(query)) => self.config()?.policy(&query, None, false)?,
            _ => unreachable!(),
        };
        let Reply::Policy(report) = reply else {
            bail!("expected policy report")
        };
        Ok(report)
    }

    /// Run a history query on one root. Restore and undo queries can modify files.
    pub fn history(
        &self,
        selected: Option<&str>,
        query: HistoryQuery,
    ) -> Result<serde_json::Value> {
        let mut roots = self.config()?;
        let root = roots.history_root(selected, &query)?;
        let request = Request::History { root, query };
        let reply = match (self.query(&request)?, request) {
            (Some(reply), _) => reply,
            (None, Request::History { root, query }) => roots.history_offline(&root, query)?,
            _ => unreachable!(),
        };
        let Reply::History { report } = reply else {
            bail!("expected history report")
        };
        Ok(report)
    }

    /// Inspect live conflicts, falling back to local checkpoints if all selected roots are offline.
    pub fn diff(&self, root: Option<&str>) -> Result<Diff> {
        let request = Request::Diff {
            root: root.map(str::to_owned),
        };
        let live = match self.query(&request)? {
            Some(Reply::Diff(report)) if report.unavailable.is_empty() => {
                return Ok(Diff::Live(report));
            }
            Some(Reply::Diff(report)) => Some(report),
            Some(_) => bail!("expected diff"),
            None => None,
        };
        let mut config = self.config()?;
        config.select(root)?;
        if let Some(report) = live
            && config
                .roots
                .keys()
                .any(|name| !report.unavailable.contains(name))
        {
            return Ok(Diff::Live(report));
        }
        let mut preview = BTreeMap::new();
        for (name, root) in config.roots {
            preview.insert(
                name,
                crate::preview_offline(
                    &root.local,
                    &root.ignore,
                    &config.peers[root.peer()].key(),
                )?,
            );
        }
        Ok(Diff::Local(preview))
    }

    /// Read one conflict or a page starting after a previous key.
    pub fn conflicts(
        &self,
        only: Option<ConflictKey>,
        after: Option<ConflictKey>,
    ) -> Result<ConflictPage> {
        let request = Request::Conflicts { only, after };
        let Reply::Conflicts(page) = checked(control::request(&self.path, &request)?)? else {
            bail!("expected conflict page")
        };
        Ok(page)
    }

    /// Preview one side. Pass a revision to reject changes since the last review.
    pub fn preview(
        &self,
        key: ConflictKey,
        side: Side,
        revision: Option<String>,
    ) -> Result<ConflictPreview> {
        let request = Request::ShowConflict {
            key,
            side,
            revision,
        };
        let Reply::ConflictPreview(preview) = checked(control::request(&self.path, &request)?)?
        else {
            bail!("expected conflict preview")
        };
        Ok(preview)
    }

    /// Apply a reviewed resolution. A changed revision returns [StaleConflict].
    pub fn resolve(
        &self,
        key: ConflictKey,
        revision: String,
        resolution: ConflictResolution,
    ) -> Result<()> {
        let choice = match resolution {
            ConflictResolution::KeepLocal => Choice::Keep { side: Side::Local },
            ConflictResolution::KeepPeer => Choice::Keep { side: Side::Remote },
            ConflictResolution::Merge(bytes) => {
                ensure!(
                    bytes.len() <= crate::MAX_CONFLICT_CONTENT,
                    "resolved file exceeds 128 KiB"
                );
                Choice::Merge {
                    hex: hex::encode(bytes),
                }
            }
        };
        let request = Request::ResolveChecked {
            key,
            revision,
            choice,
        };
        let Reply::Resolved = checked(control::request_with_timeout(&self.path, &request, None)?)?
        else {
            bail!("expected resolution confirmation")
        };
        Ok(())
    }
}
