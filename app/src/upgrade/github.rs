//! Best-effort release metadata. A custom API must never receive GitHub credentials.
use super::{Changelog, Item, runner, sheldon};
use anyhow::{Context, Result, ensure};
use chrono::{DateTime, Utc};
use serde_json::Value;
use std::{io::Write, process::Stdio, time::SystemTime};

fn official(base: &str) -> bool {
    base.eq_ignore_ascii_case("https://api.github.com")
        || base.eq_ignore_ascii_case("https://api.github.com:443")
}

fn token() -> Option<String> {
    runner::setting("GITHUB_TOKEN")
        .or_else(|| runner::setting("GH_TOKEN"))
        .or_else(|| {
            runner::find("gh")?;
            runner::run(
                runner::command("gh", false).args(["auth", "token"]),
                3,
                false,
            )
            .checked()
            .ok()
        })
        .filter(|v| !v.is_empty() && !v.chars().any(char::is_control))
}

struct Api {
    base: String,
    token: Option<String>,
    auto: bool,
}
impl Api {
    fn new() -> Option<Self> {
        let mode = runner::setting("DOTFILES_UPGRADE_GITHUB_API")
            .unwrap_or_else(|| "auto".into())
            .to_lowercase();
        if matches!(mode.trim(), "0" | "off" | "false" | "no") {
            return None;
        }
        let base = runner::setting("DOTFILES_GITHUB_API")
            .unwrap_or_else(|| "https://api.github.com".into())
            .trim_end_matches('/')
            .to_owned();
        let token = if official(&base) { token() } else { None };
        Some(Self {
            base,
            token,
            auto: mode.trim() == "auto",
        })
    }

    fn fetch_json(&self, url: &str, timeout: &str) -> Result<Value> {
        let mut cmd = runner::command("curl", false);
        // Ignore curlrc, disable URL expansion and never follow redirects. Send credentials
        // only through stdin, not argv, inherited token variables or temporary files.
        cmd.env_remove("GITHUB_TOKEN")
            .env_remove("GH_TOKEN")
            .args([
                "-q",
                "--globoff",
                "--fail",
                "--silent",
                "--show-error",
                "--proto",
                "=http,https",
                "--max-time",
                timeout,
                "--max-filesize",
                "2097152",
                "--user-agent",
                "dotfiles-upgrade",
                "--header",
                "Accept: application/vnd.github+json",
                "--header",
                "@-",
                "--url",
                url,
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = cmd.spawn().context("failed to spawn curl")?;
        if let Some(mut stdin) = child.stdin.take()
            && let Some(value) = &self.token
            && official(&self.base)
        {
            let _ = writeln!(stdin, "Authorization: Bearer {value}");
        }
        let output = child.wait_with_output().context("curl failed")?;
        if !output.status.success() {
            let err = String::from_utf8_lossy(&output.stderr);
            let msg = err.lines().next().unwrap_or("GitHub API request failed").trim();
            anyhow::bail!("{msg}");
        }
        let data: Value = serde_json::from_slice(&output.stdout)
            .context("invalid JSON from GitHub API")?;
        ensure!(data.is_object(), "unexpected GitHub API payload");
        Ok(data)
    }

    fn release(&self, repo: &str, tag: &str, metadata: bool) -> Option<(String, Value)> {
        if metadata && self.auto && official(&self.base) && self.token.is_none() {
            return None;
        }
        let mut tags = vec![tag.to_string()];
        if !tag.starts_with('v') {
            tags.insert(0, format!("v{tag}"));
        }
        for candidate in tags {
            let url = format!(
                "{}/repos/{repo}/releases/tags/{}",
                self.base,
                encode(&candidate)
            );
            if let Ok(data) = self.fetch_json(&url, if metadata { "4" } else { "5" }) {
                return Some((candidate, data));
            }
        }
        None
    }
}

pub struct LatestRelease {
    pub tag: String,
    pub published_at: Option<String>,
    pub html_url: Option<String>,
}

/// Query `/repos/{repo}/releases/latest` using origin-bound GitHub credentials.
/// Returns `Ok(None)` only when `DOTFILES_UPGRADE_GITHUB_API` is explicitly disabled.
pub fn latest_release(repo: &str) -> Result<Option<LatestRelease>> {
    let Some(api) = Api::new() else {
        return Ok(None);
    };
    let url = format!("{}/repos/{repo}/releases/latest", api.base);
    let data = api.fetch_json(&url, "8")?;
    let tag = data["tag_name"]
        .as_str()
        .filter(|s| !s.trim().is_empty())
        .context("GitHub release missing tag_name")?
        .trim()
        .to_string();
    Ok(Some(LatestRelease {
        tag,
        published_at: data["published_at"].as_str().map(str::to_string),
        html_url: data["html_url"].as_str().map(str::to_string),
    }))
}

fn encode(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn repo(item: &Item) -> Option<String> {
    if item.layer == "pixi" && (item.kind.as_deref() == Some("self") || item.id == "pixi") {
        return Some("prefix-dev/pixi".into());
    }
    let (prefix, rest) = item.backend_id.split_once(':')?;
    if !matches!(prefix, "github" | "ubi" | "aqua") {
        return None;
    }
    let mut parts = rest.split('/');
    Some(format!("{}/{}", parts.next()?, parts.next()?))
}

/// Populate zero-network GitHub release page links for OSC-8 hyperlinks during probes.
pub fn attach_fallback_urls(items: &mut [Item]) {
    for item in items {
        if item.release_url.is_none()
            && let Some(name) = repo(item)
        {
            item.release_url = Some(format!("https://github.com/{name}/releases"));
        }
    }
}

fn age(raw: &str) -> Option<String> {
    let time = DateTime::parse_from_rfc3339(raw).ok()?;
    let delta = DateTime::<Utc>::from(SystemTime::now()).timestamp() - time.timestamp();
    let days = delta / 86400;
    Some(match delta {
        ..0 => "just now".into(),
        0..3600 => format!("{}m ago", (delta / 60).max(1)),
        3600..172800 => format!("{}h ago", delta / 3600),
        _ if days < 60 => format!("{days}d ago"),
        _ if days < 720 => format!("{}mo ago", days / 30),
        _ => format!("{}y ago", days / 365),
    })
}

pub fn changelog(item: &Item, dirs: &sheldon::Dirs) -> Changelog {
    let old = item.old.as_deref().unwrap_or("-");
    let new = item.new.as_deref().unwrap_or("-");
    let key = item.key.clone();
    let mut url = item.release_url.clone().unwrap_or_default();
    let title = format!("{key} ({old} -> {new})");
    if item.layer == "sheldon"
        && let Some(dir) = dirs.get(&item.id)
    {
        let mut body = format!("Local HEAD: {old} -> Upstream: {new}");
        if !url.is_empty() {
            body.push_str(&format!("\nCompare:    {url}"));
        }
        if let Ok(log) = sheldon::recent_log(dir) {
            body.push_str("\n\nRecent local commits:");
            for line in log.lines().take(10) {
                body.push_str(&format!("\n  {line}"));
            }
        }
        return Changelog {
            key,
            title,
            body,
            url,
        };
    }
    let source = url
        .strip_prefix("https://github.com/")
        .and_then(|s| s.split_once("/releases/tag/"))
        .map(|(r, t)| (r.to_owned(), t.to_owned()))
        .or_else(|| Some((repo(item)?, new.into())));
    if let Some((repo, tag)) = source
        && let Some(api) = Api::new()
        && let Some((candidate, data)) = api.release(&repo, &tag, false)
    {
        let name = data["name"]
            .as_str()
            .or_else(|| data["tag_name"].as_str())
            .unwrap_or(&candidate);
        let title = format!("{key} · {name}");
        let raw = data["body"].as_str().unwrap_or_default().trim();
        let count = raw.lines().count();
        let body = if count == 0 {
            "(release has no changelog text)".into()
        } else if count > 40 {
            format!(
                "{}\n… ({} more lines)",
                raw.lines().take(40).collect::<Vec<_>>().join("\n"),
                count - 40
            )
        } else {
            raw.into()
        };
        if url.is_empty() {
            url = format!("https://github.com/{repo}/releases/tag/{candidate}");
        }
        return Changelog {
            key,
            title,
            body,
            url,
        };
    }
    let mut body = format!(
        "Layer:    {} ({})\nVersion:  {old} -> {new} ({})",
        item.layer,
        item.kind.as_deref().unwrap_or("item"),
        item.status
    );
    if let Some(size) = item.size_bytes
        && size > 0
    {
        body.push_str(&format!("\nSize:     {}", super::format_bytes(size)));
    }
    if let Some(ts) = &item.published_at
        && let Some(ago) = age(ts)
    {
        body.push_str(&format!("\nReleased: {ago} ({ts})"));
    }
    if let Some(note) = &item.note {
        body.push_str(&format!("\nNote:     {note}"));
    }
    if !url.is_empty() {
        body.push_str(&format!("\nURL:      {url}"));
    }
    Changelog {
        key,
        title,
        body,
        url,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn credentials_are_origin_bound() {
        for url in ["https://api.github.com", "https://api.github.com:443"] {
            assert!(official(url));
        }
        for url in [
            "http://api.github.com",
            "https://api.github.com:8443",
            "https://api.github.com.example.org",
            "http://127.0.0.1:8080",
        ] {
            assert!(!official(url));
        }
        assert_eq!(encode("foo/bar+test"), "foo%2Fbar%2Btest");
    }
}
