use crate::{Direction, RuleMatch};
#[cfg(feature = "cli")]
use crate::{IgnoreRule, ObservedPeerPolicy, RuleEffect, explain_ignores};
#[cfg(feature = "cli")]
use anyhow::Result;
use serde::{Deserialize, Serialize};

#[derive(Deserialize, Serialize)]
pub(crate) struct Query {
    pub root: String,
    pub path: String,
}

#[derive(Deserialize, Serialize)]
pub(crate) struct Report {
    root: String,
    path: String,
    peer_policy: String,
    local_direction: Direction,
    peer_direction: Option<Direction>,
    #[serde(flatten)]
    file: Verdict,
    #[serde(skip_serializing_if = "Option::is_none")]
    directory: Option<Verdict>,
}

#[derive(Deserialize, Eq, PartialEq, Serialize)]
struct Verdict {
    send: Option<bool>,
    receive: Option<bool>,
    reserved: Vec<RuleMatch>,
    local_rules: Vec<RuleMatch>,
    peer_rules: Vec<RuleMatch>,
}

#[cfg(feature = "cli")]
impl Report {
    pub fn from_rules(
        query: &Query,
        local_direction: Direction,
        local: &[IgnoreRule],
        peer: Option<&ObservedPeerPolicy>,
        connected: bool,
    ) -> Result<Self> {
        let file = Verdict::evaluate(&query.path, false, local_direction, local, peer)?;
        let directory = Verdict::evaluate(&query.path, true, local_direction, local, peer)?;
        let directory = (directory != file).then_some(directory);
        Ok(Self {
            root: query.root.clone(),
            path: query.path.clone(),
            peer_policy: match (peer.is_some(), connected) {
                (true, true) => "current",
                (true, false) => "last_observed",
                _ => "unavailable",
            }
            .into(),
            local_direction,
            peer_direction: peer.map(|p| p.direction),
            file,
            directory,
        })
    }

    pub fn print(&self) {
        println!(
            "{} {:?}  peer policy {}",
            self.root,
            self.path,
            self.peer_policy.replace('_', " ")
        );
        println!(
            "  local direction {:?}  peer direction {}",
            self.local_direction,
            self.peer_direction
                .map_or("unknown".into(), |d| format!("{d:?}"))
        );
        self.file.print(if self.directory.is_some() {
            "file"
        } else {
            "sharing"
        });
        if let Some(directory) = &self.directory {
            directory.print("directory");
        }
    }
}

#[cfg(feature = "cli")]
impl Verdict {
    fn evaluate(
        path: &str,
        directory: bool,
        local_direction: Direction,
        local: &[IgnoreRule],
        peer: Option<&ObservedPeerPolicy>,
    ) -> Result<Self> {
        let inspect = |rules| explain_ignores(rules, path, directory);
        let defaults: Vec<_> = fileroach::DEFAULT_IGNORES
            .iter()
            .copied()
            .map(IgnoreRule::from)
            .collect();
        let reserved = inspect(&defaults)?;
        let local_rules = inspect(local)?;
        let peer_rules = inspect(peer.map_or(&[][..], |policy| &policy.ignore))?;
        let excluded = reserved
            .iter()
            .chain(&local_rules)
            .chain(&peer_rules)
            .any(|rule| matches!(rule.effect, RuleEffect::Excluded));
        let permitted = |local_allows: bool, peer_allows: Option<bool>| {
            if excluded || !local_allows {
                Some(false)
            } else {
                peer_allows
            }
        };
        Ok(Self {
            send: permitted(
                !matches!(local_direction, Direction::Receive),
                peer.map(|p| !matches!(p.direction, Direction::Send)),
            ),
            receive: permitted(
                !matches!(local_direction, Direction::Send),
                peer.map(|p| !matches!(p.direction, Direction::Receive)),
            ),
            reserved,
            local_rules,
            peer_rules,
        })
    }

    fn print(&self, label: &str) {
        let describe = |allowed| match allowed {
            Some(true) => "included",
            Some(false) => "excluded",
            None => "unknown",
        };
        println!(
            "  {label}  send {}  receive {}",
            describe(self.send),
            describe(self.receive)
        );
        for (source, rules) in [
            ("reserved", &self.reserved),
            ("local", &self.local_rules),
            ("peer", &self.peer_rules),
        ] {
            for entry in rules {
                let effect = match entry.effect {
                    RuleEffect::Excluded => "exclusion",
                    RuleEffect::Exception => "exception",
                };
                println!("    {source} {effect} {:?}", entry.pattern);
            }
        }
    }
}
