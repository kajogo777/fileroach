use anyhow::{Result, ensure};
use globset::{Glob, GlobBuilder, GlobMatcher, GlobSet, GlobSetBuilder};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};

#[derive(Clone, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(untagged, deny_unknown_fields)]
pub enum IgnoreRule {
    Glob(String),
    WithExceptions {
        pattern: String,
        except: Vec<String>,
    },
}

impl From<&str> for IgnoreRule {
    fn from(pattern: &str) -> Self {
        Self::Glob(pattern.to_owned())
    }
}

#[derive(Clone)]
pub(crate) struct Rules {
    plain: GlobSet,
    scoped: Vec<ScopedRule>,
    spellings: HashMap<String, Vec<String>>,
}

#[derive(Clone)]
struct ScopedRule {
    glob: GlobMatcher,
    paths: HashSet<String>,
    directories: HashSet<String>,
}

fn glob(pattern: &str) -> Result<Glob> {
    let pattern = pattern.trim_end_matches('/');
    ensure!(
        !pattern
            .split('/')
            .any(|part| matches!(part, "" | "." | "..")),
        "invalid ignore pattern {pattern:?}. Use a root-relative glob without empty, . or .. components (for example, secrets/** instead of ./secrets/**)"
    );
    Ok(GlobBuilder::new(pattern)
        .literal_separator(true)
        .case_insensitive(true)
        .build()?)
}

fn components(path: &str) -> impl Iterator<Item = &str> {
    std::iter::once(path).chain(path.match_indices('/').map(move |(end, _)| &path[..end]))
}

fn matches(path: &str, test: impl Fn(&str) -> bool) -> bool {
    test(path) || path.rsplit_once('/').is_some_and(|(_, name)| test(name))
}

/// Group case and normalization aliases for a subsequent filesystem lookup.
pub fn folded_spelling(path: &str) -> String {
    use caseless::Caseless;
    use unicode_normalization::UnicodeNormalization;
    path.chars().nfd().default_case_fold().nfd().collect()
}

impl Rules {
    pub(crate) fn compile(rules: &[IgnoreRule], defaults: &[&str]) -> Result<Self> {
        let mut plain = GlobSetBuilder::new();
        let mut scoped = Vec::new();
        let mut spellings = HashMap::<String, Vec<String>>::new();
        for pattern in defaults {
            plain.add(glob(pattern)?);
        }
        for rule in rules {
            match rule {
                IgnoreRule::Glob(pattern) => {
                    plain.add(glob(pattern)?);
                }
                IgnoreRule::WithExceptions { pattern, except } => {
                    let mut directories = HashSet::new();
                    for path in except {
                        ensure!(
                            crate::workspace::valid_path(path),
                            "invalid root-relative ignore exception {path:?}"
                        );
                        for expected in components(path) {
                            let entries = spellings.entry(folded_spelling(expected)).or_default();
                            if !entries.iter().any(|p| p == expected) {
                                entries.push(expected.into());
                            }
                        }
                        directories.extend(
                            path.match_indices('/')
                                .map(|(end, _)| path[..end].to_owned()),
                        );
                    }
                    scoped.push(ScopedRule {
                        glob: glob(pattern)?.compile_matcher(),
                        paths: except.iter().cloned().collect(),
                        directories,
                    });
                }
            }
        }
        Ok(Self {
            plain: plain.build()?,
            scoped,
            spellings,
        })
    }

    pub(crate) fn spellings(&self, path: &str) -> &[String] {
        if self.spellings.is_empty() {
            return &[];
        }
        self.spellings
            .get(&folded_spelling(path))
            .map_or(&[], Vec::as_slice)
    }

    // Tree walks have already checked the plain exclusions on all ancestors.
    pub(crate) fn excludes_entry(&self, path: &str, directory: bool) -> bool {
        matches(path, |p| self.plain.is_match(p))
            || self.scoped.iter().any(|rule| {
                let allowed =
                    rule.paths.contains(path) || directory && rule.directories.contains(path);
                !allowed && components(path).any(|p| matches(p, |value| rule.glob.is_match(value)))
            })
    }

    pub(crate) fn blocks_traversal(&self, path: &str) -> bool {
        self.excludes_entry(path, false) && !self.excludes_entry(path, true)
    }

    pub(crate) fn excludes(&self, path: &str, directory: bool) -> bool {
        self.excludes_entry(path, directory)
            || path
                .match_indices('/')
                .any(|(end, _)| matches(&path[..end], |p| self.plain.is_match(p)))
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct RuleMatch {
    pub pattern: String,
    pub effect: RuleEffect,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RuleEffect {
    Excluded,
    Exception,
}

pub fn explain_ignores(
    rules: &[IgnoreRule],
    path: &str,
    directory: bool,
) -> Result<Vec<RuleMatch>> {
    ensure!(
        crate::workspace::valid_path(path),
        "invalid root-relative policy path"
    );
    let mut matches = Vec::new();
    for rule in rules {
        let effect = if Rules::compile(std::slice::from_ref(rule), &[])?.excludes(path, directory) {
            RuleEffect::Excluded
        } else if let IgnoreRule::WithExceptions { pattern, .. } = rule
            && Rules::compile(&[], &[pattern])?.excludes(path, directory)
        {
            RuleEffect::Exception
        } else {
            continue;
        };
        let pattern = match rule {
            IgnoreRule::Glob(pattern) | IgnoreRule::WithExceptions { pattern, .. } => {
                pattern.clone()
            }
        };
        matches.push(RuleMatch { pattern, effect });
    }
    Ok(matches)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exceptions_are_exact_and_local_to_one_rule() -> Result<()> {
        let exception = IgnoreRule::WithExceptions {
            pattern: ".env*".into(),
            except: vec!["app/.env.local".into(), ".env.settings/template".into()],
        };
        let rules = Rules::compile(std::slice::from_ref(&exception), &[])?;
        assert!(!rules.excludes("app/.env.local", false));
        assert!(rules.excludes("app/.ENV.LOCAL", false));
        assert!(rules.excludes(".env.local", false));
        assert!(!rules.excludes(".env.settings", true));
        assert!(rules.excludes(".env.settings", false));
        assert!(!rules.excludes(".env.settings/template", false));
        assert!(rules.excludes(".env.settings/private", false));
        let combined = Rules::compile(&[exception, "app".into()], &[])?;
        assert!(combined.excludes("app/.env.local", false));
        Ok(())
    }
}
