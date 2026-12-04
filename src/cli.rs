use std::process::Command;

use anyhow::{Context, Result, bail};

use crate::{
    api::{Attribute, Client, Effect, RepoRef},
    format::short_sha,
};

/// Maps a git host to a nixbot forge name (`github.com` -> `github`, etc.).
fn host_to_forge(host: &str) -> String {
    let host = host.to_ascii_lowercase();
    let host = host.split(':').next().unwrap_or(&host);
    match host {
        "github.com" => "github".to_owned(),
        "gitlab.com" => "gitlab".to_owned(),
        "codeberg.org" => "codeberg".to_owned(),
        other => other.to_owned(),
    }
}

/// Maps a nixbot forge name back to a hostname for `hosts.toml` `remotes` matching.
pub fn repo_remote_host_path(repo: &RepoRef) -> String {
    let host = match repo.forge.as_str() {
        "github" => "github.com",
        "gitlab" => "gitlab.com",
        "codeberg" => "codeberg.org",
        other => other,
    };
    format!("{host}/{}/{}", repo.owner, repo.name)
}

/// Parses `-R [forge/]owner/name` (default forge: `github`).
pub fn parse_repo_arg(spec: &str) -> Result<RepoRef> {
    let spec = spec.trim().trim_matches('/');
    let parts: Vec<&str> = spec.split('/').collect();
    match parts.as_slice() {
        [owner, name] if !owner.is_empty() && !name.is_empty() => Ok(RepoRef {
            forge: "github".to_owned(),
            owner: (*owner).to_owned(),
            name: (*name).to_owned(),
        }),
        [forge, owner, name] if !forge.is_empty() && !owner.is_empty() && !name.is_empty() => {
            Ok(RepoRef {
                forge: host_to_forge(forge),
                owner: (*owner).to_owned(),
                name: (*name).to_owned(),
            })
        }
        _ => bail!("invalid repo {spec:?}: expected [forge/]owner/name"),
    }
}

/// Parses a git remote URL (`git@github.com:owner/repo.git`, `https://github.com/owner/repo`,
/// `ssh://git@github.com/owner/repo.git`) into `(RepoRef, "host/owner/name")`.
pub fn parse_git_remote(url: &str) -> Option<(RepoRef, String)> {
    let url = url.trim();
    let (host, path) = if let Some(rest) = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))
    {
        let rest = rest.split('@').next_back().unwrap_or(rest);
        let (h, p) = rest.split_once('/')?;
        (h, p)
    } else if let Some(rest) = url.strip_prefix("ssh://") {
        let rest = rest.split('@').next_back().unwrap_or(rest);
        let (h, p) = rest.split_once('/')?;
        (h, p)
    } else if let Some((left, path)) = url.split_once(':') {
        let host = left.split('@').next_back().unwrap_or(left);
        (host, path)
    } else {
        return None;
    };
    let path = path.trim_matches('/').trim_end_matches(".git");
    let (owner, name) = path.split_once('/')?;
    if owner.is_empty() || name.is_empty() || name.contains('/') {
        return None;
    }
    let repo = RepoRef {
        forge: host_to_forge(host),
        owner: owner.to_owned(),
        name: name.to_owned(),
    };
    let remote = format!("{}/{}/{}", host.to_ascii_lowercase(), owner, name);
    Some((repo, remote))
}

pub fn git_origin_remote() -> Option<(RepoRef, String)> {
    let out = Command::new("git")
        .args(["remote", "get-url", "origin"])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let url = String::from_utf8(out.stdout).ok()?;
    parse_git_remote(&url)
}

pub fn git_head_sha() -> Option<String> {
    let out = Command::new("git")
        .args(["rev-parse", "HEAD"])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let sha = String::from_utf8(out.stdout).ok()?.trim().to_owned();
    (!sha.is_empty()).then_some(sha)
}

/// Looks up the newest build matching `commit` via the server's commit filter.
/// Returns an error when no build matches instead of falling back to an unrelated build.
pub async fn build_number_for_commit(client: &Client, repo: &RepoRef, commit: &str) -> Result<u64> {
    let page = client.builds_for_commit(repo, commit).await?;
    page.items
        .first()
        .map(|b| b.number)
        .with_context(|| format!("no build found for commit {} in {repo}", short_sha(commit)))
}

/// Resolves an attribute argument (exact match, else unambiguous substring match).
pub fn resolve_attr<'a>(attrs: &'a [Attribute], query: &str) -> Result<&'a Attribute> {
    if let Some(exact) = attrs.iter().find(|a| a.attr == query) {
        return Ok(exact);
    }
    let matches: Vec<&Attribute> = attrs.iter().filter(|a| a.attr.contains(query)).collect();
    match matches.as_slice() {
        [one] => Ok(one),
        [] => bail!("no attribute matching {query:?}"),
        many => {
            let names: Vec<&str> = many.iter().take(6).map(|a| a.attr.as_str()).collect();
            bail!(
                "ambiguous attribute {query:?} ({} matches: {})",
                many.len(),
                names.join(", ")
            )
        }
    }
}

/// Resolves an effect argument (exact `name` or `kind/name`, else unambiguous substring match).
pub fn resolve_effect<'a>(effects: &'a [Effect], query: &str) -> Result<&'a Effect> {
    if let Some(exact) = effects
        .iter()
        .find(|e| e.name == query || e.label() == query)
    {
        return Ok(exact);
    }
    let matches: Vec<&Effect> = effects
        .iter()
        .filter(|e| e.name.contains(query) || e.label().contains(query))
        .collect();
    match matches.as_slice() {
        [one] => Ok(one),
        [] => bail!("no effect matching {query:?}"),
        many => {
            let names: Vec<String> = many.iter().take(6).map(|e| e.label()).collect();
            bail!(
                "ambiguous effect {query:?} ({} matches: {})",
                many.len(),
                names.join(", ")
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_git_remote_formats() {
        for url in [
            "git@github.com:genkiinstruments/nixos-config.git",
            "https://github.com/genkiinstruments/nixos-config.git",
            "https://github.com/genkiinstruments/nixos-config",
            "ssh://git@github.com/genkiinstruments/nixos-config.git",
        ] {
            let (repo, remote) = parse_git_remote(url).unwrap();
            assert_eq!(repo.forge, "github");
            assert_eq!(repo.owner, "genkiinstruments");
            assert_eq!(repo.name, "nixos-config");
            assert_eq!(remote, "github.com/genkiinstruments/nixos-config");
        }
    }

    #[test]
    fn parses_repo_arg_with_and_without_forge() {
        let a = parse_repo_arg("genkiinstruments/nixos-config").unwrap();
        assert_eq!(a.forge, "github");
        assert_eq!(a.owner, "genkiinstruments");
        assert_eq!(a.name, "nixos-config");

        let b = parse_repo_arg("codeberg/org/proj").unwrap();
        assert_eq!(b.forge, "codeberg");
        assert_eq!(b.owner, "org");
        assert_eq!(b.name, "proj");
    }
}
