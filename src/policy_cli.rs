use anyhow::Result;
use clap::Args;
use fileroach::{
    Direction, IgnoreRule, ObservedPeerPolicy, RuleEffect, RuleMatch, explain_ignores,
};
use serde::{Deserialize, Serialize};

#[derive(Args, Clone, Deserialize, Serialize)]
pub(crate) struct Query {
    #[arg(long)]
    pub root: String,
    /// Exact root-relative path to inspect.
    #[arg(long)]
    path: String,
    /// Evaluate whether the path can be traversed as a directory.
    #[arg(long)]
    directory: bool,
}

#[derive(Args)]
pub(crate) struct Options {
    #[command(flatten)]
    pub query: Query,
    #[arg(long)]
    pub json: bool,
}

#[derive(Deserialize, Serialize)]
pub(crate) struct Report {
    root: String,
    path: String,
    directory: bool,
    peer_policy: String,
    send: Option<bool>,
    receive: Option<bool>,
    reserved: Vec<RuleMatch>,
    local_rules: Vec<RuleMatch>,
    peer_rules: Vec<RuleMatch>,
    local_direction: Direction,
    peer_direction: Option<Direction>,
}

impl Report {
    pub fn from_rules(
        query: &Query,
        local_direction: Direction,
        local: &[IgnoreRule],
        peer: Option<&ObservedPeerPolicy>,
        connected: bool,
    ) -> Result<Self> {
        let inspect = |rules| explain_ignores(rules, &query.path, query.directory);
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
            root: query.root.clone(),
            path: query.path.clone(),
            directory: query.directory,
            peer_policy: match (peer.is_some(), connected) {
                (true, true) => "current",
                (true, false) => "last_observed",
                _ => "unavailable",
            }
            .into(),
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
            local_direction,
            peer_direction: peer.map(|p| p.direction),
        })
    }

    pub fn print(&self) {
        let describe = |allowed| match allowed {
            Some(true) => "included",
            Some(false) => "excluded",
            None => "unknown",
        };
        println!(
            "{} {:?}  send {}  receive {}  peer policy {}",
            self.root,
            self.path,
            describe(self.send),
            describe(self.receive),
            self.peer_policy.replace('_', " ")
        );
        println!(
            "  local direction {:?}  peer direction {}",
            self.local_direction,
            self.peer_direction
                .map_or("unknown".into(), |d| format!("{d:?}"))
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
                println!("  {source} {effect} {:?}", entry.pattern);
            }
        }
    }
}
