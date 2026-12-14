use crate::{Direction, RuleMatch};
#[cfg(feature = "service")]
use crate::{IgnoreRule, ObservedPeerPolicy, RuleEffect, explain_ignores};
#[cfg(feature = "service")]
use anyhow::Result;
use serde::{Deserialize, Serialize};

#[derive(Deserialize, Serialize)]
pub struct Query {
    pub root: String,
    pub path: String,
}

#[derive(Deserialize, Serialize)]
pub struct Report {
    pub root: String,
    pub path: String,
    pub peer_policy: String,
    pub local_direction: Direction,
    pub peer_direction: Option<Direction>,
    #[serde(flatten)]
    pub file: Verdict,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub directory: Option<Verdict>,
}

#[derive(Deserialize, Eq, PartialEq, Serialize)]
pub struct Verdict {
    pub send: Option<bool>,
    pub receive: Option<bool>,
    pub reserved: Vec<RuleMatch>,
    pub local_rules: Vec<RuleMatch>,
    pub peer_rules: Vec<RuleMatch>,
}

#[cfg(feature = "service")]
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

    #[cfg(feature = "cli")]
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

#[cfg(feature = "service")]
impl Verdict {
    fn evaluate(
        path: &str,
        directory: bool,
        local_direction: Direction,
        local: &[IgnoreRule],
        peer: Option<&ObservedPeerPolicy>,
    ) -> Result<Self> {
        let inspect = |rules| explain_ignores(rules, path, directory);
        let defaults: Vec<_> = fileroach_core::DEFAULT_IGNORES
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

    #[cfg(feature = "cli")]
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
