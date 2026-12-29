//! Resolve ordinary registrations in-process, leaving context-dependent config to Git.

use std::path::Path;

use gix_config::file::{includes, init};
use gix_config::File;

use super::checkout_files::{checkout_files, discovery_overridden};

#[derive(Default)]
pub(crate) struct OriginConfig {
    shared: Vec<Entry>,
    command: Vec<Entry>,
}

type Entry = (String, Option<String>);

impl OriginConfig {
    /// Read system, global and environment config once, without a repository.
    /// Git itself supplies its installation paths and expands unconditional
    /// includes here. A conditional include needs the real checkout context.
    pub(crate) fn read() -> Option<Self> {
        if discovery_overridden() || std::env::var_os("GIT_CONFIG").is_some() {
            return None;
        }
        let output = super::run_git_output_with_env_timeout(
            Path::new("."),
            &[
                "--git-dir=",
                "config",
                "--includes",
                "--null",
                "--show-scope",
                "--list",
            ],
            "read shared Git configuration",
            &[],
            super::DEFAULT_GIT_READ_PROBE_TIMEOUT,
        )
        .ok()?;
        if !output.status.success() {
            return None;
        }
        let mut config = Self::default();
        let mut fields = std::str::from_utf8(&output.stdout)
            .ok()?
            .split_terminator('\0');
        while let Some(scope) = fields.next() {
            let entry = fields.next()?;
            let (key, value) = entry
                .split_once('\n')
                .map_or((entry, None), |(k, v)| (k, Some(v)));
            if key.starts_with("includeif.") || key == "include.path" && scope == "command" {
                return None;
            }
            let entries = match scope {
                "system" | "global" => &mut config.shared,
                "command" => &mut config.command,
                _ => return None,
            };
            entries.push((key.to_owned(), value.map(str::to_owned)));
        }
        Some(config)
    }

    pub(crate) fn origin(&self, path: &Path) -> Option<String> {
        self.origin_from_files(path)
            .unwrap_or_else(|| super::remote_origin_url(path))
    }

    fn origin_from_files(&self, path: &Path) -> Option<Option<String>> {
        let Some(checkout) = checkout_files(path).ok()? else {
            return Some(None);
        };
        let local = local_entries(checkout.config)?;
        if ["remotes/origin", "branches/origin"].iter().any(|name| {
            checkout.common_dir.join(name).exists() || checkout.git_dir.join(name).exists()
        }) {
            return None;
        }
        effective_origin(self.shared.iter().chain(&local).chain(&self.command))
    }
}

/// Local origin for the primary-path classifier, which never starts Git.
pub(crate) fn configured_origin(checkout: &super::checkout_files::CheckoutFiles) -> Option<String> {
    let config = &checkout.config;
    let value = config
        .raw_values("remote.origin.url")
        .ok()?
        .into_iter()
        .next()?;
    String::from_utf8(value.to_vec()).ok()
}

fn local_entries(mut config: File) -> Option<Vec<Entry>> {
    let home = std::env::var_os("HOME").map(std::path::PathBuf::from);
    config
        .resolve_includes(init::Options {
            includes: includes::Options::follow_without_conditional(home.as_deref()).strict(),
            ..Default::default()
        })
        .ok()?;
    entries(&config)
}

fn entries(config: &File) -> Option<Vec<Entry>> {
    let mut entries = Vec::new();
    for section in config.sections() {
        let header = section.header();
        let name = std::str::from_utf8(header.name()).ok()?;
        let lower = name.to_ascii_lowercase();
        // Leave conditional includes and include spellings the parser might
        // not expand to Git rather than guessing their effect.
        if lower == "includeif" || lower == "include" && name != "include" {
            return None;
        }
        let subsection = header
            .subsection_name()
            .map(|s| std::str::from_utf8(s))
            .transpose()
            .ok()?;
        if section
            .value_names()
            .any(|name| section.value_implicit(&name) == Some(None))
        {
            return None;
        }
        for (variable, value) in section.body() {
            let key = match subsection {
                Some(subsection) => {
                    format!("{lower}.{subsection}.{}", variable.to_ascii_lowercase())
                }
                None => format!("{lower}.{}", variable.to_ascii_lowercase()),
            };
            entries.push((key, Some(String::from_utf8(value.to_vec()).ok()?)));
        }
    }
    Some(entries)
}

fn effective_origin<'a>(entries: impl Iterator<Item = &'a Entry>) -> Option<Option<String>> {
    let mut origin = None;
    let mut configured_origin = false;
    let mut rewrites: Vec<(&str, Vec<&str>)> = Vec::new();
    for (key, value) in entries {
        configured_origin |= key.starts_with("remote.origin.");
        if key == "remote.origin.url" {
            let value = value.as_deref()?;
            if value.is_empty() {
                origin = None;
            } else if origin.is_none() {
                origin = Some(value);
            }
        } else if let Some(base) = key
            .strip_prefix("url.")
            .and_then(|s| s.strip_suffix(".insteadof"))
        {
            let prefix = value.as_deref()?;
            if let Some((_, prefixes)) = rewrites.iter_mut().find(|(b, _)| *b == base) {
                prefixes.push(prefix);
            } else {
                rewrites.push((base, vec![prefix]));
            }
        } else if matches!(
            key.as_str(),
            "remote.origin.vcs" | "extensions.worktreeconfig" | "extensions.relativeworktrees"
        ) {
            return None;
        }
    }
    let Some(origin) = origin else {
        // Git can synthesize a fetch URL for a configured remote without one.
        return (!configured_origin).then_some(None);
    };
    let mut best = None;
    for (base, prefixes) in rewrites {
        for prefix in prefixes {
            if origin.starts_with(prefix) && best.is_none_or(|(_, len)| prefix.len() > len) {
                best = Some((base, prefix.len()));
            }
        }
    }
    let resolved = best.map_or_else(
        || origin.to_owned(),
        |(base, len)| format!("{base}{}", &origin[len..]),
    );
    let trimmed = resolved.trim();
    Some((!trimmed.is_empty()).then(|| trimmed.to_owned()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use homeboy_test_support::git::run as git;

    #[test]
    fn origin_from_files_matches_git_with_includes_and_rewrites() {
        crate::test_support::with_isolated_home(|home| {
            let repo = home.path().join("repo");
            git(home.path(), &["init", "-q", "repo"]);
            let included = repo.join(".git/origin.inc");
            std::fs::write(
                &included,
                "[remote \"origin\"]\nurl = work:team/repo\nurl = ignored\n",
            )
            .unwrap();
            git(&repo, &["config", "include.path", "origin.inc"]);
            git(
                &repo,
                &["config", "url.https://generic.test/.insteadOf", "work:"],
            );
            git(
                &repo,
                &[
                    "config",
                    "url.https://specific.test/.insteadOf",
                    "work:team/",
                ],
            );
            let config = OriginConfig::read().expect("shared configuration");
            let expected = super::super::remote_origin_url(&repo);
            assert_eq!(expected.as_deref(), Some("https://specific.test/repo"));
            assert_eq!(config.origin_from_files(&repo), Some(expected));

            // Conditional includes depend on the registered checkout; do not
            // accept a static URL when a condition may change its meaning.
            git(
                &repo,
                &["config", "includeIf.gitdir:repo/.path", "origin.inc"],
            );
            assert_eq!(config.origin_from_files(&repo), None);
            assert_eq!(config.origin(&repo), super::super::remote_origin_url(&repo));
        });
    }
}
