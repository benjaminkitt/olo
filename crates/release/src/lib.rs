//! Olo's releases, as tools/release.sh makes them and GitHub keeps them:
//! an archive, `olo-VERSION-ARCH.tar.zst`, its SHA-256 beside it, and
//! the parts that file names besides (the wallpapers, an archive of their
//! own since 2026-11-17: with them Olo was more than the 2 GiB a file
//! GitHub takes). Found (the latest GitHub release of the repository's,
//! or one given), downloaded into the cache (kept: a second run, or one
//! after a failure, doesn't fetch it again), checked, unpacked into a
//! staging folder, then put in place as tools/install-session.sh does:
//! each program written beside its old self and renamed over it (a
//! running one keeps its file), the data copied over. Nothing is shelled
//! out to.
//!
//! Setup (apps/installer) installs Olo from here, all of it into a home
//! folder (`place`). An installed Olo upgrades from here too: its session
//! asks `olo-release` (main.rs) now and then whether there's a newer
//! release than what it has (`latest`, `installed_in`, `is_newer`), and
//! has it install one when the person chooses it in Deskbar
//! (`place_prefix`: only the programs that differ, what was installed
//! recorded, a part it already has not fetched again).

mod browser;
#[cfg(test)]
#[path = "../../../tools/dev/test_dir.rs"]
mod test_dir;

use std::{
    io::{Read, Write as _},
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};

use std::os::unix::fs::{DirBuilderExt as _, PermissionsExt as _};

use sha2::Digest as _;

pub use olo_protocol::updates::{OFFICIAL_REPO, RepoError, installed_release_in, is_official_repo, parse_repo};

/// The repository whose releases hold Olo.
pub const REPO: &str = OFFICIAL_REPO;

/// Longest untrusted release title kept (in Unicode scalar values).
pub const TITLE_MAX_CHARS: usize = 120;

/// Longest untrusted release summary kept (in Unicode scalar values).
pub const SUMMARY_MAX_CHARS: usize = 500;

/// Why a fork repository couldn't be used for Olo releases.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProbeError {
    InvalidRepo(String),
    Unreachable(String),
    NoReleases,
    NoneForArch(&'static str),
}

/// Whether `url` is an HTTPS GitHub download address (`github.com` or
/// `*.githubusercontent.com`).
pub fn is_github_download_url(url: &str) -> bool {
    let Some(rest) = url.strip_prefix("https://") else { return false };
    let Some((host, path)) = rest.split_once('/') else { return false };
    if path.is_empty() || host.is_empty() || host.contains(['@', ':']) || url.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return false;
    }
    let host = host.to_ascii_lowercase();
    if host == "github.com" || host == "githubusercontent.com" {
        return true;
    }
    host.strip_suffix(".githubusercontent.com")
        .is_some_and(|sub| !sub.is_empty() && !sub.starts_with('.') && !sub.ends_with('.') && sub.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'.'))
}

/// Scheme and authority (`http://127.0.0.1:12345`) of a URL.
fn url_origin(url: &str) -> Option<&str> {
    let at = url.find("://")?;
    let rest = &url[at + 3..];
    let end = rest.find('/').unwrap_or(rest.len());
    Some(&url[..at + 3 + end])
}

/// Whether `url` is allowed for an asset returned by `api`: GitHub's own
/// download hosts for real GitHub, or the same origin for a test server.
fn allowed_asset_url(api: &str, url: &str) -> bool {
    if api.starts_with("https://api.github.com/") {
        is_github_download_url(url)
    } else {
        is_github_download_url(url) || (url_origin(api).is_some() && url_origin(api) == url_origin(url))
    }
}

/// Every Unicode format character (General Category `Cf`) plus the entire
/// Tags block (`U+E0000..=U+E007F`), so zero-width characters, joiners,
/// soft hyphens, bidi controls, BOMs and tags cannot hide text from people
/// while still appearing in the accessibility widget tree.
fn is_format_char(c: char) -> bool {
    matches!(
        c as u32,
        0x00AD
            | 0x0600..=0x0605
            | 0x061C
            | 0x06DD
            | 0x070F
            | 0x0890..=0x0891
            | 0x08E2
            | 0x180E
            | 0x200B..=0x200F
            | 0x202A..=0x202E
            | 0x2060..=0x206F
            | 0xFEFF
            | 0xFFF9..=0xFFFB
            | 0x110BD
            | 0x110CD
            | 0x13430..=0x1343F
            | 0x1BCA0..=0x1BCA3
            | 0x1D173..=0x1D17A
            | 0xE0000..=0xE007F
    )
}

/// Plain text safe to show from an untrusted release (official or fork):
/// every Unicode format (`Cf`) and control (`Cc`) character stripped,
/// `U+2028` / `U+2029` and whitespace collapsed to single spaces, and cut
/// cleanly at `max_chars` with an ellipsis when longer.
pub fn sanitize_text(text: &str, max_chars: usize) -> String {
    let mut out = String::with_capacity(text.len().min(max_chars.saturating_mul(4)));
    let mut prev_space = true;
    for c in text.chars() {
        if matches!(c, '\n' | '\r' | '\t' | '\u{2028}' | '\u{2029}') {
            if !prev_space {
                out.push(' ');
                prev_space = true;
            }
            continue;
        }
        if c.is_control() || is_format_char(c) {
            continue;
        }
        if c.is_whitespace() {
            if !prev_space {
                out.push(' ');
                prev_space = true;
            }
            continue;
        }
        out.push(c);
        prev_space = false;
    }
    let trimmed = out.trim();
    if trimmed.chars().count() <= max_chars {
        return trimmed.to_owned();
    }
    if max_chars == 0 {
        return String::new();
    }
    let limit = max_chars - 1;
    let byte_end = trimmed.char_indices().nth(limit).map_or(trimmed.len(), |(i, _)| i);
    let head = &trimmed[..byte_end];
    // Avoid cutting inside a word when a space sits in the second half.
    let cut = match head.rfind(' ') {
        Some(pos) if pos >= head.len() / 2 => &head[..pos],
        _ => head,
    };
    let cut = cut.trim_end_matches(|c: char| c.is_whitespace() || matches!(c, ',' | ';' | ':'));
    format!("{cut}…")
}

fn is_heading_line(trimmed: &str) -> bool {
    let hashes = trimmed.bytes().take_while(|&b| b == b'#').count();
    (1..=6).contains(&hashes) && trimmed.as_bytes().get(hashes).is_none_or(|&b| b == b' ' || b == b'\t')
}

fn is_setext_underline(trimmed: &str) -> bool {
    trimmed.len() >= 3 && (trimmed.bytes().all(|b| b == b'=') || trimmed.bytes().all(|b| b == b'-'))
}

fn is_thematic_break(trimmed: &str) -> bool {
    let compact: String = trimmed.chars().filter(|c| !c.is_whitespace()).collect();
    compact.len() >= 3 && (compact.bytes().all(|b| b == b'-') || compact.bytes().all(|b| b == b'*') || compact.bytes().all(|b| b == b'_'))
}

fn is_code_fence(trimmed: &str) -> bool {
    trimmed.starts_with("```") || trimmed.starts_with("~~~")
}

fn is_list_item(trimmed: &str) -> bool {
    if trimmed.starts_with("- ") || trimmed.starts_with("* ") || trimmed.starts_with("+ ") {
        return true;
    }
    let digits = trimmed.bytes().take_while(|b| b.is_ascii_digit()).count();
    digits > 0 && trimmed[digits..].starts_with(". ") || digits > 0 && trimmed[digits..].starts_with(") ")
}

/// The prose before the first heading (or list, rule, or code block) in a
/// release notes body, sanitized without truncation.
pub fn extract_preamble(body: &str) -> String {
    let lines: Vec<&str> = body.lines().collect();
    let mut parts = Vec::new();
    for (i, line) in lines.iter().enumerate() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if is_heading_line(trimmed) || is_thematic_break(trimmed) || is_code_fence(trimmed) || is_list_item(trimmed) {
            break;
        }
        if lines.get(i + 1).is_some_and(|next| is_setext_underline(next.trim())) {
            break;
        }
        parts.push(trimmed);
    }
    sanitize_text(&parts.join(" "), usize::MAX)
}

/// Read the concise plain-text summary from a GitHub release body (the
/// prose before the first heading), sanitized and length-capped; `None`
/// when the body has no summary (such as releases made before this).
pub fn summary_of(body: &str) -> Option<String> {
    let preamble = extract_preamble(body);
    if preamble.is_empty() {
        return None;
    }
    let capped = sanitize_text(&preamble, SUMMARY_MAX_CHARS);
    (!capped.is_empty()).then_some(capped)
}

/// GitHub's API for `repo` (None: the official repository).
/// `OLO_RELEASES` overrides the base for tests: with `{repo}`, it is
/// substituted with the canonical `owner/name`; otherwise official asks
/// `OLO_RELEASES` directly and a fork asks `OLO_RELEASES/repos/owner/name`.
pub fn api_for(repo: Option<&str>) -> Result<String, String> {
    let canonical = match repo {
        Some(r) => parse_repo(r).map_err(|e| e.message().to_owned())?,
        None => REPO.to_owned(),
    };
    if let Some(base) = std::env::var("OLO_RELEASES").ok().filter(|v| !v.is_empty()) {
        if base.contains("{repo}") {
            return Ok(base.replace("{repo}", &canonical).trim_end_matches('/').to_owned());
        }
        let base = base.trim_end_matches('/');
        return Ok(if repo.is_some() { format!("{base}/repos/{canonical}") } else { base.to_owned() });
    }
    Ok(format!("https://api.github.com/repos/{canonical}"))
}

/// Where an archive comes from.
#[derive(Debug, Clone)]
pub enum Origin {
    Url(String),
    File(PathBuf),
}

/// The archive to install.
#[derive(Debug, Clone)]
pub struct Source {
    pub name: String,
    pub archive: Origin,
    /// Its `.sha256` (as `sha256sum` writes it).
    pub sums: Origin,
}

fn agent() -> ureq::Agent {
    olo_pqc::tls::install_default();
    let tls = ureq::tls::TlsConfig::builder().root_certs(ureq::tls::RootCerts::PlatformVerifier).build();
    let config =
        ureq::Agent::config_builder().tls_config(tls).max_redirects(10).user_agent("Olo").timeout_connect(Some(Duration::from_secs(30))).timeout_per_read(Some(Duration::from_secs(60))).build();
    olo_net::http::download_agent(config)
}

/// This computer's architecture, as release files are named.
pub fn arch() -> &'static str {
    std::env::consts::ARCH
}

/// The archive to install: `given` (a URL or a file, its `.sha256`
/// beside it), else the newest release's for this architecture.
pub fn find(given: Option<&str>) -> Result<Source, String> {
    if let Some(g) = given {
        let name = g.rsplit('/').next().unwrap_or(g).to_owned();
        return Ok(if g.starts_with("http://") || g.starts_with("https://") {
            Source { name, archive: Origin::Url(g.to_owned()), sums: Origin::Url(format!("{g}.sha256")) }
        } else {
            Source { name, archive: Origin::File(PathBuf::from(g)), sums: Origin::File(PathBuf::from(format!("{g}.sha256"))) }
        });
    }
    latest().map(|r| r.source)
}

/// A release, as GitHub describes it.
#[derive(Debug, Clone)]
pub struct Release {
    /// "2026.11.17-4e8d72a5", as its archive is named (and its VERSION says).
    pub version: String,
    /// Its tag ("v2026.11.17") and title ("Olo 2026.11.17").
    pub tag: String,
    pub title: String,
    /// Concise plain-text summary from the release notes before the first
    /// heading, if present.
    pub summary: Option<String>,
    /// The canonical GitHub repository (`owner/name`) this release came from.
    pub repo: String,
    /// When it was published, and when the commit it was made from was
    /// (seconds since the epoch; the commit's where GitHub says).
    pub published: u64,
    pub committed: Option<u64>,
    pub source: Source,
    /// Its checksum file: the archive's SHA-256 and its parts'.
    pub sums: String,
    /// Each of its files' sizes, by name.
    pub sizes: Vec<(String, u64)>,
}

impl Release {
    /// When what it holds was made: its commit's time, else when it was
    /// published.
    pub fn made(&self) -> u64 {
        self.committed.unwrap_or(self.published)
    }

    /// Identify the exact set of files offered, including separate data packs.
    pub fn checksum(&self) -> String {
        sha2::Sha256::digest(self.sums.as_bytes()).iter().map(|b| format!("{b:02x}")).collect()
    }

    /// What installing it over `installed` downloads: the archive, and
    /// each part not installed already (by its SHA-256), in bytes.
    pub fn download_bytes(&self, installed: &Installed) -> u64 {
        let size = |name: &str| self.sizes.iter().find(|(n, _)| n == name).map_or(0, |(_, s)| *s);
        size(&self.source.name) + parts(&self.sums, &self.source.name).iter().filter(|(_, h)| !installed.sums.contains(h)).map(|(n, _)| size(n)).sum::<u64>()
    }
}

/// Give an automatic Agent Screens install up to ten minutes to get a
/// route at login, before the first request for release metadata.
pub fn wait_for_network() {
    olo_net::http::wait_for_network();
}

/// GitHub's answer to `url` (its API's JSON).
fn api_json(url: &str, what: &str) -> Result<serde_json::Value, String> {
    let body = olo_net::http::request(url, Duration::from_secs(30), None, || agent().get(url).header("Accept", "application/vnd.github+json").call()).map_err(|e| match e {
        ureq::Error::StatusCode(404) => format!("GitHub has no {what}"),
        ureq::Error::StatusCode(code) => format!("GitHub answered {code} when asked for {what}"),
        e => format!("GitHub couldn't be reached: {e}"),
    })?;
    body.into_body().read_json().map_err(|e| format!("GitHub's answer couldn't be read: {e}"))
}

/// The newest release of Olo, with its checksum file, for this
/// architecture.
pub fn latest() -> Result<Release, String> {
    latest_repo(None)
}

/// The newest release from `repo` (None: the official repository).
pub fn latest_repo(repo: Option<&str>) -> Result<Release, String> {
    let canonical = match repo {
        Some(r) => parse_repo(r).map_err(|e| e.message().to_owned())?,
        None => REPO.to_owned(),
    };
    let api = api_for(repo)?;
    latest_from_repo(&api, &canonical)
}

/// [`latest`], asking the API at `api`.
pub fn latest_from(api: &str) -> Result<Release, String> {
    latest_from_repo(api, REPO)
}

/// [`latest`], asking the API at `api` for `repo`.
pub fn latest_from_repo(api: &str, repo: &str) -> Result<Release, String> {
    let v = api_json(&format!("{api}/releases/latest"), "release of Olo yet")?;
    release_of(api, &v, repo)
}

/// The release of Olo tagged `tag` ("v2026.11.17"), with its checksum
/// file: one to install that isn't the newest (About Olo's other
/// releases).
pub fn by_tag(tag: &str) -> Result<Release, String> {
    by_tag_repo(None, tag)
}

/// The release tagged `tag` from `repo` (None: the official repository).
pub fn by_tag_repo(repo: Option<&str>, tag: &str) -> Result<Release, String> {
    let canonical = match repo {
        Some(r) => parse_repo(r).map_err(|e| e.message().to_owned())?,
        None => REPO.to_owned(),
    };
    let api = api_for(repo)?;
    by_tag_from_repo(&api, tag, &canonical)
}

/// [`by_tag`], asking the API at `api`.
pub fn by_tag_from(api: &str, tag: &str) -> Result<Release, String> {
    by_tag_from_repo(api, tag, REPO)
}

/// [`by_tag`], asking the API at `api` for `repo`.
pub fn by_tag_from_repo(api: &str, tag: &str, repo: &str) -> Result<Release, String> {
    if tag.is_empty() || !tag.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b)) {
        return Err(format!("“{tag}” isn't a release's tag"));
    }
    let v = api_json(&format!("{api}/releases/tags/{tag}"), "such release")?;
    release_of(api, &v, repo)
}

/// Resolve an exact release by tag (`"v2026.12.10.3"`) or archive version
/// (`"2026.12.10-12345678"`). Never falls back to `latest()`.
pub fn by_tag_or_version(spec: &str) -> Result<Release, String> {
    by_tag_or_version_repo(None, spec)
}

/// [`by_tag_or_version`] from `repo` (None: the official repository).
pub fn by_tag_or_version_repo(repo: Option<&str>, spec: &str) -> Result<Release, String> {
    let canonical = match repo {
        Some(r) => parse_repo(r).map_err(|e| e.message().to_owned())?,
        None => REPO.to_owned(),
    };
    let api = api_for(repo)?;
    by_tag_or_version_from_repo(&api, spec, &canonical)
}

/// [`by_tag_or_version`], asking the API at `api`.
pub fn by_tag_or_version_from(api: &str, spec: &str) -> Result<Release, String> {
    by_tag_or_version_from_repo(api, spec, REPO)
}

/// [`by_tag_or_version`], asking the API at `api` for `repo`. Never falls back to `latest()`.
pub fn by_tag_or_version_from_repo(api: &str, spec: &str, repo: &str) -> Result<Release, String> {
    let spec = spec.trim();
    if spec.is_empty() || !spec.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b)) {
        return Err(format!("“{spec}” isn't a release tag or version"));
    }
    if spec.starts_with('v') {
        return by_tag_from_repo(api, spec, repo);
    }
    // Look for an exact archive version or tag match in the published releases list.
    if let Ok(listed) = list_from(api) {
        let with_v = format!("v{spec}");
        if let Some(found) = listed.iter().find(|r| r.version == spec || r.tag == spec || r.tag == with_v) {
            return by_tag_from_repo(api, &found.tag, repo);
        }
    }
    // Fall back to direct tag lookup (for older releases beyond page 1), never `latest`.
    if let Ok(r) = by_tag_from_repo(api, spec, repo) {
        return Ok(r);
    }
    if spec.as_bytes().first().is_some_and(u8::is_ascii_digit)
        && let Ok(r) = by_tag_from_repo(api, &format!("v{spec}"), repo)
    {
        return Ok(r);
    }
    Err(format!("GitHub has no release matching “{spec}”"))
}

/// A release as a list of them says it: its names, summary and when
/// it was published (what installing it needs is asked for then).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Listed {
    pub tag: String,
    pub title: String,
    /// As its archive is named ("2026.11.17-4e8d72a5"); empty where it has
    /// none for this architecture.
    pub version: String,
    pub published: u64,
    /// Its archive's size, in bytes (the wallpapers' is fetched only
    /// where they changed).
    #[serde(default)]
    pub size: u64,
    /// Concise plain-text summary from the release notes, if present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
}

/// Olo's releases, the newest first (GitHub's last 30; drafts and
/// pre-releases left out, and those with nothing for this architecture).
pub fn list() -> Result<Vec<Listed>, String> {
    list_repo(None)
}

/// Releases from `repo` (None: the official repository), newest first.
pub fn list_repo(repo: Option<&str>) -> Result<Vec<Listed>, String> {
    let api = api_for(repo)?;
    list_from(&api)
}

/// Check a fork repository before enabling it: parses `repo`, asks GitHub
/// for its releases, and distinguishes unreachable repositories, empty
/// repositories, and repositories with no release for this architecture.
/// Returns the canonical `owner/name` and its releases on success.
pub fn probe_repo(repo: &str) -> Result<(String, Vec<Listed>), ProbeError> {
    let canonical = parse_repo(repo).map_err(|e| ProbeError::InvalidRepo(e.message().to_owned()))?;
    let api = api_for(Some(&canonical)).map_err(ProbeError::InvalidRepo)?;
    let releases = probe_from(&api)?;
    Ok((canonical, releases))
}

/// [`probe_repo`], asking the API at `api`.
pub fn probe_from(api: &str) -> Result<Vec<Listed>, ProbeError> {
    let v = api_json(&format!("{api}/releases?per_page=30"), "releases").map_err(ProbeError::Unreachable)?;
    let published: Vec<&serde_json::Value> = v
        .as_array()
        .into_iter()
        .flatten()
        .filter(|r| !r["draft"].as_bool().unwrap_or(false) && !r["prerelease"].as_bool().unwrap_or(false))
        .collect();
    if published.is_empty() {
        return Err(ProbeError::NoReleases);
    }
    let out = collect_listed(api, &published);
    if out.is_empty() {
        return Err(ProbeError::NoneForArch(arch()));
    }
    Ok(out)
}

// The chooser must check the same download that the installer will use.
fn checksum_asset<'a>(assets: &'a [serde_json::Value], archive: &str) -> Option<&'a serde_json::Value> {
    for extension in [".sha512", ".sha256"] {
        let name = format!("{archive}{extension}");
        if let Some(asset) = assets.iter().find(|a| a["name"].as_str() == Some(&name)) {
            return Some(asset);
        }
    }
    None
}

fn collect_listed(api: &str, published: &[&serde_json::Value]) -> Vec<Listed> {
    let ending = format!("-{}.tar.zst", arch());
    let mut out: Vec<Listed> = published
        .iter()
        .filter_map(|r| {
            let assets = r["assets"].as_array()?;
            let asset = assets.iter().find(|a| a["name"].as_str().is_some_and(|n| n.starts_with("olo-") && n.ends_with(&ending) && !n.contains("wallpapers")))?;
            let archive = asset["name"].as_str()?;
            let sums = checksum_asset(assets, archive)?;
            if !allowed_asset_url(api, asset["browser_download_url"].as_str()?) || !allowed_asset_url(api, sums["browser_download_url"].as_str()?) {
                return None;
            }
            let tag = r["tag_name"].as_str()?;
            let raw_title = r["name"].as_str().filter(|t| !t.is_empty()).unwrap_or(tag);
            let title = sanitize_text(raw_title, TITLE_MAX_CHARS);
            if title.is_empty() {
                return None;
            }
            Some(Listed {
                size: asset["size"].as_u64().unwrap_or(0),
                tag: tag.to_owned(),
                title,
                version: version_in(archive).to_owned(),
                published: r["published_at"].as_str().and_then(parse_time).unwrap_or_default(),
                summary: r["body"].as_str().and_then(summary_of),
            })
        })
        .collect();
    out.sort_by_key(|r| std::cmp::Reverse(r.published));
    out
}

/// [`list`], asking the API at `api`.
pub fn list_from(api: &str) -> Result<Vec<Listed>, String> {
    let v = api_json(&format!("{api}/releases?per_page=30"), "releases of Olo yet")?;
    let published: Vec<&serde_json::Value> = v
        .as_array()
        .into_iter()
        .flatten()
        .filter(|r| !r["draft"].as_bool().unwrap_or(false) && !r["prerelease"].as_bool().unwrap_or(false))
        .collect();
    Ok(collect_listed(api, &published))
}

/// A release from GitHub's description of it (`v`), its checksum file
/// and its commit's time asked for from the API at `api`.
fn release_of(api: &str, v: &serde_json::Value, repo: &str) -> Result<Release, String> {
    let assets = v["assets"].as_array().cloned().unwrap_or_default();
    let ending = format!("-{}.tar.zst", arch());
    let raw_label = v["name"].as_str().filter(|t| !t.is_empty()).or(v["tag_name"].as_str()).unwrap_or("This release of Olo");
    let label = sanitize_text(raw_label, TITLE_MAX_CHARS);
    let archive = assets
        .iter()
        .find(|a| a["name"].as_str().is_some_and(|n| n.starts_with("olo-") && n.ends_with(&ending) && !n.contains("wallpapers")))
        .ok_or_else(|| format!("{label} has nothing for {}", arch()))?;
    let name = archive["name"].as_str().unwrap_or_default().to_owned();
    let sums = checksum_asset(&assets, &name).ok_or_else(|| format!("{label} has no checksum for its archive"))?;
    let archive_url = archive["browser_download_url"].as_str().unwrap_or_default().to_owned();
    let sums_url = sums["browser_download_url"].as_str().unwrap_or_default().to_owned();
    if !allowed_asset_url(api, &archive_url) || !allowed_asset_url(api, &sums_url) {
        return Err("the release's download address isn't on GitHub".into());
    }
    let source = Source {
        archive: Origin::Url(archive_url),
        sums: Origin::Url(sums_url),
        name: name.clone(),
    };
    let sums = read_sums(&source.sums)?;
    // When its commit was made, where the release names one (a branch's
    // name would be its newest commit, not the release's).
    let commit = v["target_commitish"].as_str().filter(|c| c.len() == 40 && c.bytes().all(|b| b.is_ascii_hexdigit()));
    let committed = commit.and_then(|c| api_json(&format!("{api}/commits/{c}"), "such commit").ok()).and_then(|c| c["commit"]["committer"]["date"].as_str().and_then(parse_time));
    let tag = v["tag_name"].as_str().unwrap_or_default().to_owned();
    let title = sanitize_text(v["name"].as_str().filter(|t| !t.is_empty()).unwrap_or(&tag), TITLE_MAX_CHARS);
    Ok(Release {
        version: version_in(&name).to_owned(),
        tag,
        title,
        summary: v["body"].as_str().and_then(summary_of),
        repo: repo.to_owned(),
        published: v["published_at"].as_str().and_then(parse_time).unwrap_or_default(),
        committed,
        sizes: assets.iter().filter_map(|a| Some((a["name"].as_str()?.to_owned(), a["size"].as_u64().unwrap_or(0)))).collect(),
        source,
        sums,
    })
}

/// The version an archive's name says: `olo-2026.11.17-4e8d72a5-x86_64.tar.zst`
/// is 2026.11.17-4e8d72a5.
pub fn version_in(name: &str) -> &str {
    let v = name.strip_prefix("olo-").unwrap_or(name).strip_suffix(".tar.zst").unwrap_or(name);
    v.strip_suffix(&format!("-{}", arch())).unwrap_or(v)
}

/// "2026-11-17T20:13:39Z" (GitHub's times) in seconds since the epoch.
pub fn parse_time(s: &str) -> Option<u64> {
    let s = s.trim().strip_suffix('Z')?;
    let (date, time) = s.split_once('T')?;
    let d: Vec<i64> = date.split('-').map(|p| p.parse().ok()).collect::<Option<_>>()?;
    let t: Vec<i64> = time.split(':').map(|p| p.split('.').next().unwrap_or(p).parse().ok()).collect::<Option<_>>()?;
    let ([y, m, day], [h, mi, sec]) = (<[i64; 3]>::try_from(d).ok()?, <[i64; 3]>::try_from(t).ok()?);
    // Days since 1970-01-01 (Howard Hinnant's days_from_civil).
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146097 + doe - 719468;
    u64::try_from(days * 86400 + h * 3600 + mi * 60 + sec).ok()
}

/// A checksum file's text, from where it is.
fn read_sums(sums: &Origin) -> Result<String, String> {
    match sums {
        Origin::Url(u) => olo_net::http::request(u, Duration::from_secs(30), None, || agent().get(u).call())
            .map_err(|e| format!("the checksum couldn't be downloaded ({u}): {e}"))?
            .into_body()
            .read_to_string()
            .map_err(|e| e.to_string()),
        Origin::File(p) => std::fs::read_to_string(p).map_err(|e| format!("{}: {e}", p.display())),
    }
}

/// A `.sha512` or `.sha256`'s lines: each digest (128 hex for SHA-512,
/// 64 hex for SHA-256) and the file it is of.
pub fn sums_of(sums: &str) -> Vec<(String, &str)> {
    sums.lines()
        .filter_map(|l| l.split_once(char::is_whitespace))
        .map(|(h, n)| (h.to_ascii_lowercase(), n.trim().trim_start_matches('*')))
        .filter(|(h, _)| matches!(h.len(), 64 | 128) && h.bytes().all(|c| c.is_ascii_hexdigit()))
        .collect()
}

/// The SHA-256 a `.sha256` names for `name` (or its first).
fn expected(sums: &str, name: &str) -> Option<String> {
    let lines = sums_of(sums);
    lines.iter().find(|(_, n)| *n == name).or(lines.first()).map(|(h, _)| h.clone())
}

/// The archive's parts, as its `.sha256` names them: every other
/// archive listed there (a plain file name ending `.tar.zst`), with its
/// SHA-256. They are where the archive is, and unpacked over it.
pub fn parts(sums: &str, name: &str) -> Vec<(String, String)> {
    sums_of(sums).into_iter().filter(|(_, n)| *n != name && n.ends_with(".tar.zst") && !n.contains(['/', '\\']) && !n.starts_with('.')).map(|(h, n)| (n.to_owned(), h)).collect()
}

/// The SHA-256 sums of `src`'s parts whose names begin with one of
/// `prefixes` (`olo-wallpapers-`): handed to [`fetch`] as parts had, so
/// it doesn't download them (the Installer's `--without-wallpapers`).
pub fn left_out(src: &Source, prefixes: &[&str]) -> Result<Vec<String>, String> {
    let sums = read_sums(&src.sums)?;
    Ok(omitted_parts(src, &sums, prefixes))
}

/// Use the same checksum file for the selection and the download.
pub fn omitted_parts(src: &Source, sums: &str, prefixes: &[impl AsRef<str>]) -> Vec<String> {
    parts(sums, &src.name).into_iter().filter(|(name, _)| prefixes.iter().any(|p| name.starts_with(p.as_ref()))).map(|(_, hash)| hash).collect()
}

impl Origin {
    /// The file `name` beside this one.
    fn beside(&self, name: &str) -> Origin {
        match self {
            Origin::Url(u) => Origin::Url(format!("{}/{name}", u.rsplit_once('/').map_or("", |(dir, _)| dir))),
            Origin::File(p) => Origin::File(p.with_file_name(name)),
        }
    }
}

pub fn sha256_of(path: &Path) -> std::io::Result<String> {
    let mut f = std::fs::File::open(path)?;
    let mut h = sha2::Sha256::new();
    let mut buf = vec![0u8; 1 << 20];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    Ok(h.finalize().iter().map(|b| format!("{b:02x}")).collect())
}

/// CNSA 2.0 SHA-512 digest of the file at `path`.
pub fn sha512_of(path: &Path) -> std::io::Result<String> {
    let mut f = std::fs::File::open(path)?;
    let mut h = sha2::Sha512::new();
    let mut buf = vec![0u8; 1 << 20];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    Ok(h.finalize().iter().map(|b| format!("{b:02x}")).collect())
}

/// Digest of `path` matching the algorithm of `want` (SHA-512 for 128-hex
/// CNSA 2.0 digests, SHA-256 for 64-hex legacy digests).
fn digest_matching(path: &Path, want: &str) -> std::io::Result<String> {
    if want.len() == 128 { sha512_of(path) } else { sha256_of(path) }
}

/// Where downloads are kept between runs.
pub fn cache_dir() -> PathBuf {
    std::env::var_os("XDG_CACHE_HOME").filter(|d| !d.is_empty()).map(PathBuf::from).unwrap_or_else(|| PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".cache")).join("olo-installer")
}

/// The archive and its parts (the archive first), here and checked:
/// each downloaded into the cache unless a checked copy is there; a part
/// whose SHA-256 is in `have` (installed already: `Installed::sums`)
/// left out. `progress` gets (which file, of how many, bytes so far, of
/// how many).
pub fn fetch(src: &Source, have: &[String], cancel: &AtomicBool, progress: &mut dyn FnMut(usize, usize, u64, u64)) -> Result<Vec<PathBuf>, String> {
    fetch_into(src, have, &cache_dir(), cancel, progress)
}

/// [`fetch`], downloading into `cache`.
pub fn fetch_into(src: &Source, have: &[String], cache: &Path, cancel: &AtomicBool, progress: &mut dyn FnMut(usize, usize, u64, u64)) -> Result<Vec<PathBuf>, String> {
    fetch_verified(src, &read_sums(&src.sums)?, have, cache, cancel, progress)
}

/// Use the checksum file that identified the reviewed release. A second
/// fetch could race a replacement of the files behind the same tag.
pub fn fetch_verified(src: &Source, sums: &str, have: &[String], cache: &Path, cancel: &AtomicBool, progress: &mut dyn FnMut(usize, usize, u64, u64)) -> Result<Vec<PathBuf>, String> {
    let want = expected(sums, &src.name).ok_or("the checksum file names no SHA-256")?;
    let mut files = vec![(src.name.clone(), src.archive.clone(), want)];
    files.extend(parts(sums, &src.name).into_iter().filter(|(_, h)| !have.contains(h)).map(|(name, want)| (name.clone(), src.archive.beside(&name), want)));
    let n = files.len();
    let mut here = Vec::new();
    for (i, (name, origin, want)) in files.iter().enumerate() {
        here.push(fetch_one(name, origin, want, cache, cancel, &mut |got, total| progress(i + 1, n, got, total))?);
    }
    Ok(here)
}

/// A file that isn't a release's, fetched as one is: `name` from `url`
/// into `cache` (kept: not fetched again while a checked copy is
/// there), refused unless its SHA-256 is `want`. Where it is. (The font
/// with emoji a Rex host's screens are given: `olo-rex-link screen
/// install`.)
pub fn fetch_file(name: &str, url: &str, want: &str, cache: &Path, cancel: &AtomicBool, progress: &mut dyn FnMut(u64, u64)) -> Result<PathBuf, String> {
    fetch_one(name, &Origin::Url(url.to_owned()), want, cache, cancel, progress)
}

/// One file of a release, `name` from `origin`, whose SHA-256 is `want`.
fn fetch_one(name: &str, origin: &Origin, want: &str, cache: &Path, cancel: &AtomicBool, progress: &mut dyn FnMut(u64, u64)) -> Result<PathBuf, String> {
    let path = match origin {
        Origin::File(p) => p.clone(),
        Origin::Url(url) => {
            let dir = cache.to_path_buf();
            std::fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
            let path = dir.join(name);
            if path.exists() && digest_matching(&path, want).is_ok_and(|h| h == want) {
                return Ok(path);
            }
            let part = dir.join(format!("{name}.part"));
            // (Across a network change, a cable pulled or Wi-Fi left, it
            // goes on where it broke off, on the new one.)
            let mut body = olo_net::http::Download::start(&agent(), url, None, Some(cancel)).map_err(|e| match e {
                ureq::Error::StatusCode(code) => format!("the download answered {code} ({url})"),
                e => format!("the download couldn't start: {e}"),
            })?;
            let total = body.total().unwrap_or(0);
            let mut out = std::fs::File::create(&part).map_err(|e| format!("{}: {e}", part.display()))?;
            let mut buf = vec![0u8; 1 << 20];
            let mut got = 0u64;
            loop {
                if cancel.load(Ordering::Relaxed) {
                    return Err("stopped".into());
                }
                let n = body.read(&mut buf).map_err(|e| format!("the download broke off: {e}"))?;
                if n == 0 {
                    break;
                }
                out.write_all(&buf[..n]).map_err(|e| format!("{}: {e}", part.display()))?;
                got += n as u64;
                progress(got, total);
            }
            out.sync_all().map_err(|e| e.to_string())?;
            std::fs::rename(&part, &path).map_err(|e| e.to_string())?;
            path
        }
    };
    let have = digest_matching(&path, want).map_err(|e| format!("{}: {e}", path.display()))?;
    if have != want {
        if matches!(origin, Origin::Url(_)) {
            let _ = std::fs::remove_file(&path);
        }
        let alg = if want.len() == 128 { "SHA-512" } else { "SHA-256" };
        return Err(format!("{name} isn't what was published (its {alg} is {have}, not {want})"));
    }
    Ok(path)
}

/// Reads through, counting what's read (for the progress bar): `before`
/// is what the archives before this one came to.
struct Counting<'a, R> {
    inner: R,
    read: u64,
    before: u64,
    total: u64,
    progress: &'a mut dyn FnMut(u64, u64),
}

impl<R: Read> Read for Counting<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.read += n as u64;
        (self.progress)(self.before + self.read, self.total);
        Ok(n)
    }
}

/// Setup and the updater unpack before they can take the placement
/// lock. Each attempt owns its files through the last installation step.
pub fn staging_dir(cache: &Path) -> Result<tempfile::TempDir, String> {
    std::fs::create_dir_all(cache).and_then(|()| tempfile::Builder::new().prefix("install-").tempdir_in(cache)).map_err(|e| format!("{}: {e}", cache.display()))
}

/// The archives (Olo's, then its parts) unpacked into `into` (made empty
/// first), one over another: `into/olo/…`.
pub fn unpack(archives: &[PathBuf], into: &Path, cancel: &AtomicBool, progress: Box<dyn FnMut(u64, u64)>) -> Result<PathBuf, String> {
    unpack_telling(archives, into, cancel, progress)
}

/// [`unpack`], told through something that needn't outlive the call.
fn unpack_telling<'a>(archives: &[PathBuf], into: &Path, cancel: &AtomicBool, mut progress: Box<dyn FnMut(u64, u64) + 'a>) -> Result<PathBuf, String> {
    let _ = std::fs::remove_dir_all(into);
    std::fs::create_dir_all(into).map_err(|e| format!("{}: {e}", into.display()))?;
    let sizes: Vec<u64> = archives.iter().map(|a| std::fs::metadata(a).map(|m| m.len()).unwrap_or(0)).collect();
    let (total, mut before) = (sizes.iter().sum(), 0);
    for (archive, size) in archives.iter().zip(&sizes) {
        let file = std::fs::File::open(archive).map_err(|e| format!("{}: {e}", archive.display()))?;
        let counting = Counting { inner: std::io::BufReader::new(file), read: 0, before, total, progress: &mut *progress };
        let decoder = zstd::stream::read::Decoder::new(counting).map_err(|e| format!("the archive couldn't be opened: {e}"))?;
        let mut tar = tar::Archive::new(decoder);
        tar.set_preserve_permissions(true);
        for entry in tar.entries().map_err(|e| format!("the archive couldn't be read: {e}"))? {
            if cancel.load(Ordering::Relaxed) {
                return Err("stopped".into());
            }
            let mut entry = entry.map_err(|e| format!("the archive is damaged: {e}"))?;
            // (Only what's under olo/, nothing outside the folder.)
            let path = entry.path().map_err(|e| e.to_string())?.into_owned();
            if !path.starts_with("olo") || path.components().any(|c| matches!(c, std::path::Component::ParentDir | std::path::Component::RootDir)) {
                return Err(format!("the archive has something it shouldn't: {}", path.display()));
            }
            entry.unpack_in(into).map_err(|e| format!("{}: {e}", path.display()))?;
        }
        before += size;
    }
    let olo = into.join("olo");
    if !olo.join("bin/olo-session").is_file() {
        return Err("the archive has no Olo in it".into());
    }
    Ok(olo)
}

/// The version an unpacked Olo is.
pub fn version_of(olo: &Path) -> String {
    std::fs::read_to_string(olo.join("VERSION")).unwrap_or_default().trim().to_owned()
}

/// Copy `from` (a file) to `to`, through a sibling renamed into place.
fn put_file(from: &Path, to: &Path) -> std::io::Result<()> {
    let tmp = to.with_file_name(format!(".{}.new", to.file_name().and_then(|n| n.to_str()).unwrap_or("file")));
    let _ = std::fs::remove_file(&tmp);
    std::fs::copy(from, &tmp)?;
    std::fs::rename(&tmp, to)
}

/// Copy the tree `from` into `to`, every file over its old self.
fn put_tree(from: &Path, to: &Path, done: &mut dyn FnMut()) -> std::io::Result<()> {
    // A group writable directory would invalidate a signed Browser set
    // on accounts with a 0002 umask.
    std::fs::DirBuilder::new().recursive(true).mode(0o755).create(to)?;
    for e in std::fs::read_dir(from)? {
        let e = e?;
        let target = to.join(e.file_name());
        if e.file_type()?.is_dir() {
            put_tree(&e.path(), &target, done)?;
        } else {
            put_file(&e.path(), &target)?;
            done();
        }
    }
    Ok(())
}

fn count_files(dir: &Path) -> u64 {
    std::fs::read_dir(dir).into_iter().flatten().flatten().map(|e| if e.file_type().is_ok_and(|t| t.is_dir()) { count_files(&e.path()) } else { 1 }).sum()
}

/// What goes in the home folder, from an unpacked Olo `olo`: its programs
/// in `home/.local/bin`, its data in `home/.local/share/olo`, and `op`,
/// `pbcopy` and `pbpaste` beside the programs (never over the person's
/// own). `progress` gets (files so far, of how many).
pub fn place(olo: &Path, home: &Path, progress: &mut dyn FnMut(u64, u64)) -> Result<(), String> {
    place_files(olo, home, progress)?.record_install(None)
}

/// Setup can offer a retry when another installer holds the write lock.
#[derive(Debug)]
pub enum PlacementError {
    Busy,
    Copy(String),
}

impl From<String> for PlacementError {
    fn from(message: String) -> Self {
        Self::Copy(message)
    }
}

impl From<PlacementError> for String {
    fn from(error: PlacementError) -> Self {
        match error {
            PlacementError::Busy => "Another Olo installation is running. Wait for it to finish, then try again.".into(),
            PlacementError::Copy(message) => message,
        }
    }
}

/// Setup finishes configuring the session before committing the receipt.
pub fn place_files(olo: &Path, home: &Path, progress: &mut dyn FnMut(u64, u64)) -> Result<Placement, PlacementError> {
    let (bin, share) = (home.join(".local/bin"), home.join(".local/share/olo"));
    let err = |e: std::io::Error| e.to_string();
    std::fs::create_dir_all(&bin).map_err(err)?;
    let placement = Placement::begin(olo, &home.join(".local"))?;
    let total = count_files(&olo.join("bin")) + count_files(&olo.join("share/olo"));
    let mut n = 0u64;
    // Install the engine and its receipt before exposing the new Browser.
    put_tree(&olo.join("share/olo"), &share, &mut || {
        n += 1;
        progress(n, total);
    })
    .map_err(|e| format!("{}: {e}", share.display()))?;
    for e in std::fs::read_dir(olo.join("bin")).map_err(err)?.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        n += 1;
        progress(n, total);
        // (Face unlock's PAM module goes with the programs: Preferences
        // installs it from beside them. The keyring's is the login
        // screen's step, from the unpacked Olo.)
        if !name.starts_with("olo-") && name != "libpam_olo_face.so" {
            continue;
        }
        put_file(&e.path(), &bin.join(&name)).map_err(|e| format!("{}: {e}", bin.join(&name).display()))?;
    }
    for (name, ours) in [("op", "olo-op"), ("pbcopy", "olo-pbcopy"), ("pbpaste", "olo-pbpaste")] {
        let link = bin.join(name);
        if bin.join(ours).is_file() && std::fs::symlink_metadata(&link).is_err() {
            let _ = std::os::unix::fs::symlink(ours, &link);
        }
    }
    Ok(placement)
}

/// The version installed in `home`, if any.
pub fn installed(home: &Path) -> Option<String> {
    let v = std::fs::read_to_string(home.join(".local/share/olo/version")).ok()?;
    let v = v.trim();
    (!v.is_empty() && home.join(".local/bin/olo-session").is_file()).then(|| v.to_owned())
}

/// What an installed Olo under `prefix` (`~/.local`: its programs in
/// `bin`, its data in `share/olo`) is, as far as its releases go.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Installed {
    /// The release's version it was installed from (Setup's, or an
    /// upgrade's): `share/olo/version`.
    pub version: Option<String>,
    /// When that release's commit was made (an upgrade records it:
    /// `share/olo/release.json`).
    pub committed: Option<u64>,
    /// When that release was published (`share/olo/release.json`).
    pub published: Option<u64>,
    /// Which GitHub repository that release came from (`share/olo/release.json`),
    /// None for older installs or builds from source.
    pub repo: Option<String>,
    /// When its programs were last put there (the newest of them), in
    /// seconds since the epoch: what a build tree's install leaves to go
    /// by.
    pub at: Option<u64>,
    /// The SHA-256 of each archive of the release installed
    /// (`share/olo/release.sha256`): a part it already has isn't
    /// fetched again (the wallpapers, 1.6 GB, change rarely).
    pub sums: Vec<String>,
}

/// Older Setup versions recorded the entire release even when the
/// user left out the wallpaper pack. An empty folder cannot supply it.
fn has_wallpapers(share: &Path) -> bool {
    std::fs::read_dir(share.join("wallpapers")).is_ok_and(|mut files| files.any(|entry| entry.is_ok()))
}

/// What's installed under `prefix`.
pub fn installed_in(prefix: &Path) -> Installed {
    let share = prefix.join("share/olo");
    let version = std::fs::read_to_string(share.join("version")).ok().map(|v| v.trim().to_owned()).filter(|v| !v.is_empty());
    let record: serde_json::Value = std::fs::read(share.join("release.json")).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
    let at = std::fs::read_dir(prefix.join("bin"))
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().starts_with("olo-"))
        .filter_map(|e| e.metadata().ok()?.modified().ok()?.duration_since(std::time::UNIX_EPOCH).ok().map(|d| d.as_secs()))
        .max();
    let sums = std::fs::read_to_string(share.join("release.sha256"))
        .map(|t| sums_of(&t).into_iter().filter(|(_, name)| !name.starts_with("olo-wallpapers-") || has_wallpapers(&share)).map(|(h, _)| h).collect())
        .unwrap_or_default();
    Installed { version, committed: record["committed"].as_u64(), published: record["published"].as_u64(), repo: record["repo"].as_str().filter(|s| !s.is_empty()).map(str::to_owned), at, sums }
}

/// Whether `release` is newer than what's `installed`: not the version
/// it is; made after the release it came from was, where that's known,
/// else after its programs were last put there (a build tree's install:
/// a release made from an older commit than the build installed isn't
/// offered over it).
pub fn is_newer(release: &Release, installed: &Installed) -> bool {
    if installed.repo.as_deref().is_some_and(|repo| !repo.eq_ignore_ascii_case(&release.repo)) {
        return true;
    }
    if installed.version.as_deref() == Some(release.version.as_str()) {
        return false;
    }
    match (installed.committed, installed.at) {
        (Some(c), _) => release.made() > c,
        // (A minute's grace: a build installed as the release was made.)
        (None, Some(at)) => release.made() > at + 60,
        (None, None) => true,
    }
}

/// Whether the files at `a` and `b` hold the same.
fn same_file(a: &Path, b: &Path) -> bool {
    let (Ok(ma), Ok(mb)) = (std::fs::metadata(a), std::fs::metadata(b)) else { return false };
    if ma.len() != mb.len() {
        return false;
    }
    let (Ok(mut fa), Ok(mut fb)) = (std::fs::File::open(a), std::fs::File::open(b)) else { return false };
    let (mut ba, mut bb) = (vec![0u8; 1 << 20], vec![0u8; 1 << 20]);
    loop {
        let (Ok(na), Ok(nb)) = (read_full(&mut fa, &mut ba), read_full(&mut fb, &mut bb)) else { return false };
        if na != nb || ba[..na] != bb[..nb] {
            return false;
        }
        if na == 0 {
            return true;
        }
    }
}

/// Reads until `buf` is full or the file ends; how much.
fn read_full(f: &mut std::fs::File, buf: &mut [u8]) -> std::io::Result<usize> {
    let mut n = 0;
    while n < buf.len() {
        match f.read(&mut buf[n..])? {
            0 => break,
            k => n += k,
        }
    }
    Ok(n)
}

/// An unpacked Olo `olo` put in place under `prefix` (`~/.local`), as an
/// upgrade does: each program that differs from the one there, written
/// beside it and renamed over it (a running one keeps its file); the
/// keyring's PAM module in `lib/olo` (Olo Doctor puts it where the login
/// screen loads it); the data copied over; `retire`'s programs (ones Olo
/// no longer has) taken away; and what was installed recorded (its
/// version, and, from `release`, its commit's time and checksum file).
/// The programs that changed, by name. `progress` gets (files so far,
/// of how many).
pub fn place_prefix(olo: &Path, prefix: &Path, retire: &[String], release: Option<&Release>, progress: &mut dyn FnMut(u64, u64)) -> Result<Vec<String>, String> {
    place_locked(olo, prefix, retire, release, &[], progress, Placement::lock(prefix)?)
}

fn place_locked(
    olo: &Path,
    prefix: &Path,
    retire: &[String],
    release: Option<&Release>,
    skipped: &[String],
    progress: &mut dyn FnMut(u64, u64),
    lock: browser::InstallLock,
) -> Result<Vec<String>, String> {
    let (bin, share) = (prefix.join("bin"), prefix.join("share/olo"));
    let err = |p: &Path, e: std::io::Error| format!("{}: {e}", p.display());
    std::fs::create_dir_all(&bin).map_err(|e| err(&bin, e))?;
    let placement = Placement::locked(olo, prefix, lock)?;
    let total = count_files(&olo.join("bin")) + count_files(&olo.join("share/olo"));
    let mut n = 0u64;
    let mut changed = Vec::new();
    // A running Browser still reads the previous release's directory.
    if olo.join("share/olo").is_dir() {
        put_tree(&olo.join("share/olo"), &share, &mut || {
            n += 1;
            progress(n, total);
        })
        .map_err(|e| err(&share, e))?;
    }
    for e in std::fs::read_dir(olo.join("bin")).map_err(|e| err(&olo.join("bin"), e))?.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        n += 1;
        progress(n, total);
        let target = if name == "pam_olo_keyring.so" {
            let lib = prefix.join("lib/olo");
            std::fs::create_dir_all(&lib).map_err(|e| err(&lib, e))?;
            lib.join(&name)
        } else if (name.starts_with("olo-") && !name.contains('.')) || name == "libpam_olo_face.so" {
            bin.join(&name)
        } else {
            continue;
        };
        if same_file(&e.path(), &target) {
            continue;
        }
        put_file(&e.path(), &target).map_err(|e| err(&target, e))?;
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o755)).map_err(|e| err(&target, e))?;
        if target.parent() == Some(bin.as_path()) {
            changed.push(name);
        }
    }
    changed.sort();
    for name in retire {
        let gone = bin.join(name);
        match std::fs::remove_file(&gone) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(err(&gone, e)),
        }
    }
    for (name, ours) in [("op", "olo-op"), ("pbcopy", "olo-pbcopy"), ("pbpaste", "olo-pbpaste")] {
        let link = bin.join(name);
        if bin.join(ours).is_file() && std::fs::symlink_metadata(&link).is_err() {
            let _ = std::os::unix::fs::symlink(ours, &link);
        }
    }
    placement.record_install_skipping(release, skipped)?;
    Ok(changed)
}

/// Keep the writer lock and rollback choice across Setup's remaining steps.
/// Dropping this without committing leaves older Browser sets in place.
pub struct Placement {
    prefix: PathBuf,
    version: String,
    share_lock: browser::InstallLock,
    browser: Option<browser::Pending>,
}

impl Placement {
    fn begin(olo: &Path, prefix: &Path) -> Result<Self, PlacementError> {
        Self::locked(olo, prefix, Self::lock(prefix)?)
    }

    fn lock(prefix: &Path) -> Result<browser::InstallLock, PlacementError> {
        use std::fs::TryLockError;

        let err = |e: std::io::Error| format!("{}: {e}", prefix.join("share/olo").display());
        std::fs::create_dir_all(prefix).map_err(err)?;
        let share_lock = browser::install_dir(prefix).map_err(err)?;
        match browser::InstallLock::take(share_lock) {
            Ok(lock) => Ok(lock),
            Err(TryLockError::WouldBlock) => Err(PlacementError::Busy),
            Err(TryLockError::Error(error)) => Err(err(error).into()),
        }
    }

    fn locked(olo: &Path, prefix: &Path, share_lock: browser::InstallLock) -> Result<Self, PlacementError> {
        let version = version_of(olo);
        let browser = browser::begin(olo, &share_lock, &version)?;
        Ok(Self { prefix: prefix.to_owned(), version, share_lock, browser })
    }

    /// Older sessions still read the version file. Publish the receipt last.
    pub fn record_install(self, release: Option<&Release>) -> Result<(), String> {
        self.record_install_skipping(release, &[])
    }

    /// Store only the parts installed here. Keep the full checksum
    /// file on the Release so it still identifies the reviewed download.
    pub fn record_install_skipping(self, release: Option<&Release>, skipped: &[String]) -> Result<(), String> {
        use olo_protocol::updates::write_atomic;
        let Self { prefix, version, share_lock, browser } = self;
        let share = prefix.join("share/olo");
        let mut record = serde_json::json!({
            "recorded": true, "version": version, "tag": release.map(|r| &r.tag),
            "repo": release.map(|r| &r.repo), "committed": release.and_then(|r| r.committed),
            "published": release.map(|r| r.published),
        });
        if let Some(pending) = &browser {
            pending.record(&mut record);
        }
        let put = |name: &str, body: &str| write_atomic(&share.join(name), body.as_bytes()).map_err(|e| format!("{name}: {e}"));
        let previous = ["version", "release.sha256"].map(|name| (share.join(name), std::fs::read(share.join(name)).ok()));
        let sums: String = release
            .map(|r| {
                r.sums
                    .split_inclusive('\n')
                    .filter(|line| {
                        sums_of(line).first().is_none_or(|(hash, name)| *name == r.source.name || (!skipped.contains(hash) && (!name.starts_with("olo-wallpapers-") || has_wallpapers(&share))))
                    })
                    .collect()
            })
            .unwrap_or_default();
        put("release.sha256", &sums)?;
        if let Err(e) = put("version", &format!("{version}\n")).and_then(|_| put("release.json", &record.to_string())) {
            for (path, old) in previous {
                if let Some(bytes) = old {
                    let _ = write_atomic(&path, &bytes);
                } else {
                    let _ = std::fs::remove_file(path);
                }
            }
            return Err(e);
        }
        if let Some(pending) = browser {
            browser::finish(pending, &share_lock, &record);
        }
        Ok(())
    }
}

/// What [`install`] is asked.
#[derive(Debug, Clone, Default)]
pub struct Install {
    /// An archive (a file or a URL, its `.sha256` beside it), not one of
    /// GitHub's releases.
    pub from: Option<String>,
    /// The release tagged so (an older one too), not the newest.
    pub tag: Option<String>,
    /// Programs Olo no longer has, taken away.
    pub retire: Vec<String>,
    /// Parts left out, each by how its file's name begins
    /// (`olo-wallpapers-`: a Rex host's screens do without them, 1.6 GB).
    pub without: Vec<String>,
}

/// A release downloaded, checked, unpacked and put in place under
/// `prefix` (`olo-release install`, and Olo put on a Rex host for its
/// agents' screens: `olo-rex-link screen install`): the newest, or the
/// one `ask` names. `tell` hears how far it is ("downloading",
/// "unpacking", "installing": done, of how much), as often as it moves.
/// The programs that changed, and the version now there.
pub fn install(prefix: &Path, ask: &Install, cancel: &AtomicBool, tell: &mut dyn FnMut(&'static str, u64, u64)) -> Result<(Vec<String>, String), String> {
    install_with_repo(prefix, None, ask, &cache_dir(), cancel, tell)
}

/// [`install`], from `repo` (None: the official repository).
pub fn install_repo(prefix: &Path, repo: Option<&str>, ask: &Install, cancel: &AtomicBool, tell: &mut dyn FnMut(&'static str, u64, u64)) -> Result<(Vec<String>, String), String> {
    install_with_repo(prefix, repo, ask, &cache_dir(), cancel, tell)
}

/// [`install`], with its downloads and what it unpacks in `cache`.
pub fn install_with(prefix: &Path, ask: &Install, cache: &Path, cancel: &AtomicBool, tell: &mut dyn FnMut(&'static str, u64, u64)) -> Result<(Vec<String>, String), String> {
    install_with_repo(prefix, None, ask, cache, cancel, tell)
}

/// [`install_with`], from `repo` (None: the official repository).
pub fn install_with_repo(prefix: &Path, repo: Option<&str>, ask: &Install, cache: &Path, cancel: &AtomicBool, tell: &mut dyn FnMut(&'static str, u64, u64)) -> Result<(Vec<String>, String), String> {
    install_checked(prefix, repo, ask, cache, cancel, tell, None)
}

/// A tag can be moved between review and download. Check the release
/// returned by the lookup that actually supplies the download URLs.
pub fn install_checked(
    prefix: &Path,
    repo: Option<&str>,
    ask: &Install,
    cache: &Path,
    cancel: &AtomicBool,
    tell: &mut dyn FnMut(&'static str, u64, u64),
    expected: Option<(&str, Option<&str>)>,
) -> Result<(Vec<String>, String), String> {
    install_checking(prefix, repo, ask, cache, cancel, tell, expected, &mut || Ok::<(), std::convert::Infallible>(())).map_err(|stopped| match stopped {
        NotInstalled::Failed(why) => why,
        NotInstalled::Refused(never) => match never {},
    })
}

/// Why [`install_repo_checking`] did not install.
#[derive(Debug)]
pub enum NotInstalled<E> {
    /// Its `before_placing` refused, and what it gave as the reason.
    /// Nothing under the prefix changed.
    Refused(E),
    /// Anything else, in the words [`install`] has for it. Where it failed
    /// while Olo was being put, some of it may be put already: the next
    /// install mends that.
    Failed(String),
}

impl<E> From<String> for NotInstalled<E> {
    fn from(why: String) -> Self {
        Self::Failed(why)
    }
}

/// [`install_repo`], asking `before_placing` once the release is fetched
/// and unpacked, as the last thing before anything under `prefix` changes.
/// A fetch takes minutes, and what was true when it began (no screen runs
/// on the Olo there) need not be true any more. Refused, the install ends
/// there ([`NotInstalled::Refused`]) and `prefix` is as it was. Downloaded
/// archives stay in the cache for another try. Each attempt removes its
/// own unpacked files. Other failures may have changed `prefix`.
pub fn install_repo_checking<E>(
    prefix: &Path,
    repo: Option<&str>,
    ask: &Install,
    cancel: &AtomicBool,
    tell: &mut dyn FnMut(&'static str, u64, u64),
    before_placing: &mut dyn FnMut() -> Result<(), E>,
) -> Result<(Vec<String>, String), NotInstalled<E>> {
    install_checking(prefix, repo, ask, &cache_dir(), cancel, tell, None, before_placing)
}

/// [`install_checked`] and [`install_repo_checking`] both.
#[allow(clippy::too_many_arguments)]
fn install_checking<E>(
    prefix: &Path,
    repo: Option<&str>,
    ask: &Install,
    cache: &Path,
    cancel: &AtomicBool,
    tell: &mut dyn FnMut(&'static str, u64, u64),
    expected: Option<(&str, Option<&str>)>,
    before_placing: &mut dyn FnMut() -> Result<(), E>,
) -> Result<(Vec<String>, String), NotInstalled<E>> {
    let mut installed = installed_in(prefix);
    // The newest release (its checksum file and commit known: recorded
    // as it's installed), or the archive given.
    let (source, release) = match (&ask.from, &ask.tag) {
        (Some(given), _) => (find(Some(given))?, None),
        (None, Some(tag)) => {
            let r = by_tag_or_version_repo(repo, tag)?;
            (r.source.clone(), Some(r))
        }
        (None, None) => {
            let r = latest_repo(repo)?;
            (r.source.clone(), Some(r))
        }
    };
    if let Some((version, checksum)) = expected
        && !release.as_ref().is_some_and(|r| r.version == version && ask.tag.as_ref() == Some(&r.tag) && checksum.is_none_or(|sum| r.checksum() == sum))
    {
        return Err(NotInstalled::Failed("The release changed. Check again before installing.".into()));
    }
    // (A part left out is one it "has": never fetched.)
    let sums = match &release {
        Some(r) => r.sums.clone(),
        None => read_sums(&source.sums)?,
    };
    let mut skipped = omitted_parts(&source, &sums, &ask.without);
    skipped.retain(|hash| !installed.sums.contains(hash));
    installed.sums.extend_from_slice(&skipped);
    // (Bytes across all the files: the archive, and the parts it hasn't.)
    let total: u64 = release.as_ref().map_or(0, |r| r.download_bytes(&installed));
    let mut before = 0u64;
    let mut current = (0usize, 0u64);
    let archives = fetch_verified(&source, &sums, &installed.sums, cache, cancel, &mut |file, _, got, of| {
        if file != current.0 {
            before += current.1;
            current = (file, 0);
        }
        current.1 = of;
        let (done, all) = if total > 0 { (before + got, total) } else { (got, of) };
        tell("downloading", done, all);
    })?;
    let stage = staging_dir(cache)?;
    let olo = unpack_telling(&archives, &stage.path().join("unpacked"), cancel, Box::new(|done, all| tell("unpacking", done, all)))?;
    let version = version_of(&olo);
    if cancel.load(std::sync::atomic::Ordering::Relaxed) || release.as_ref().is_some_and(|r| r.version != version) {
        return Err(NotInstalled::Failed("The installation stopped before any programs were replaced.".into()));
    }
    // Start holds the same directory shared until its screen is listed.
    // Keep it locked from the final inventory through the last replacement.
    // A first install must still leave an absent prefix alone on refusal.
    let installed = || prefix.join("bin/olo-session").try_exists().map_err(|e| e.to_string());
    let lock = (installed()? || prefix.join("share/olo").try_exists().map_err(|e| e.to_string())?).then(|| Placement::lock(prefix)).transpose().map_err(String::from)?;
    before_placing().map_err(NotInstalled::Refused)?;
    let lock = match lock {
        Some(lock) => lock,
        None => {
            let lock = Placement::lock(prefix).map_err(String::from)?;
            if installed()? {
                return Err(String::from(PlacementError::Busy).into());
            }
            lock
        }
    };
    let changed = place_locked(&olo, prefix, &ask.retire, release.as_ref(), &skipped, &mut |done, all| tell("installing", done, all), lock)?;
    // Given archives belong to the caller, even in the cache.
    if matches!(source.archive, Origin::Url(_)) {
        for a in archives.iter().filter(|a| a.starts_with(cache)) {
            let _ = std::fs::remove_file(a);
        }
    }
    Ok((changed, version))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_checksum_file_names_the_hash() {
        let h = "a".repeat(64);
        assert_eq!(expected(&format!("{h}  olo-1-x86_64.tar.zst\n"), "olo-1-x86_64.tar.zst"), Some(h.clone()));
        assert_eq!(expected(&format!("{h} *olo-1-x86_64.tar.zst\n"), "olo-1-x86_64.tar.zst"), Some(h.clone()));
        assert_eq!(expected("nonsense", "x"), None);
    }

    /// An archive `name` of `files` (each its path, text and mode) made in
    /// `dir`. Its SHA-256.
    fn archive_in(dir: &Path, name: &str, files: &[(&str, &str, u32)]) -> String {
        let path = dir.join(name);
        let mut tar = tar::Builder::new(zstd::stream::write::Encoder::new(std::fs::File::create(&path).unwrap(), 1).unwrap());
        for (file, text, mode) in files {
            let mut header = tar::Header::new_gnu();
            header.set_size(text.len() as u64);
            header.set_mode(*mode);
            header.set_cksum();
            tar.append_data(&mut header, file, text.as_bytes()).unwrap();
        }
        tar.into_inner().unwrap().finish().unwrap();
        sha256_of(&path).unwrap()
    }

    /// Scratch for a test that names a file in it as a `String`, which an
    /// install's `from` is: under the usual folder, or under `/var/tmp`
    /// when the usual one's path is no UTF-8 and can't be said as one.
    /// Made new and removed when dropped, as the usual one is.
    fn utf8_scratch(prefix: &str) -> tempfile::TempDir {
        if crate::test_dir::root().to_str().is_some() { crate::test_dir::new(prefix) } else { crate::test_dir::create(Path::new("/var/tmp"), prefix, 6) }
    }

    #[test]
    fn a_concurrent_install_cannot_replace_the_archive_already_checked() {
        let dir = utf8_scratch("release-staging-");
        let root = dir.path();
        let make = |version: &str| {
            let name = format!("olo-{version}-x86_64.tar.zst");
            let sum = archive_in(root, &name, &[("olo/VERSION", version, 0o644), ("olo/bin/olo-session", version, 0o755)]);
            std::fs::write(root.join(format!("{name}.sha256")), format!("{sum}  {name}\n")).unwrap();
            Install { from: Some(root.join(name).to_str().unwrap().to_owned()), ..Default::default() }
        };
        let (first, next) = (make("8"), make("9"));
        let (prefix, cache, stop) = (root.join("first"), root.join("cache"), AtomicBool::new(false));
        let (_, version) = install_checking(&prefix, None, &first, &cache, &stop, &mut |_, _, _| {}, None, &mut || {
            let other = install_checking(&root.join("second"), None, &next, &cache, &stop, &mut |_, _, _| {}, None, &mut || Err("busy"));
            assert!(matches!(other, Err(NotInstalled::Refused("busy"))));
            Ok::<(), ()>(())
        })
        .unwrap();
        assert_eq!(version, "8");
        assert_eq!(std::fs::read_to_string(prefix.join("bin/olo-session")).unwrap(), "8");
        assert_eq!(installed_in(&prefix).version.as_deref(), Some("8"));
    }

    /// Two installs at once for one account, each for a prefix of its own.
    /// The first is refused while the second waits between its unpacking
    /// and its putting, and the second still installs: every install
    /// unpacked into one folder, `upgrade`, and the first one's clearing
    /// took what the second was about to put. A refusal removes nothing.
    #[test]
    fn an_install_that_is_refused_leaves_another_installs_unpacking_alone() {
        /// How long either install waits on the other before the test
        /// takes it for hung: a guard, never a measure.
        const HANG_GUARD: Duration = Duration::from_secs(60);
        let scratch = utf8_scratch("release-two-installs-");
        let dir = scratch.path();
        let sum = archive_in(dir, "olo-9-x86_64.tar.zst", &[("olo/VERSION", "9\n", 0o644), ("olo/bin/olo-session", "#!/bin/sh\n", 0o755)]);
        std::fs::write(dir.join("olo-9-x86_64.tar.zst.sha256"), format!("{sum}  olo-9-x86_64.tar.zst\n")).unwrap();
        let ask = Install { from: Some(dir.join("olo-9-x86_64.tar.zst").to_str().unwrap().to_owned()), ..Default::default() };
        let (cache, first, second) = (dir.join("cache"), dir.join("first"), dir.join("second"));
        let stop = AtomicBool::new(false);
        let (unpacked, second_unpacked) = std::sync::mpsc::channel::<()>();
        let (go_on, may_go_on) = std::sync::mpsc::channel::<()>();
        let mut for_second = Some((unpacked, may_go_on));
        std::thread::scope(|threads| {
            let mut other = None;
            let (ask, cache, stop, second) = (&ask, &cache, &stop, &second);
            let refused = install_checking(&first, None, ask, cache, stop, &mut |_, _, _| {}, None, &mut || {
                let (unpacked, may_go_on) = for_second.take().expect("asked once");
                other = Some(threads.spawn(move || {
                    install_checking(second, None, ask, cache, stop, &mut |_, _, _| {}, None, &mut || {
                        unpacked.send(()).map_err(|e| e.to_string())?;
                        may_go_on.recv_timeout(HANG_GUARD).map_err(|e| format!("not told to go on: {e}"))
                    })
                }));
                second_unpacked.recv_timeout(HANG_GUARD).expect("the second install unpacks while the first waits to be told");
                Err("a screen runs")
            });
            assert!(matches!(refused, Err(NotInstalled::Refused("a screen runs"))), "{refused:?}");
            go_on.send(()).unwrap();
            let (changed, version) = other.unwrap().join().unwrap().expect("the second install puts what it unpacked");
            assert_eq!((changed, version.as_str()), (vec!["olo-session".to_owned()], "9"));
        });
        assert!(second.join("bin/olo-session").is_file() && !first.join("bin").exists());
        assert_eq!(installed_in(&second).version.as_deref(), Some("9"));
    }

    /// An archive given to an install is the giver's to keep, in the cache
    /// folder too (outside `upgrade`, where installs unpack): only what an
    /// install fetched from a URL goes when it is done. Every archive under
    /// the cache folder was removed after an install that went well, a
    /// person's own among them.
    #[test]
    fn an_archive_given_from_the_cache_folder_is_kept() {
        let scratch = utf8_scratch("release-given-");
        let (cache, prefix) = (scratch.path().join("cache"), scratch.path().join("host"));
        let given = cache.join("mine");
        std::fs::create_dir_all(&given).unwrap();
        let sum = archive_in(&given, "olo-9-x86_64.tar.zst", &[("olo/VERSION", "9\n", 0o644), ("olo/bin/olo-session", "#!/bin/sh\n", 0o755)]);
        std::fs::write(given.join("olo-9-x86_64.tar.zst.sha256"), format!("{sum}  olo-9-x86_64.tar.zst\n")).unwrap();
        let ask = Install { from: Some(given.join("olo-9-x86_64.tar.zst").to_str().unwrap().to_owned()), ..Default::default() };
        let stop = AtomicBool::new(false);
        let refused = install_checking(&prefix, None, &ask, &cache, &stop, &mut |_, _, _| {}, None, &mut || Err("a screen runs"));
        assert!(matches!(refused, Err(NotInstalled::Refused("a screen runs"))), "{refused:?}");
        assert!(given.join("olo-9-x86_64.tar.zst").is_file() && !prefix.join("bin").exists());
        assert_eq!(install_with(&prefix, &ask, &cache, &stop, &mut |_, _, _| {}).unwrap().1, "9");
        assert!(given.join("olo-9-x86_64.tar.zst").is_file() && given.join("olo-9-x86_64.tar.zst.sha256").is_file());
    }

    /// A release installed from its files under a prefix: its programs
    /// and data there, what it is recorded, the archive given left where
    /// it was; and without a part (a Rex host's screens do without the
    /// wallpapers), that part's files not there, nor asked for (its file
    /// isn't even beside the archive).
    #[test]
    fn a_release_is_installed_under_a_prefix_without_a_part_left_out() {
        let scratch = utf8_scratch("release-install-");
        let dir = scratch.path();
        let archive = |name: &str, files: &[(&str, &str, u32)]| archive_in(dir, name, files);
        let olo = archive(
            "olo-9-x86_64.tar.zst",
            &[("olo/VERSION", "9\n", 0o644), ("olo/bin/olo-session", "#!/bin/sh\n", 0o755), ("olo/bin/olo-screen", "#!/bin/sh\n", 0o755), ("olo/share/olo/icons/a.svg", "<svg/>", 0o644)],
        );
        let walls = archive("olo-wallpapers-9.tar.zst", &[("olo/share/olo/wallpapers/hill.webp", "a hill", 0o644)]);
        std::fs::write(dir.join("olo-9-x86_64.tar.zst.sha256"), format!("{olo}  olo-9-x86_64.tar.zst\n{walls}  olo-wallpapers-9.tar.zst\n")).unwrap();
        let from = Some(dir.join("olo-9-x86_64.tar.zst").to_str().unwrap().to_owned());
        let stop = AtomicBool::new(false);

        // Without the wallpapers, whose file is gone meanwhile.
        std::fs::rename(dir.join("olo-wallpapers-9.tar.zst"), dir.join("kept")).unwrap();
        let (host, cache) = (dir.join("host"), dir.join("cache"));
        let mut said = Vec::new();
        let ask = Install { from: from.clone(), without: vec!["olo-wallpapers-".into()], ..Default::default() };
        // Refused once it is unpacked (a Rex host's screens began to run
        // meanwhile): nothing is put.
        let mut asked = 0;
        let unpacked = std::cell::Cell::new(false);
        let refused = install_checking(&host, None, &ask, &cache, &stop, &mut |stage, _, _| unpacked.set(stage == "unpacking"), None, &mut || {
            asked += 1;
            assert!(unpacked.get() && !host.join("bin").exists(), "asked after the unpacking, before anything is put");
            Err("a screen runs")
        });
        assert!(matches!(refused, Err(NotInstalled::Refused("a screen runs"))), "{refused:?}");
        assert_eq!(asked, 1);
        assert!(!host.join("bin").exists() && !host.join("share/olo/version").exists());
        let (changed, version) = install_with(&host, &ask, &cache, &stop, &mut |doing, _, _| {
            if said.last() != Some(&doing) {
                said.push(doing);
            }
        })
        .unwrap();
        assert_eq!((changed, version.as_str()), (vec!["olo-screen".to_owned(), "olo-session".to_owned()], "9"));
        assert_eq!(said, ["unpacking", "installing"], "nothing is downloaded from a file");
        assert!(host.join("bin/olo-session").is_file() && host.join("share/olo/icons/a.svg").is_file());
        assert!(!host.join("share/olo/wallpapers").exists(), "the part left out");
        assert_eq!(installed_in(&host).version.as_deref(), Some("9"));
        assert!(dir.join("olo-9-x86_64.tar.zst").is_file(), "an archive given is the giver's to keep");
        assert!(std::fs::read_dir(&cache).unwrap().next().is_none(), "what was unpacked is cleared away");
        // Another screen can't start between the final inventory and
        // placement, even when this archive matches what's installed.
        let may_start = || std::fs::File::open(host.join("share/olo")).unwrap().try_lock_shared();
        let again = install_checking(&host, None, &ask, &cache, &stop, &mut |_, _, _| {}, None, &mut || {
            assert!(matches!(may_start(), Err(std::fs::TryLockError::WouldBlock)), "a screen could start after the install checked the inventory");
            Ok::<(), ()>(())
        });
        assert_eq!(again.unwrap().0, Vec::<String>::new());
        assert!(may_start().is_ok());
        // As the Installer's `--without-wallpapers`: the wallpapers' part
        // taken as had, only Olo's downloaded.
        let src = find(from.as_deref()).unwrap();
        let had = left_out(&src, &["olo-wallpapers-"]).unwrap();
        assert_eq!(had, std::slice::from_ref(&walls));
        assert_eq!(fetch_into(&src, &had, &cache, &stop, &mut |_, _, _, _| {}).unwrap(), [dir.join("olo-9-x86_64.tar.zst")]);

        // With every part: the wallpapers too (and asked for: without
        // their file it fails, saying which).
        let all = Install { from, ..Default::default() };
        let whole = dir.join("whole");
        let missing = install_with(&whole, &all, &cache, &stop, &mut |_, _, _| {}).unwrap_err();
        assert!(missing.contains("olo-wallpapers-9.tar.zst"), "{missing}");
        std::fs::rename(dir.join("kept"), dir.join("olo-wallpapers-9.tar.zst")).unwrap();
        install_with(&whole, &all, &cache, &stop, &mut |_, _, _| {}).unwrap();
        assert_eq!(std::fs::read_to_string(whole.join("share/olo/wallpapers/hill.webp")).unwrap(), "a hill");
    }

    /// The archive's parts are the other archives its checksum file
    /// names, each beside it; nothing else there is one.
    #[test]
    fn the_checksum_file_names_the_parts() {
        let (a, b) = ("a".repeat(64), "b".repeat(64));
        let sums = format!("{a}  olo-1-x86_64.tar.zst\n{b}  olo-wallpapers-1.tar.zst\n{b}  ../evil.tar.zst\n{b}  notes.txt\nshort  x.tar.zst\n");
        assert_eq!(expected(&sums, "olo-1-x86_64.tar.zst"), Some(a.clone()));
        assert_eq!(parts(&sums, "olo-1-x86_64.tar.zst"), vec![("olo-wallpapers-1.tar.zst".to_owned(), b.clone())]);
        assert_eq!(parts(&format!("{a}  olo-1-x86_64.tar.zst\n"), "olo-1-x86_64.tar.zst"), vec![]);
        let beside = |o: Origin| match o.beside("w.tar.zst") {
            Origin::Url(u) => u,
            Origin::File(p) => p.to_string_lossy().into_owned(),
        };
        assert_eq!(beside(Origin::Url("https://example.org/releases/download/v1/olo-1-x86_64.tar.zst".into())), "https://example.org/releases/download/v1/w.tar.zst");
        assert_eq!(beside(Origin::File("/var/tmp/dist/olo-1-x86_64.tar.zst".into())), "/var/tmp/dist/w.tar.zst");
    }

    /// A tar pipe gives zstd no input size. Even this small archive must
    /// declare the full window that an installed updater has to accept.
    #[test]
    fn the_updater_reads_a_release_with_a_128_mib_window() {
        let scratch = crate::test_dir::new("release-window-");
        let dir = scratch.path();
        let mut encoder = zstd::stream::write::Encoder::new(Vec::new(), 1).unwrap();
        encoder.window_log(27).unwrap();
        encoder.include_contentsize(false).unwrap();
        let mut tar = tar::Builder::new(encoder);
        let mut header = tar::Header::new_gnu();
        let body = b"test session";
        header.set_size(body.len() as u64);
        header.set_mode(0o755);
        header.set_cksum();
        tar.append_data(&mut header, "olo/bin/olo-session", &body[..]).unwrap();
        let mut encoder = tar.into_inner().unwrap();
        encoder.flush().unwrap();
        let frame = encoder.finish().unwrap();
        // After the magic, the top three bits say whether a size is
        // present or the frame is a single segment. The window follows.
        assert_eq!(frame[4] & 0xe0, 0, "expected a stream without a content size");
        let base = 1usize << (10 + (frame[5] >> 3));
        let window = base + (base / 8) * usize::from(frame[5] & 7);
        assert_eq!(window, 128 << 20);
        let archive = dir.join("olo.tar.zst");
        std::fs::write(&archive, frame).unwrap();
        let olo = unpack(&[archive], &dir.join("stage"), &AtomicBool::new(false), Box::new(|_, _| {})).unwrap();
        assert_eq!(std::fs::read(olo.join("bin/olo-session")).unwrap(), body);
    }

    /// A release as tools/release.sh made it (`OLO_RELEASE=…/olo-VERSION-ARCH.tar.zst`),
    /// unpacked into a private folder as Setup does. Check that it has
    /// what an installed Olo needs. `jato cargo test
    /// --release -p olo-release a_real_release -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn a_real_release_unpacks() {
        let Some(given) = std::env::var_os("OLO_RELEASE") else { return };
        let given = PathBuf::from(given);
        let stop = AtomicBool::new(false);
        let source = find(given.to_str()).unwrap();
        let archives = fetch(&source, &[], &stop, &mut |_, _, _, _| {}).unwrap();
        println!("{} archives: {:?}", archives.len(), archives.iter().map(|a| a.file_name().unwrap().to_string_lossy().into_owned()).collect::<Vec<_>>());
        assert!(archives.len() >= 2, "Olo and its wallpapers");
        let scratch = crate::test_dir::new("release-");
        let stage = scratch.path().join("unpack-test");
        let t = std::time::Instant::now();
        let olo = unpack(&archives, &stage, &stop, Box::new(|_, _| {})).unwrap();
        println!("version {}, unpacked in {:.1} s: {} files", version_of(&olo), t.elapsed().as_secs_f64(), count_files(&olo));
        for needed in [
            "bin/olo-session",
            "bin/olo-app-server",
            "bin/olo-browser",
            "bin/olo-otalk",
            "share/olo/LICENSE-Ply3",
            "share/olo/icons/svg/rex.svg",
            "bin/olo-faced",
            "bin/libpam_olo_face.so",
            "bin/pam_olo_keyring.so",
            "share/olo/icons/svg/olo.svg",
            "share/olo/brand",
            "share/olo/fonts",
            "share/olo/ocr/text-detection.onnx",
            "share/olo/face/sface.onnx",
            "share/olo/themes/platinum/icons/recolour.txt",
            "share/olo/wallpapers/pack.txt",
            "share/olo/wallpapers/4k",
            "share/olo/wallpapers/tiles",
            "system/session/olo.desktop",
            "platform-fixes/README.md",
            "platform-fixes/verify",
            "platform-fixes/pipewire/0001-pulse-capture.patch",
            "platform-fixes/pipewire/0002-raop-latency.patch",
            "platform-fixes/passt/0001-splice-close.patch",
            "LICENSE",
        ] {
            assert!(olo.join(needed).exists(), "{needed} is missing");
        }
        for sources in ["share/olo/icons/src", "share/olo/wallpapers/src", "share/olo/icons/reference", "share/olo/icons/16", "share/olo/themes/platinum/icons/16"] {
            assert!(!olo.join(sources).exists(), "{sources} isn't for a release");
        }
        for path in ["bin/otalk", "share/olo/otalk", "bin/olo-browser-package", "bin/olo-browser-engine", "share/olo/Browser/Engine/Current"] {
            assert!(olo.join(path).symlink_metadata().is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound), "{path} isn't for a release");
        }
        if let Some(tool) = std::env::var_os("OLO_BROWSER_PACKAGE") {
            let home = scratch.path().join("home");
            place_files(&olo, &home, &mut |_, _| {}).unwrap();
            assert!(std::process::Command::new(tool).arg("verify-release").arg(home.join(".local")).status().unwrap().success());
        }
    }

    #[test]
    fn setup_and_upgrades_keep_the_standalone_pilot_and_personal_profile() {
        let scratch = crate::test_dir::new("otalk-install-");
        let archive = scratch.path().join("olo");
        let home = scratch.path().join("home");
        let prefix = home.join(".local");
        let bin = prefix.join("bin");
        let profile = prefix.join("share/olo/otalk");
        for dir in [&archive.join("bin"), &archive.join("share/olo"), &bin, &profile] {
            std::fs::create_dir_all(dir).unwrap();
        }
        std::fs::write(archive.join("VERSION"), "2026.12.28-00000001").unwrap();
        std::fs::write(archive.join("bin/olo-otalk"), "first").unwrap();
        std::fs::write(archive.join("share/olo/LICENSE-Ply3"), "notice").unwrap();
        std::fs::write(bin.join("otalk"), "pilot").unwrap();
        std::fs::write(profile.join("draft"), "my changes").unwrap();
        place(&archive, &home, &mut |_, _| {}).unwrap();
        assert_eq!(std::fs::read_to_string(bin.join("olo-otalk")).unwrap(), "first");
        assert_eq!(std::fs::read_to_string(prefix.join("share/olo/LICENSE-Ply3")).unwrap(), "notice");
        std::fs::write(archive.join("bin/olo-otalk"), "second").unwrap();
        assert_eq!(place_prefix(&archive, &prefix, &[], None, &mut |_, _| {}).unwrap(), ["olo-otalk"]);
        assert_eq!(std::fs::read_to_string(bin.join("olo-otalk")).unwrap(), "second");
        assert_eq!(std::fs::read_to_string(bin.join("otalk")).unwrap(), "pilot");
        assert_eq!(std::fs::read_to_string(profile.join("draft")).unwrap(), "my changes");
    }

    /// A server for a test: answers each GET with `answer(path)` (none:
    /// 404), until the test ends. Its address.
    fn serve(answer: impl Fn(&str) -> Option<(String, Vec<u8>)> + Send + 'static) -> String {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let at = format!("http://{}", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let mut stream = stream;
                let mut req = Vec::new();
                let mut buf = [0u8; 4096];
                while !req.windows(4).any(|w| w == b"\r\n\r\n") {
                    match stream.read(&mut buf) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => req.extend_from_slice(&buf[..n]),
                    }
                }
                let line = String::from_utf8_lossy(&req).lines().next().unwrap_or_default().to_owned();
                let path = line.split_whitespace().nth(1).unwrap_or("/").to_owned();
                let (status, kind, body) = match answer(&path) {
                    Some((kind, body)) => ("200 OK", kind, body),
                    None => ("404 Not Found", "text/plain".to_owned(), b"no".to_vec()),
                };
                let head = format!("HTTP/1.1 {status}\r\nContent-Type: {kind}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
                let _ = stream.write_all(head.as_bytes());
                let _ = stream.write_all(&body);
            }
        });
        at
    }

    /// Tar records the stage's copy times unless the packer fixes them.
    /// Compare its bytes here so the suite needs no zstd command. On the
    /// full wallpaper pack, zstd -T0 and -T2 gave identical archives.
    #[test]
    fn wallpaper_bytes_depend_on_the_pictures_and_not_the_copy_times() {
        let scratch = crate::test_dir::new("wallpaper-pack-");
        let dir = scratch.path();
        let folder = dir.join("olo/share/olo/wallpapers");
        std::fs::create_dir_all(&folder).unwrap();
        let picture = folder.join("hill.webp");
        let pack = |text: &str, seconds| {
            std::fs::write(&picture, text).unwrap();
            for path in [&picture, &folder] {
                std::fs::File::open(path).unwrap().set_modified(std::time::UNIX_EPOCH + Duration::from_secs(seconds)).unwrap();
            }
            let result = std::process::Command::new("bash")
                .arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tools/pack-wallpapers.sh"))
                .arg("--tar")
                .arg(dir)
                .current_dir(dir)
                .env("SOURCE_DATE_EPOCH", "1700000000")
                .output()
                .unwrap();
            assert!(result.status.success(), "{}", String::from_utf8_lossy(&result.stderr));
            result.stdout
        };
        let first = pack("hill", 1700000010);
        assert!(first == pack("hill", 1700000020), "copy times changed the archive");
        assert!(first != pack("lake", 1700000010), "a changed picture went unnoticed");
    }

    /// The updater checks the release against the installed prefix. A new
    /// archive name alone must not cost another wallpaper download.
    #[test]
    fn a_release_found_and_installed_as_an_upgrade() {
        let scratch = crate::test_dir::new("release-upgrade-");
        let dir = scratch.path();
        let write = |root: &Path, files: &[(&str, &str)]| {
            for (p, c) in files {
                std::fs::create_dir_all(root.join(p).parent().unwrap()).unwrap();
                std::fs::write(root.join(p), c).unwrap();
            }
        };
        let main = format!("olo-2026.11.17-abcdef12-{}.tar.zst", arch());
        let wallpapers = "olo-wallpapers-2026.11.17-abcdef12.tar.zst".to_owned();
        write(
            &dir.join("src/olo"),
            &[
                ("bin/olo-session", "session, new"),
                ("bin/olo-deskbar", "deskbar, the same"),
                ("bin/olo-op", "op"),
                ("bin/pam_olo_keyring.so", "pam"),
                ("bin/README.txt", "not a program"),
                ("share/olo/icons/32/doctor.png", "icon"),
                ("VERSION", "2026.11.17-abcdef12\n"),
            ],
        );
        write(&dir.join("part/olo"), &[("share/olo/wallpapers/4k/dunes.webp", "dunes")]);
        let pack = |name: &str, from: &Path| {
            let archive = dir.join("dl").join(name);
            std::fs::create_dir_all(archive.parent().unwrap()).unwrap();
            let out = zstd::stream::write::Encoder::new(std::fs::File::create(&archive).unwrap(), 3).unwrap().auto_finish();
            let mut t = tar::Builder::new(out);
            t.append_dir_all("olo", from).unwrap();
            t.finish().unwrap();
            archive
        };
        let (a, w) = (pack(&main, &dir.join("src/olo")), pack(&wallpapers, &dir.join("part/olo")));
        let publish = |part: &Path| {
            let name = part.file_name().unwrap().to_str().unwrap();
            let sums = format!("{}  {main}\n{}  {name}\n", sha512_of(&a).unwrap(), sha512_of(part).unwrap());
            std::fs::write(dir.join("dl").join(format!("{main}.sha512")), sums).unwrap();
        };
        publish(&w);
        // GitHub, as far as the upgrader asks it: the release, its
        // commit, its files. The commit an hour from now: newer than
        // anything installed here.
        let commit = "0123456789abcdef0123456789abcdef01234567";
        let soon = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs() + 3600;
        let (y, m, d, hh, mm, ss) = civil(soon);
        let when = format!("{y:04}-{m:02}-{d:02}T{hh:02}:{mm:02}:{ss:02}Z");
        let served = dir.join("dl");
        let (main_s, sums_name) = (main.clone(), format!("{main}.sha512"));
        let next = "olo-wallpapers-2026.11.18-12345678.tar.zst";
        let gets = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = gets.clone();
        let at = std::sync::Arc::new(std::sync::OnceLock::<String>::new());
        let at_inside = at.clone();
        let api = serve(move |path| {
            let base = at_inside.get().cloned().unwrap_or_default();
            if path == "/releases/latest" {
                let asset = |n: &str| serde_json::json!({ "name": n, "size": std::fs::metadata(served.join(n)).map(|m| m.len()).unwrap_or(0), "browser_download_url": format!("{base}/dl/{n}") });
                let v = serde_json::json!({
                    "tag_name": "v2026.11.17", "name": "Olo 2026.11.17", "target_commitish": commit, "published_at": "2026-11-17T20:13:39Z",
                    "assets": [asset(&main_s), asset(&sums_name), asset(if served.join(next).exists() { next } else { &wallpapers })],
                });
                return Some(("application/json".into(), v.to_string().into_bytes()));
            }
            if path == format!("/commits/{commit}") {
                return Some(("application/json".into(), serde_json::json!({ "commit": { "committer": { "date": when } } }).to_string().into_bytes()));
            }
            let name = path.strip_prefix("/dl/")?;
            if name.starts_with("olo-wallpapers-") {
                counted.fetch_add(1, Ordering::Relaxed);
            }
            Some(("application/octet-stream".into(), std::fs::read(served.join(name)).ok()?))
        });
        at.set(api.clone()).unwrap();
        // Installed: an older Olo, one program Olo no longer has.
        let prefix = dir.join("prefix");
        write(&prefix, &[("bin/olo-session", "session, old"), ("bin/olo-deskbar", "deskbar, the same"), ("bin/olo-smart-tile", "retired"), ("share/olo/icons/32/doctor.png", "old icon")]);
        let r = latest_from(&api).unwrap();
        assert_eq!((r.version.as_str(), r.tag.as_str(), r.title.as_str()), ("2026.11.17-abcdef12", "v2026.11.17", "Olo 2026.11.17"));
        assert_eq!((r.published, r.committed), (parse_time("2026-11-17T20:13:39Z").unwrap(), Some(soon)));
        let installed = installed_in(&prefix);
        assert!(installed.version.is_none() && installed.at.is_some());
        assert!(is_newer(&r, &installed), "made after the programs here were put here");
        let (a_size, w_size) = (std::fs::metadata(&a).unwrap().len(), std::fs::metadata(&w).unwrap().len());
        assert_eq!(r.download_bytes(&installed), a_size + w_size);
        // Setup installed only the main archive. A later full install
        // still needs the pack, including after an older Setup recorded it.
        let bare = dir.join("without-wallpapers");
        place_prefix(&dir.join("src/olo"), &bare, &[], Some(&r), &mut |_, _| {}).unwrap();
        let receipt = bare.join("share/olo/release.sha256");
        assert_eq!(sums_of(&std::fs::read_to_string(&receipt).unwrap()), [(sha512_of(&a).unwrap(), main.as_str())]);
        std::fs::write(&receipt, &r.sums).unwrap();
        assert_eq!(r.download_bytes(&installed_in(&bare)), a_size + w_size);
        // Fetched, unpacked, put in place.
        let stop = AtomicBool::new(false);
        let archives = fetch_into(&r.source, &installed.sums, &dir.join("cache"), &stop, &mut |_, _, _, _| {}).unwrap();
        assert_eq!(archives.len(), 2);
        let olo = unpack(&archives, &dir.join("stage"), &stop, Box::new(|_, _| {})).unwrap();
        let changed = place_prefix(&olo, &prefix, &["olo-smart-tile".to_owned()], Some(&r), &mut |_, _| {}).unwrap();
        assert_eq!(changed, ["olo-op", "olo-session"], "the one the same isn't put again");
        assert_eq!(std::fs::read_to_string(prefix.join("bin/olo-session")).unwrap(), "session, new");
        assert!(!prefix.join("bin/olo-smart-tile").exists() && !prefix.join("bin/README.txt").exists() && !prefix.join("bin/pam_olo_keyring.so").exists());
        assert_eq!(std::fs::read_to_string(prefix.join("lib/olo/pam_olo_keyring.so")).unwrap(), "pam");
        assert_eq!(std::fs::read_to_string(prefix.join("share/olo/icons/32/doctor.png")).unwrap(), "icon");
        assert_eq!(std::fs::read_to_string(prefix.join("share/olo/wallpapers/4k/dunes.webp")).unwrap(), "dunes");
        assert_eq!(std::fs::read_link(prefix.join("bin/op")).unwrap(), Path::new("olo-op"));
        // Recorded: not offered again; the wallpapers not fetched again.
        let now = installed_in(&prefix);
        assert_eq!((now.version.as_deref(), now.committed), (Some("2026.11.17-abcdef12"), Some(soon)));
        assert_eq!(now.sums.len(), 2);
        assert!(!is_newer(&r, &now));
        let fork = Release { repo: "studio/olo".to_owned(), ..r.clone() };
        assert!(is_newer(&fork, &now), "the same tag from another publisher is a different release");
        assert_eq!(r.download_bytes(&now), a_size);
        assert_eq!(gets.load(Ordering::Relaxed), 1);
        // The same pictures under a new name, with no download cache.
        let renamed = dir.join("dl").join(next);
        std::fs::rename(w, &renamed).unwrap();
        publish(&renamed);
        let same = latest_from(&api).unwrap();
        assert_eq!(same.download_bytes(&now), a_size);
        let again = fetch_into(&same.source, &now.sums, &dir.join("empty"), &stop, &mut |_, _, _, _| {}).unwrap();
        assert_eq!(gets.load(Ordering::Relaxed), 1, "unchanged wallpapers were downloaded again");
        assert_eq!(again.len(), 1, "the archive alone");

        // A replacement of the same length must reach the installed folder.
        write(&dir.join("part/olo"), &[("share/olo/wallpapers/4k/dunes.webp", "hills")]);
        publish(&pack(next, &dir.join("part/olo")));
        let updated = latest_from(&api).unwrap();
        assert_eq!(updated.download_bytes(&now), a_size + std::fs::metadata(&renamed).unwrap().len());
        let archives = fetch_into(&updated.source, &now.sums, &dir.join("empty"), &stop, &mut |_, _, _, _| {}).unwrap();
        assert_eq!(gets.load(Ordering::Relaxed), 2, "the changed wallpaper pack needs one download");
        let olo = unpack(&archives, &dir.join("stage"), &stop, Box::new(|_, _| {})).unwrap();
        place_prefix(&olo, &prefix, &[], Some(&updated), &mut |_, _| {}).unwrap();
        assert_eq!(std::fs::read_to_string(prefix.join("share/olo/wallpapers/4k/dunes.webp")).unwrap(), "hills");
        // A release made before what's installed isn't newer.
        let older = Release { version: "2026.11.16-00000000".into(), committed: Some(soon - 7200), ..r.clone() };
        assert!(!is_newer(&older, &now));
        assert!(!is_newer(&Release { committed: Some(1), ..r.clone() }, &Installed { at: Some(1000), ..Default::default() }));
    }

    /// Seconds since the epoch as a date and time (the test's own way
    /// back from `parse_time`).
    fn civil(t: u64) -> (i64, i64, i64, i64, i64, i64) {
        let (days, secs) = ((t / 86400) as i64, (t % 86400) as i64);
        let z = days + 719468;
        let era = z.div_euclid(146097);
        let doe = z - era * 146097;
        let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
        let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
        let mp = (5 * doy + 2) / 153;
        let d = doy - (153 * mp + 2) / 5 + 1;
        let m = if mp < 10 { mp + 3 } else { mp - 9 };
        let y = yoe + era * 400 + if m <= 2 { 1 } else { 0 };
        (y, m, d, secs / 3600, secs % 3600 / 60, secs % 60)
    }

    #[test]
    fn times_as_github_writes_them() {
        assert_eq!(parse_time("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(parse_time("2026-11-17T20:13:39Z"), Some(1_794_946_419));
        assert_eq!(parse_time("2000-02-29T12:00:00Z"), Some(951_825_600));
        assert_eq!(parse_time("2026-11-17"), None);
        assert_eq!(version_in(&format!("olo-2026.11.17-4e8d72a5-{}.tar.zst", arch())), "2026.11.17-4e8d72a5");
    }

    /// An archive as tools/release.sh makes one, unpacked and put in place
    /// in a home folder, twice (a second run over the first).
    #[test]
    fn interrupted_engine_install_leaves_the_old_browser_in_place() {
        let temp = crate::test_dir::new("release-");
        let src = temp.path().join("olo");
        let home = temp.path().join("home");
        let prefix = home.join(".local");
        let engine = "share/olo/Browser/Engine";
        for root in [&src, &prefix] {
            std::fs::create_dir_all(root.join("bin")).unwrap();
            std::fs::create_dir_all(root.join(engine)).unwrap();
        }
        let ui = prefix.join("bin/olo-browser");
        std::fs::write(&ui, "old").unwrap();
        std::fs::write(src.join("bin/olo-browser"), "new").unwrap();
        std::fs::create_dir(src.join(engine).join("Versions")).unwrap();
        std::fs::write(prefix.join(engine).join("Versions"), "cannot create directory").unwrap();
        assert!(place_files(&src, &home, &mut |_, _| {}).is_err());
        assert_eq!(std::fs::read_to_string(&ui).unwrap(), "old");
        assert!(place_prefix(&src, &prefix, &[], None, &mut |_, _| {}).is_err());
        assert_eq!(std::fs::read_to_string(&ui).unwrap(), "old");
    }

    #[test]
    fn unpacked_and_placed() {
        let scratch = crate::test_dir::new("release-");
        let dir = scratch.path();
        let src = dir.join("src/olo");
        for (p, c) in [
            ("bin/olo-session", "s"),
            ("bin/olo-op", "o"),
            ("bin/pam_olo_keyring.so", "p"),
            ("bin/libpam_olo_face.so", "f"),
            ("share/olo/icons/32/doctor.png", "i"),
            ("system/session/olo.desktop", "d"),
            ("VERSION", "2026.11.07-abc\n"),
        ] {
            std::fs::create_dir_all(src.join(p).parent().unwrap()).unwrap();
            std::fs::write(src.join(p), c).unwrap();
        }
        // (Its wallpapers, a part of their own.)
        let part = dir.join("part/olo");
        std::fs::create_dir_all(part.join("share/olo/wallpapers/4k")).unwrap();
        std::fs::write(part.join("share/olo/wallpapers/4k/dunes.webp"), "w").unwrap();
        let pack = |name: &str, from: &Path| {
            let archive = dir.join(name);
            let out = zstd::stream::write::Encoder::new(std::fs::File::create(&archive).unwrap(), 3).unwrap().auto_finish();
            let mut t = tar::Builder::new(out);
            t.append_dir_all("olo", from).unwrap();
            t.finish().unwrap();
            archive
        };
        let (archive, wallpapers) = (pack("olo-test-x86_64.tar.zst", &src), pack("olo-wallpapers-test.tar.zst", &part));
        // Found as a release's files are: the archive given, its parts
        // named by its checksum file, each checked.
        let sum = |p: &Path| sha256_of(p).unwrap();
        std::fs::write(dir.join("olo-test-x86_64.tar.zst.sha256"), format!("{}  olo-test-x86_64.tar.zst\n{}  olo-wallpapers-test.tar.zst\n", sum(&archive), sum(&wallpapers))).unwrap();
        let stop = AtomicBool::new(false);
        let source = find(Some(archive.to_str().unwrap())).unwrap();
        // (Files on disk aren't downloaded: no progress is told.)
        let mut seen: Vec<(usize, usize)> = Vec::new();
        let archives = fetch(&source, &[], &stop, &mut |i, n, _, _| seen.push((i, n))).unwrap();
        assert_eq!(archives, vec![archive.clone(), wallpapers.clone()]);
        let home = dir.join("home");
        assert_eq!(seen, vec![]);
        for _ in 0..2 {
            let last = std::sync::Arc::new(std::sync::Mutex::new((0u64, 0u64)));
            let told = last.clone();
            let olo = unpack(&archives, &dir.join("stage"), &stop, Box::new(move |done, total| *told.lock().unwrap() = (done, total))).unwrap();
            let (done, total) = *last.lock().unwrap();
            assert_eq!(done, total, "all of both archives read");
            assert_eq!(version_of(&olo), "2026.11.07-abc");
            place(&olo, &home, &mut |_, _| {}).unwrap();
        }
        assert_eq!(std::fs::read_to_string(home.join(".local/share/olo/wallpapers/4k/dunes.webp")).unwrap(), "w");
        // A part that isn't what the checksum file says is refused.
        std::fs::write(&wallpapers, "other").unwrap();
        assert!(fetch(&source, &[], &stop, &mut |_, _, _, _| {}).is_err_and(|e| e.contains("olo-wallpapers-test.tar.zst isn't what was published")));
        assert_eq!(std::fs::read_to_string(home.join(".local/bin/olo-session")).unwrap(), "s");
        assert!(!home.join(".local/bin/pam_olo_keyring.so").exists(), "the PAM module isn't a program");
        assert_eq!(std::fs::read_to_string(home.join(".local/bin/libpam_olo_face.so")).unwrap(), "f");
        assert_eq!(std::fs::read_link(home.join(".local/bin/op")).unwrap(), Path::new("olo-op"));
        assert_eq!(installed(&home).as_deref(), Some("2026.11.07-abc"));
        assert!(home.join(".local/share/olo/icons/32/doctor.png").is_file());
    }

    /// The release machine must still be able to use the libraries with the host
    /// toolchain out of reach. A 9p directory read once failed partway through
    /// the suite build, leaving shlex without std or alloc. Exercise the real
    /// transfer, with a tiny toolchain and a folder standing in for the guest.
    #[test]
    fn the_release_machine_gets_a_private_copy_of_the_pinned_toolchain() {
        use std::{fs, process::Command};

        let scratch = crate::test_dir::new("release-rust-");
        let dir = scratch.path();
        let home = dir.join("host tools");
        let tool = home.join("toolchains/nightly");
        let script = |path: PathBuf, body: &str| {
            fs::write(&path, format!("#!/bin/sh\nset -eu\n{body}\n")).unwrap();
            fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
        };
        fs::create_dir_all(tool.join("bin")).unwrap();
        fs::create_dir(tool.join("lib")).unwrap();
        fs::write(home.join("settings.toml"), "").unwrap();
        fs::create_dir(home.join("toolchains/other")).unwrap();
        script(dir.join("rustup"), r#"echo "$RUSTUP_HOME/toolchains/nightly/bin/rustc""#);
        script(
            dir.join("vm"),
            r#"test "$1" = ssh && test "$2" = suite || exit 1
exec sh -c "$3""#,
        );
        script(tool.join("bin/cargo"), "exit 0");
        script(
            tool.join("bin/rustc"),
            r#"root=${0%/bin/rustc}
if [ "$1" = --print ]; then echo "$root"; else cat >/dev/null; test -r "$root/lib/std"; fi"#,
        );
        let stage = |guest: &Path| {
            fs::create_dir(guest).unwrap();
            let output = Command::new(Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tools/dev/release-rust"))
                .arg(dir.join("vm"))
                .arg("suite")
                .env_clear()
                .env("HOME", guest)
                .env("RUSTUP_HOME", &home)
                .env("PATH", format!("{}:/usr/bin:/bin", dir.display()))
                .output()
                .unwrap();
            // Make the private directories removable even on the failure path.
            let dirs = Command::new("find").arg(guest).args(["-type", "d", "-exec", "chmod", "u+w", "{}", "+"]).status().unwrap();
            assert!(dirs.success());
            output
        };
        let incomplete = stage(&dir.join("incomplete"));
        assert!(!incomplete.status.success() && incomplete.stdout.is_empty());
        fs::write(tool.join("lib/std"), "library").unwrap();
        let guest = dir.join("release machine");
        let copied = stage(&guest);
        assert!(copied.status.success(), "{}", String::from_utf8_lossy(&copied.stderr));
        fs::rename(&home, dir.join("unmounted")).unwrap();
        let local = PathBuf::from(String::from_utf8(copied.stdout).unwrap().trim_end());
        assert!(local.starts_with(&guest));
        let pinned = local.join("toolchains/pinned");
        assert_ne!(pinned.join("bin/cargo").metadata().unwrap().permissions().mode() & 0o111, 0);
        let library = pinned.join("lib/std");
        assert_eq!(fs::read_to_string(&library).unwrap(), "library");
        assert!(library.metadata().unwrap().permissions().readonly());
        assert!(!local.join("settings.toml").exists() && !local.join("toolchains/other").exists());
    }

    /// TAG@DIGEST, TAG's pin in tools/image-pins: the image every build and run of it names.
    fn pinned(tag: &str) -> String {
        let pins = std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tools/image-pins")).unwrap();
        pins.lines()
            .filter(|l| !l.trim_start().starts_with('#'))
            .find_map(|l| match l.split_whitespace().collect::<Vec<_>>()[..] {
                [t, digest] if t == tag => Some(format!("{t}@{digest}")),
                _ => None,
            })
            .unwrap_or_else(|| panic!("tools/image-pins has no pin for {tag}"))
    }

    /// How long a script these tests run may take before the test calls it hung. It only
    /// ends a broken test: nothing here waits on time to pass.
    const HANG_GUARD: Duration = Duration::from_secs(60);

    /// A folder of fakes for a script run with it alone on its PATH, and the few real tools
    /// the script needs linked beside them. A fake reaches the test's files beside its own
    /// folder as "${0%/*}/../NAME", quoted, so no path is ever spliced into a script: the
    /// test's folder can have a space or a quote in its name.
    struct Fakes {
        bin: PathBuf,
    }

    impl Fakes {
        fn new(dir: &Path, real: &[&str]) -> Self {
            let bin = dir.join("bin");
            std::fs::create_dir_all(&bin).unwrap();
            for tool in real {
                std::os::unix::fs::symlink(Path::new("/usr/bin").join(tool), bin.join(tool)).unwrap();
            }
            Self { bin }
        }

        fn fake(&self, name: &str, body: &str) {
            let path = self.bin.join(name);
            std::fs::write(&path, format!("#!/bin/sh\nhere=\"${{0%/*}}/..\"\n{body}")).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
    }

    /// `tools/publish-release.sh --choose-only`, with the fakes alone on its PATH and
    /// OLO_RELEASE_TRY_LIMIT `limit` seconds.
    fn choose_only(dir: &Path, fakes: &Fakes, limit: &str) -> std::process::Output {
        let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let t = std::time::Instant::now();
        let mut child = std::process::Command::new("/bin/bash")
            .arg(repo.join("tools/publish-release.sh"))
            .arg("--choose-only")
            .env_clear()
            .env("PATH", &fakes.bin)
            .env("HOME", dir.join("home"))
            .env("OLO_RELEASE_TRY_LIMIT", limit)
            .env("OLO_RELEASE_WORK", dir.join("work"))
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        while child.try_wait().unwrap().is_none() {
            if t.elapsed() > HANG_GUARD {
                let _ = child.kill();
                panic!("the chooser was still waiting after {HANG_GUARD:?}: a try that hangs was waited on");
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        child.wait_with_output().unwrap()
    }

    /// The lines of the file NAME a test's fakes wrote, in its folder.
    fn written(dir: &Path, name: &str) -> Vec<String> {
        std::fs::read_to_string(dir.join(name)).unwrap_or_default().lines().map(str::to_owned).collect()
    }

    /// The release chooses where its containers run by trying each in turn, and one that
    /// hangs is passed over in its time, never waited on: a docker whose daemon never
    /// answers held the release there for good. `--choose-only` says what it chose, a real
    /// run of the release's image (FROM's second word, its tag and digest), and why each
    /// one before it was passed over, and makes nothing. Fakes alone on its PATH: a docker
    /// that answers only as root, a podman that can't map its ids, a `sudo -n` that works;
    /// then one that refuses as sudo does under "no new privileges", whose why is its
    /// first line (its last, all that was said, says only what a container's owner might
    /// change: the lead's run of 2026-12-09).
    #[test]
    fn the_release_chooses_where_its_containers_run_by_trying_each() {
        let scratch = crate::test_dir::new("release-choose-");
        let dir = scratch.path();
        let fakes = Fakes::new(dir, &["dirname", "awk", "timeout", "grep", "tail", "date"]);
        let base = pinned("registry.fedoraproject.org/fedora:44");
        // (Its client answers for itself, as docker's does; anything its daemon answers hangs.)
        fakes.fake(
            "docker",
            r#"[ "$1" = --version ] && { echo 'Docker version 27.3.1'; exit 0; }
echo "docker $*${AS_ROOT:+ (as root)}" >> "$here/said"
[ -n "$AS_ROOT" ] || exec /usr/bin/sleep 1000
[ "$1 $2" = 'image inspect' ] && echo linux/amd64
exit 0
"#,
        );
        fakes.fake(
            "podman",
            r#"echo "podman $*" >> "$here/said"
echo 'Error: cannot set up namespace using "/usr/bin/newuidmap": exit status 1' >&2
exit 125
"#,
        );
        fakes.fake("sudo", "[ \"$1\" = -n ] || { echo 'sudo: a password is required' >&2; exit 1; }\nshift\nAS_ROOT=1 exec \"$@\"\n");
        let out = choose_only(dir, &fakes, "2");
        let (stdout, stderr) = (String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
        assert!(out.status.success(), "--choose-only failed:\n{stdout}{stderr}");
        let lines: Vec<&str> = stdout.lines().collect();
        assert_eq!(
            lines,
            [
                format!("publish-release: docker: passed over: timed out after 2 s pulling and running {base}"),
                "publish-release: podman: passed over: Error: cannot set up namespace using \"/usr/bin/newuidmap\": exit status 1".to_owned(),
                "publish-release: chosen: sudo docker".to_owned(),
            ],
            "{stderr}"
        );
        let tried = written(dir, "said");
        assert!(tried.iter().any(|l| *l == format!("docker run --rm --platform linux/amd64 --pull=never {base} true (as root)")), "the one chosen never ran the image:\n{tried:#?}");
        assert!(!dir.join("work").exists(), "--choose-only made the release's work folder");

        fakes.fake("sudo", "echo 'sudo: The \"no new privileges\" flag is set, which prevents sudo from running as root.' >&2\necho 'sudo: If sudo is running in a container, you may need to adjust the container configuration to disable the flag.' >&2\nexit 1\n");
        let out = choose_only(dir, &fakes, "2");
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            stdout.lines().any(|l| l == "publish-release: sudo docker: passed over: sudo: The \"no new privileges\" flag is set, which prevents sudo from running as root."),
            "sudo's refusal isn't said by its why:\n{stdout}"
        );
    }

    /// An image of another platform is never taken: on 2026-12-17 fedora:44 in this
    /// account's podman store, shared with another project, named an arm64 image, which
    /// ran `true` emulated, and the release's probe chose podman with it. The image's own
    /// metadata is read before anything runs, and the release stops there in a line, no
    /// container started and no other runner tried (one pin names one image to each).
    #[test]
    fn an_image_of_another_platform_stops_the_release_before_it_runs() {
        let scratch = crate::test_dir::new("release-platform-");
        let dir = scratch.path();
        let fakes = Fakes::new(dir, &["dirname", "awk", "timeout", "grep", "tail", "date"]);
        let base = pinned("registry.fedoraproject.org/fedora:44");
        fakes.fake(
            "podman",
            r#"echo "podman $*" >> "$here/said"
[ "$1 $2" = 'image inspect' ] && echo linux/arm64
exit 0
"#,
        );
        let out = choose_only(dir, &fakes, "20");
        let (stdout, stderr) = (String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
        assert!(!out.status.success(), "an arm64 image was taken:\n{stdout}{stderr}");
        assert_eq!(
            stdout.lines().collect::<Vec<_>>(),
            ["publish-release: docker: passed over: not installed".to_owned(), format!("publish-release: podman: {base} is linux/arm64, not linux/amd64: nothing is built on it")],
            "{stderr}"
        );
        let tried = written(dir, "said");
        assert!(tried.iter().any(|l| *l == format!("podman image inspect --format {{{{.Os}}}}/{{{{.Architecture}}}} {base}")), "its metadata wasn't read:\n{tried:#?}");
        assert!(!tried.iter().any(|l| l.starts_with("podman run")), "a container of the arm64 image was run:\n{tried:#?}");
    }

    /// A runner's try (find the image, pull it, read its platform, run it) has one time
    /// limit for all its steps, OLO_RELEASE_TRY_LIMIT: given one each, a slow registry held
    /// the release several times as long. The clock is the test's own, a fake `date` read
    /// from a file, and every podman step takes 4 s of it; a fake `timeout` writes down the
    /// time each step is allowed, and the program, and says 124, as `timeout` does, for a
    /// step that took longer. With 10 s: 10 for finding it, 6 left for the pull, 2 for reading it, which
    /// takes 4, and the runner is passed over with nothing run.
    #[test]
    fn a_runners_try_has_one_time_limit_for_all_its_steps() {
        let scratch = crate::test_dir::new("release-try-limit-");
        let dir = scratch.path();
        let fakes = Fakes::new(dir, &["dirname", "awk", "grep", "tail", "cat"]);
        let base = pinned("registry.fedoraproject.org/fedora:44");
        std::fs::write(dir.join("clock"), "1000\n").unwrap();
        fakes.fake("date", "[ \"$1\" = +%s ] && exec cat \"$here/clock\"\nexec /usr/bin/date \"$@\"\n");
        fakes.fake(
            "timeout",
            r#"[ "$1" = -k ] && shift 2
left=$1
shift
echo "$left $1" >> "$here/allowed"
start=$(cat "$here/clock")
out=$("$@")
rc=$?
[ $(( $(cat "$here/clock") - start )) -le "$left" ] || exit 124
[ -z "$out" ] || printf '%s\n' "$out"
exit $rc
"#,
        );
        fakes.fake(
            "podman",
            r#"echo "podman $*" >> "$here/said"
echo $(( $(cat "$here/clock") + 4 )) > "$here/clock"
case "$1 $2" in
'image inspect') [ -e "$here/pulled" ] && echo linux/amd64 && exit 0; exit 125 ;;
'pull --platform') : > "$here/pulled" ;;
esac
exit 0
"#,
        );
        let out = choose_only(dir, &fakes, "10");
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(stdout.lines().any(|l| l == format!("publish-release: podman: passed over: timed out after 10 s pulling and running {base}")), "podman wasn't passed over in its one limit:\n{stdout}");
        // (Each allowance with the program it was for: `armada-vm road`, tried after podman, has
        // a limit of its own.)
        let podman: Vec<String> = written(dir, "allowed").into_iter().filter(|l| l.ends_with(" podman")).collect();
        assert_eq!(podman, ["10 podman", "6 podman", "2 podman"], "each step wasn't given what was left of the one limit");
        let steps: Vec<String> = written(dir, "said").into_iter().filter(|l| !l.starts_with("podman info")).collect();
        assert_eq!(
            steps,
            [
                format!("podman image inspect --format {{{{.Os}}}}/{{{{.Architecture}}}} {base}"),
                format!("podman pull --platform linux/amd64 {base}"),
                format!("podman image inspect --format {{{{.Os}}}}/{{{{.Architecture}}}} {base}")
            ],
            "the try's steps weren't these three, with nothing run"
        );
    }

    /// The release's containers run the image its build made, taken by the id that build
    /// printed and checked for linux/amd64 (tools/release-image/platform.sh, which the
    /// release and its machine source): its name is every build's on the computer, and
    /// another build can point it at another image between this build and its run. Only a
    /// full id is taken (64 hex digits, after "sha256:" where docker writes one): a name, a
    /// shortened id and nothing at all are refused before anything is looked up. The
    /// platform is read from what the inspect wrote on stdout, when it succeeded: a warning
    /// on stderr spoils nothing, and a failed inspect is never read as a platform.
    #[test]
    fn a_build_is_taken_by_the_id_it_printed_and_its_platform() {
        let scratch = crate::test_dir::new("release-build-id-");
        let dir = scratch.path();
        let fakes = Fakes::new(dir, &["awk", "cat"]);
        let ours = "a".repeat(64);
        // (The build prints what the test says, and another build points the name elsewhere at
        // once; the inspect warns on stderr, then says the test's platform, with its exit.)
        fakes.fake(
            "podman",
            r#"echo "podman $*" >> "$here/said"
case "$1 $2" in
'build -q') cat "$here/build-says"; echo bbbb > "$here/named" ;;
'image inspect') echo 'WARNING: image platform (linux/arm64/v8) does not match the expected platform' >&2; cat "$here/platform"; exit "$(cat "$here/inspect-exit")" ;;
esac
exit 0
"#,
        );
        let platform_sh = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tools/release-image/platform.sh");
        let build = |says: &str, platform: &str, inspect_exit: u8| {
            std::fs::write(dir.join("build-says"), says).unwrap();
            std::fs::write(dir.join("platform"), platform).unwrap();
            std::fs::write(dir.join("inspect-exit"), inspect_exit.to_string()).unwrap();
            let _ = std::fs::remove_file(dir.join("said"));
            let out = std::process::Command::new("/bin/sh")
                .args(["-c", ". \"$0\" && image_build podman --build-arg UID=1 -t olo-fedora44-build ctx"])
                .arg(&platform_sh)
                .env_clear()
                .env("PATH", &fakes.bin)
                .output()
                .unwrap();
            (out.status.code(), String::from_utf8_lossy(&out.stdout).trim().to_owned(), String::from_utf8_lossy(&out.stderr).trim().to_owned(), written(dir, "said"))
        };
        let inspect = |id: &str| format!("podman image inspect --format {{{{.Os}}}}/{{{{.Architecture}}}} {id}");
        let built = "podman build -q --platform linux/amd64 --build-arg UID=1 -t olo-fedora44-build ctx".to_owned();

        let (code, stdout, stderr, tried) = build(&format!("{ours}\n"), "linux/amd64\n", 0);
        assert_eq!((code, stdout.as_str()), (Some(0), ours.as_str()), "{stderr}");
        assert_eq!(tried, [built.clone(), inspect(&ours)], "the build's own id wasn't the one checked");
        let docker_id = format!("sha256:{ours}");
        let (code, stdout, stderr, _) = build(&format!("{docker_id}\n"), "linux/amd64\n", 0);
        assert_eq!((code, stdout.as_str()), (Some(0), docker_id.as_str()), "docker's form of an id wasn't taken: {stderr}");

        let (code, stdout, stderr, _) = build(&format!("{ours}\n"), "linux/arm64\n", 0);
        assert_eq!((code, stdout.as_str(), stderr.as_str()), (Some(3), "", format!("{ours} is linux/arm64, not linux/amd64").as_str()));
        let (code, _, stderr, _) = build(&format!("{ours}\n"), "linux/amd64\n", 125);
        assert_eq!((code, stderr.as_str()), (Some(1), format!("the platform of {ours} couldn't be read from its metadata").as_str()), "a failed inspect was read as a platform");

        let short = format!("{}\n", &ours[..63]);
        for says in ["", "olo-fedora44-build\n", "sha256:abcde\n", short.as_str()] {
            let (code, _, stderr, tried) = build(says, "linux/amd64\n", 0);
            assert_eq!((code, stderr.as_str()), (Some(1), format!("the build printed no image id: {}", if says.is_empty() { "nothing" } else { says.trim() }).as_str()), "{says:?} was taken as an id");
            assert_eq!(tried, std::slice::from_ref(&built), "{says:?} was looked up");
        }
    }

    /// Every image the release and its checks build on is named by its digest from
    /// tools/image-pins, its tag then `@` and the digest, as FROM's second word: what
    /// publish-release.sh reads as the image it probes. A FROM at a bare tag took an arm64
    /// fedora:44 from a store shared with another project, and a digest moved in one place
    /// and not the other builds on another image than the one pinned. The pins the code
    /// asks for by tag (step 5's Fedoras, the host tests' Alpine) are there too.
    #[test]
    fn every_base_image_is_pinned() {
        let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let pins = std::fs::read_to_string(repo.join("tools/image-pins")).unwrap();
        let pinned: Vec<String> = pins
            .lines()
            .filter(|l| !l.trim().is_empty() && !l.trim_start().starts_with('#'))
            .map(|l| match l.split_whitespace().collect::<Vec<_>>()[..] {
                [tag, digest] if digest.strip_prefix("sha256:").is_some_and(|h| h.len() == 64 && h.bytes().all(|b| b.is_ascii_hexdigit())) => format!("{tag}@{digest}"),
                _ => panic!("tools/image-pins: a pin is a tag and its sha256 digest, not {l:?}"),
            })
            .collect();
        for file in ["tools/release-image/Dockerfile", "tools/dev/armada-host/Containerfile", "tools/dev/armada-host/Containerfile.debian", "tools/dev/armada-host/Containerfile.vm-runner"] {
            let text = std::fs::read_to_string(repo.join(file)).unwrap();
            let from: Vec<&str> = text.lines().filter_map(|l| l.strip_prefix("FROM ")).collect();
            assert!(!from.is_empty(), "{file} has no FROM");
            for image in from {
                assert!(pinned.iter().any(|p| p == image.trim()), "{file}: FROM {image} is no pin of tools/image-pins:\n{}", pinned.join("\n"));
            }
        }
        for tag in ["registry.fedoraproject.org/fedora:44", "registry.fedoraproject.org/fedora:45", "docker.io/library/alpine:latest"] {
            assert!(pinned.iter().any(|p| p.starts_with(&format!("{tag}@"))), "tools/image-pins has no pin for {tag}, which the release or a host test asks for by its tag");
        }
    }

    /// armada-vm's podman road runs its machines in a runner image it builds once and
    /// keeps, which can be of another platform (an arm64 Fedora, from a store shared with
    /// another project, under the name it is built from) and would run QEMU emulated. One
    /// kept of another platform stops `up` in a line before anything is run, built or
    /// fetched. One built now is taken by the id its build printed: a build that prints
    /// only the tag, which another build may have pointed at another image meanwhile, is
    /// refused, and the tag isn't looked up again.
    #[test]
    fn a_kept_vm_runner_of_another_platform_starts_no_machine() {
        if Path::new("/usr/libexec/qemu-kvm").exists() {
            eprintln!("not tried: /usr/libexec/qemu-kvm is here, so armada-vm takes its direct road");
            return;
        }
        let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let scratch = crate::test_dir::new("vm-runner-platform-");
        let dir = scratch.path();
        let fakes = Fakes::new(dir, &["ssh-keygen", "cat"]);
        // (What the runner's tag names, where it names one; a build prints what the test
        // says, and the tag then names another image, of linux/amd64.)
        fakes.fake(
            "podman",
            r#"echo "podman $*" >> "$here/said"
case "$1 $2" in
'container exists') exit 1 ;;
'image inspect') [ -e "$here/tag-names" ] || exit 125; cat "$here/tag-names" ;;
'build --http-proxy=false') cat "$here/build-says"; echo "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb linux/amd64" > "$here/tag-names" ;;
esac
exit 0
"#,
        );
        fakes.fake("curl", "echo \"curl $*\" >> \"$here/said\"\nexit 22\n");
        let file = std::fs::read(repo.join("tools/dev/armada-host/Containerfile.vm-runner")).unwrap();
        let hash: String = sha2::Sha256::digest(&file).iter().map(|b| format!("{b:02x}")).collect();
        let tag = format!("olo-vm-runner:{}", &hash[..16]);
        let up = |name: &str| {
            let _ = std::fs::remove_file(dir.join("said"));
            let out = std::process::Command::new(repo.join("tools/dev/armada-vm"))
                .args(["up", name, "--image", "fedora44", "--ssh-port", "40001", "--quic-port", "40002"])
                .env_clear()
                .env("PATH", &fakes.bin)
                .env("HOME", dir.join("home"))
                .env("OLO_ARMADA_VM_ROOT", dir.join("vm"))
                .output()
                .unwrap();
            (out.status.success(), String::from_utf8_lossy(&out.stderr).trim().to_owned(), written(dir, "said"))
        };
        let ran = |tried: &[String]| tried.iter().any(|l| l.starts_with("podman run") || l.starts_with("curl"));

        std::fs::write(dir.join("tag-names"), format!("{} linux/arm64\n", "c".repeat(64))).unwrap();
        let (ok, stderr, tried) = up("t1");
        assert!(!ok, "a machine was started on an arm64 runner:\n{stderr}");
        assert_eq!(stderr, format!("armada-vm: {tag} is linux/arm64, not linux/amd64: no machine is started on it"));
        assert!(!ran(&tried) && !tried.iter().any(|l| l.starts_with("podman build")), "something of the arm64 runner was run, or built, or fetched:\n{tried:#?}");

        std::fs::remove_file(dir.join("tag-names")).unwrap();
        std::fs::write(dir.join("build-says"), format!("{tag}\n")).unwrap();
        let (ok, stderr, tried) = up("t2");
        assert!(!ok, "a machine was started on what the runner's tag named after its build:\n{stderr}");
        assert_eq!(stderr, format!("armada-vm: the build of {tag} printed no image id podman knows: {tag}"));
        assert!(!ran(&tried), "a machine was started:\n{tried:#?}");
        assert_eq!(tried.iter().filter(|l| l.starts_with("podman image inspect")).count(), 1, "the tag was looked up again after the build:\n{tried:#?}");
    }

    /// A run takes its work folder alone, for as long as it lasts: a second run started
    /// meanwhile stops before it writes anything there, and says why. Two runs in one folder
    /// shared one checkout, one log and one copy of the image's inputs, and a dry run from
    /// another worktree could replace what a release had checked before it built. Once the
    /// first lets go, the next run takes the folder. A run copies the image's inputs to a
    /// folder of its own and removes only that: a work folder a person names can hold an
    /// `image` or `image-commit` of theirs, which a run removed. (The test holds the lock
    /// itself, and the run that gets it stops at the runner probe, on a podman whose image
    /// is arm64.)
    #[test]
    fn a_run_takes_its_work_folder_alone_and_removes_only_what_it_made() {
        fn listing(at: &Path) -> Vec<(PathBuf, u64, std::time::SystemTime)> {
            let (mut all, mut todo) = (Vec::new(), vec![at.to_path_buf()]);
            while let Some(folder) = todo.pop() {
                for entry in std::fs::read_dir(&folder).unwrap() {
                    let (path, meta) = entry.map(|e| (e.path(), e.metadata().unwrap())).unwrap();
                    if meta.is_dir() {
                        todo.push(path.clone());
                    }
                    all.push((path, meta.len(), meta.modified().unwrap()));
                }
            }
            all.sort();
            all
        }
        fn copy_folder(from: &Path, to: &Path) {
            std::fs::create_dir_all(to).unwrap();
            for entry in std::fs::read_dir(from).unwrap() {
                let entry = entry.unwrap();
                if entry.file_type().unwrap().is_dir() {
                    copy_folder(&entry.path(), &to.join(entry.file_name()));
                } else {
                    std::fs::copy(entry.path(), to.join(entry.file_name())).unwrap();
                }
            }
        }
        let checkout = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let scratch = crate::test_dir::new("release-work-");
        let dir = scratch.path();
        // (The release's tools copied apart from the checkout, with stand-ins for its
        // freshness report and armada-vm, and the fakes alone on its PATH with links to the
        // few real tools the run needs: whatever a broken run does, it reaches no registry,
        // no remote and no file of the checkout's. Where the fakes can't run, as on a noexec
        // file system, the run stops at the first of them, with no real git, docker or
        // podman behind them to find.)
        let repo = dir.join("repo");
        copy_folder(&checkout.join("tools/release-image"), &repo.join("tools/release-image"));
        for file in ["tools/publish-release.sh", "tools/image-pins", "tools/release-notes-check", "tools/readme-changelog.py"] {
            std::fs::copy(checkout.join(file), repo.join(file)).unwrap();
        }
        std::fs::create_dir_all(repo.join("tools/dev")).unwrap();
        std::fs::write(repo.join("tools/dev/image-pins"), "import sys\nsys.exit(0)\n").unwrap();
        std::fs::write(repo.join("tools/dev/armada-vm"), "import sys\nsys.exit('armada-vm: a stand-in, which starts nothing')\n").unwrap();
        std::fs::write(
            repo.join("README.md"),
            "# Olo\n\nA desktop.\n\n<!-- visual-changelog:start -->\n<!-- release:start {\"tag\": \"v2026.12.01\", \"date\": \"2026-12-01\", \"title\": \"A first release\"} -->\n### `v2026.12.01` (2026-12-01)\n\nThis release adds a first window.\n<!-- release:end v2026.12.01 -->\n<!-- visual-changelog:end -->\n",
        )
        .unwrap();
        std::fs::write(dir.join("notes.md"), "A check of the work folder's lock.\n\n## Fixes\n\n- Nothing is published.\n").unwrap();
        let fakes = Fakes::new(dir, &["realpath", "dirname", "awk", "stat", "id", "flock", "mkdir", "date", "mktemp", "cp", "tee", "grep", "tail", "timeout", "rm"]);
        fakes.fake("git", "[ \"$1\" = rev-parse ] && { echo \"$here/repo/.git\"; exit 0; }\necho 'git: a stand-in' >&2\nexit 1\n");
        fakes.fake("docker", "echo 'Cannot connect to the Docker daemon' >&2\nexit 1\n");
        fakes.fake("sudo", "echo 'sudo: a password is required' >&2\nexit 1\n");
        fakes.fake("podman", "[ \"$1 $2\" = 'image inspect' ] && { echo linux/arm64; exit 0; }\necho 'podman: a stand-in, which runs nothing' >&2\nexit 125\n");
        // (Made by join_paths, which keeps the folder's bytes and refuses a name with a colon,
        // which would split the folder into two entries of PATH, neither of them the fakes.)
        let path = std::env::join_paths([fakes.bin.as_path()]).unwrap_or_else(|e| panic!("{} can't be the one entry of PATH, so the run couldn't find its fakes: {e}", fakes.bin.display()));
        let work = dir.join("work");
        std::fs::DirBuilder::new().mode(0o700).create(&work).unwrap();
        for theirs in ["image", "image-commit"] {
            std::fs::create_dir(work.join(theirs)).unwrap();
            std::fs::write(work.join(theirs).join("keep"), "a person's file\n").unwrap();
        }
        std::fs::write(work.join("publish.log"), "the last run's log\n").unwrap();
        // (Its words to files, not pipes, and the run in a process group of its own, ended
        // whole past HANG_GUARD: a flock that waited would hold a pipe open under it.)
        let run = |name: &str| {
            use std::os::unix::process::CommandExt as _;
            let said = dir.join(format!("{name}.said"));
            let to = std::fs::File::create(&said).unwrap();
            let mut child = std::process::Command::new("/bin/bash")
                .arg(repo.join("tools/publish-release.sh"))
                .arg(dir.join("notes.md"))
                .arg("--dry-run")
                .env_clear()
                .env("PATH", &path)
                .env("HOME", dir.join("home"))
                .env("CARGO_HOME", dir.join("cargo"))
                .env("OLO_RELEASE_WORK", &work)
                .env("OLO_RELEASE_TRY_LIMIT", "20")
                .stdin(std::process::Stdio::null())
                .stdout(to.try_clone().unwrap())
                .stderr(to)
                .process_group(0)
                .spawn()
                .unwrap();
            let t = std::time::Instant::now();
            let status = loop {
                if let Some(status) = child.try_wait().unwrap() {
                    break status;
                }
                if t.elapsed() > HANG_GUARD {
                    let _ = rustix::process::kill_process_group(rustix::process::Pid::from_child(&child), rustix::process::Signal::KILL);
                    let _ = child.wait();
                    panic!("the {name} run was still going after {HANG_GUARD:?}: it waited for the lock:\n{}", std::fs::read_to_string(&said).unwrap_or_default());
                }
                std::thread::sleep(Duration::from_millis(50));
            };
            (status.code(), std::fs::read_to_string(&said).unwrap())
        };

        let held = std::fs::File::create(work.join("run.lock")).unwrap();
        held.lock().unwrap();
        let before = listing(&work);
        let (code, said) = run("refused");
        assert_eq!(code, Some(1), "{said}");
        let busy = format!("publish-release: another run is using {}: wait for it to end, or give this run a work folder of its own with OLO_RELEASE_WORK", work.display());
        assert!(said.lines().any(|l| l == busy), "{said}");
        assert_eq!(listing(&work), before, "a run wrote in a work folder another run holds:\n{said}");
        drop(held);

        let (code, said) = run("next");
        let base = pinned("registry.fedoraproject.org/fedora:44");
        assert_eq!(code, Some(1), "{said}");
        assert!(said.contains(&format!("failed: podman: {base} is linux/arm64, not linux/amd64: nothing is built on it")), "the next run didn't take the folder once it was let go:\n{said}");
        for theirs in ["image", "image-commit"] {
            assert_eq!(std::fs::read_to_string(work.join(theirs).join("keep")).ok().as_deref(), Some("a person's file\n"), "{theirs}/keep was removed:\n{said}");
        }
        let left: Vec<String> = std::fs::read_dir(&work).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).filter(|n| n.starts_with("image.")).collect();
        assert!(left.is_empty(), "the run's own folder was left behind: {left:?}");
    }

    /// The release's machine is given Olo's own limits (request 84), which
    /// tools/publish-release.sh, a shell, can't read from olo-crash: it
    /// writes them as numbers, each named by its constant, and each must be
    /// the constant's (a limit changed in one and not the other would give
    /// the release's tests other limits than every Olo computer has).
    #[test]
    fn the_release_machines_limits_are_olo_crashs() {
        let named = |file: &str, constant: &str| -> u64 {
            let script = std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("../..").join(file)).unwrap();
            let mark = format!("  # olo_crash::{constant}");
            let line = script
                .lines()
                .find(|l| l.ends_with(&mark))
                .unwrap_or_else(|| panic!("{file} names no olo_crash::{constant}"));
            let (_, value) = line.strip_suffix(&mark).and_then(|l| l.split_once('=')).unwrap();
            value.trim().parse().unwrap_or_else(|_| panic!("{file}: {line}: not a number"))
        };
        assert_eq!(named("tools/publish-release.sh", "OPEN_FILES_LIMIT"), olo_crash::OPEN_FILES_LIMIT);
        assert_eq!(named("tools/publish-release.sh", "INOTIFY_MOST"), olo_crash::INOTIFY_MOST);
        assert_eq!(named("tools/publish-release.sh", "INOTIFY_QUEUED"), olo_crash::INOTIFY_QUEUED);
        assert_eq!(named("tools/publish-release.sh", "FILE_MAX_MOST"), olo_crash::FILE_MAX_MOST);
        // (And the suite's runner's, which its tests start with.)
        assert_eq!(named("tools/dev/test-budget", "OPEN_FILES_LIMIT"), olo_crash::OPEN_FILES_LIMIT);
    }

    /// A suite's output as `tools/dev/test-budget --read` judges it: each failed test
    /// named with the program it ran in, never lost to a passing test of the same name
    /// in another program, whichever ran first (a release's one failed test was lost
    /// so in four tries, 2026-12-10); a doc test's name with spaces counted and named;
    /// a program said to have failed with none of its tests named, named itself; a
    /// doctest failure taken as the doc tests it follows, whose crate's name isn't its
    /// package's. The programs and paths are made up.
    #[test]
    fn the_suites_verdict_names_every_failed_test_with_its_program() {
        let fern = "     Running unittests src/lib.rs (target/debug/deps/fern_tools-0123456789abcdef)\n\nrunning 2 tests\n\
            test tests::the_same_name ... FAILED <0.010s>\ntest tests::another ... ok <0.001s>\n\nfailures:\n\n\
            ---- tests::the_same_name stdout ----\nmade up\n\nfailures:\n    tests::the_same_name\n\n\
            test result: FAILED. 1 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s\n\n\
            error: test failed (/srv/made-up/target/debug/deps/fern_tools-0123456789abcdef)\n";
        let moss = "     Running unittests src/lib.rs (target/debug/deps/moss_tools-fedcba9876543210)\n\nrunning 1 test\n\
            test tests::the_same_name ... ok <0.002s>\n\n\
            test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s\n\n";
        let crashed = "     Running tests/sky.rs (target/debug/deps/sky-1111111111111111)\n\nrunning 1 test\n\
            error: test failed (/srv/made-up/target/debug/deps/sky-1111111111111111)\n";
        let doc = "   Doc-tests fernlib\n\nrunning 1 test\ntest src/lib.rs - Fern::new (line 3) ... FAILED <0.100s>\n\n\
            test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.10s\n\n\
            error: doctest failed, to rerun pass `-p fern-tools --doc`\n";
        let scratch = crate::test_dir::new("release-verdict-");
        let dir = scratch.path();
        let judged = |name: &str, output: String| -> (Option<i32>, String) {
            let file = dir.join(name);
            std::fs::write(&file, &output).unwrap();
            let ran = std::process::Command::new(Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tools/dev/test-budget"))
                .arg("--read")
                .arg(&file)
                .output()
                .unwrap();
            assert_eq!(std::fs::read_to_string(&file).unwrap(), output, "--read left {name} as it was");
            (ran.status.code(), String::from_utf8_lossy(&ran.stdout).into_owned())
        };
        let failed = "tests::the_same_name, in fern_tools (unittests src/lib.rs)";
        for (name, output) in [("failed-first", format!("{fern}{moss}")), ("passed-first", format!("{moss}{fern}"))] {
            let (code, said) = judged(name, output);
            assert_eq!(code, Some(1), "{name}: {said}");
            assert!(said.contains("3 tests in"), "{name}: every test counted: {said}");
            assert!(said.contains(&format!("failed (1):\n  {failed}\n")), "{name}: {said}");
            assert!(said.contains(&format!("1 failing ({failed})")), "{name}: the verdict names it: {said}");
            assert!(!said.contains("in moss_tools"), "{name}: {said}");
        }
        let (code, said) = judged("crashed", format!("{moss}{crashed}"));
        assert_eq!(code, Some(1), "{said}");
        assert!(said.contains("sky (tests/sky.rs) failed with none of its tests named failing"), "{said}");
        let (code, said) = judged("doc", format!("{moss}{doc}"));
        assert_eq!(code, Some(1), "{said}");
        assert!(said.contains("2 tests in"), "{said}");
        assert!(said.contains("src/lib.rs - Fern::new (line 3), in doc tests of fernlib"), "{said}");
        assert!(!said.contains("none of its tests"), "the package's name in Cargo's line is the doc tests' it follows: {said}");
        let (code, said) = judged("green", moss.to_string());
        assert_eq!(code, Some(0), "{said}");
        assert!(said.contains("no test or program in it is named failing"), "{said}");
    }

    #[test]
    fn release_summary_reading_and_sanitization() {
        // None / whitespace / headings only / bullet list only / setext heading.
        assert_eq!(summary_of(""), None);
        assert_eq!(summary_of("   \n\n  "), None);
        assert_eq!(summary_of("## What's new\n- Faster rendering\n\n## What's fixed\n- Deskbar\n"), None);
        assert_eq!(summary_of("- Bullet without heading\n- Another\n"), None);
        assert_eq!(summary_of("What's new\n----------\n- Item\n"), None);

        // One sentence and three sentences before the first heading.
        let one = "Software Update shows concise release notes before you install.\n\n## What's new\n- Notes\n";
        assert_eq!(summary_of(one).as_deref(), Some("Software Update shows concise release notes before you install."));
        let three = "Olo v2026.12.10 improves rendering at 1.5× scale in about.rs and e.g. Deskbar.\n\
            Clicking the tray icon opens Software Update without starting an install.\n\
            You can now follow github.com forks directly!\n\n\
            ## What's new\n- Details\n";
        assert_eq!(
            summary_of(three).as_deref(),
            Some("Olo v2026.12.10 improves rendering at 1.5× scale in about.rs and e.g. Deskbar. Clicking the tray icon opens Software Update without starting an install. You can now follow github.com forks directly!")
        );

        // Every hidden format (Cf), control (Cc), tag, and Unicode line/paragraph separator kind.
        assert_eq!(sanitize_text("a\u{200B}b\u{200C}c\u{200D}d", 100), "abcd", "zero-width space and joiners");
        assert_eq!(sanitize_text("a\u{2060}b\u{2061}c\u{2062}d\u{2063}e\u{2064}f", 100), "abcdef", "word joiner and invisible operators");
        assert_eq!(sanitize_text("soft\u{00AD}hyphen", 100), "softhyphen", "soft hyphen");
        assert_eq!(sanitize_text("tag\u{E0001}\u{E0041}\u{E007F}end", 100), "tagend", "Unicode tag characters");
        assert_eq!(sanitize_text("bi\u{061C}\u{200E}\u{200F}\u{202A}\u{202B}\u{202C}\u{202D}\u{202E}\u{2066}\u{2067}\u{2068}\u{2069}\u{FEFF}di", 100), "bidi", "bidi controls and BOM");
        assert_eq!(sanitize_text("cc\x00\x07\x1B\x7F\u{0085}\u{009B}end", 100), "ccend", "C0 and C1 controls");
        assert_eq!(sanitize_text("line\u{2028}sep\u{2029}para", 100), "line sep para", "U+2028 and U+2029 become spaces");
        assert_eq!(summary_of("\u{200B}\u{E0041}\u{00AD}\u{202E}\n## Heading\n"), None, "hidden-only preamble becomes None");

        // Long text cut cleanly with an ellipsis.
        let long_body = format!("{} end.", "word ".repeat(150));
        let cut = summary_of(&long_body).unwrap();
        assert!(cut.chars().count() <= SUMMARY_MAX_CHARS, "got {} chars", cut.chars().count());
        assert!(cut.ends_with('…'), "expected ellipsis: {cut}");
    }

    #[test]
    fn release_notes_check_validates_summary_and_rejects_bad_notes() {
        let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let checker = repo.join("tools/release-notes-check");
        let scratch = crate::test_dir::new("notes-check-");
        let dir = scratch.path();

        let run = |name: &str, contents: &str| {
            let file = dir.join(name);
            std::fs::write(&file, contents).unwrap();
            std::process::Command::new("/usr/bin/python3").arg("-I").arg(&checker).arg(&file).output().unwrap()
        };

        for (name, body) in [
            ("one.md", "Software Update now shows release notes before you install.\n\n## What's new\n- Notes\n"),
            (
                "three.md",
                "Olo v2026.12.10 fixes 1.5× scaling in about.rs and e.g. Deskbar. Clicking the tray icon opens Software Update. Users can follow github.com forks!\n\n## What's new\n- Notes\n",
            ),
        ] {
            let out = run(name, body);
            assert!(out.status.success(), "{name} should pass, got stderr: {}", String::from_utf8_lossy(&out.stderr));
        }

        for (name, body, needle) in [
            ("empty.md", "", "1-3 sentence summary"),
            ("headings-atx.md", "## What's new\n- Thing\n\n## Files\n- olo-VERSION-x86_64.tar.zst\n", "1-3 sentence summary"),
            ("headings-setext.md", "What's new\n----------\n- Thing\n", "1-3 sentence summary"),
            ("four.md", "First sentence. Second sentence. Third sentence. Fourth sentence.\n\n## What's new\n- Thing\n", "4 sentences"),
            ("hidden-zwsp.md", "Clean\u{200B} summary.\n\n## What's new\n- Thing\n", "hidden format or control character U+200B"),
            ("hidden-tag.md", "Clean summary.\u{E0041}\n\n## What's new\n- Thing\n", "hidden format or control character U+E0041"),
            ("hidden-bidi.md", "Clean \u{202E}summary.\n\n## What's new\n- Thing\n", "hidden format or control character U+202E"),
            ("hidden-soft-hyphen.md", "Clean\u{00AD} summary.\n\n## What's new\n- Thing\n", "hidden format or control character U+00AD"),
            ("hidden-cc.md", "Clean\x07 summary.\n\n## What's new\n- Thing\n", "hidden format or control character U+0007"),
        ] {
            let out = run(name, body);
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert!(!out.status.success(), "{name} should have been refused");
            assert!(stderr.contains(needle), "{name}: expected {needle:?} in stderr, got: {stderr}");
        }
    }

    #[test]
    fn other_releases_and_source_checks_require_a_downloadable_checksum() {
        let base = serve(|path| {
            let name = format!("olo-1-{}.tar.zst", arch());
            let asset = |n: &str| serde_json::json!({"name": n, "browser_download_url": format!("https://github.com/dana/olo/releases/download/v1/{n}")});
            let archive = asset(&name);
            let sha256 = asset(&format!("{name}.sha256"));
            let sha512 = asset(&format!("{name}.sha512"));
            let incomplete = serde_json::json!({"tag_name": "partial", "assets": [archive, asset("olo-installer.sha256")]});
            let releases = match path {
                "/mixed/releases?per_page=30" => serde_json::json!([
                    incomplete,
                    {"tag_name": "no-url", "assets": [archive, sha256, {"name": format!("{name}.sha512")}]},
                    {"tag_name": "no-archive-url", "assets": [{"name": name}, sha512]},
                    {"tag_name": "old", "assets": [archive, sha256]},
                    {"tag_name": "new", "assets": [archive, sha512]}
                ]),
                "/partial/releases?per_page=30" => serde_json::json!([incomplete]),
                _ => return None,
            };
            Some(("application/json".into(), releases.to_string().into_bytes()))
        });
        let listed = list_from(&format!("{base}/mixed")).unwrap();
        assert_eq!(listed.iter().map(|r| r.tag.as_str()).collect::<Vec<_>>(), ["old", "new"]);
        assert_eq!(probe_from(&format!("{base}/partial")), Err(ProbeError::NoneForArch(arch())));
    }

    #[test]
    fn fork_repo_parsing_probing_sanitization_and_host_checks() {
        assert_eq!(parse_repo("https://github.com/dana/olo.git").as_deref(), Ok("dana/olo"));
        assert!(parse_repo("https://gitlab.com/dana/olo").is_err());

        assert!(is_github_download_url("https://github.com/dana/olo/releases/download/v1/olo.tar.zst"));
        assert!(is_github_download_url("https://objects.githubusercontent.com/bucket/olo.tar.zst"));
        assert!(!is_github_download_url("http://github.com/dana/olo/releases/download/v1/olo.tar.zst"));
        assert!(!is_github_download_url("https://evil.example/olo.tar.zst"));
        assert!(!is_github_download_url("https://github.com.evil.example/olo.tar.zst"));

        // Local server testing probe_from, summary reading, untrusted text, and non-GitHub URL rejection.
        let main_name = format!("olo-2026.12.10-12345678-{}.tar.zst", arch());
        let other_arch = if arch() == "x86_64" { "aarch64" } else { "x86_64" };
        let other_name = format!("olo-2026.12.10-12345678-{other_arch}.tar.zst");
        let sums_name = format!("{main_name}.sha256");
        let hash = "a".repeat(64);
        let sums_body = format!("{hash}  {main_name}\n");
        let at = std::sync::Arc::new(std::sync::OnceLock::<String>::new());
        let at_in = at.clone();
        let (mn, on, sn, sb) = (main_name.clone(), other_name.clone(), sums_name.clone(), sums_body.clone());
        let base = serve(move |path| {
            let root = at_in.get().cloned().unwrap_or_default();
            match path {
                "/repos/dana/olo/releases?per_page=30" => {
                    let v = serde_json::json!([
                        {
                            "tag_name": "v2026.12.10",
                            "name": "Olo\x07 \u{202E}2026.12.10 (dana)",
                            "body": "Adds\u{202E} fork\x00 support.\n\n## What's new\n- More",
                            "published_at": "2026-12-10T10:00:00Z",
                            "draft": false,
                            "prerelease": false,
                            "assets": [
                                { "name": mn, "size": 1000, "browser_download_url": format!("{root}/dl/{mn}") },
                                { "name": sn, "size": 100, "browser_download_url": format!("{root}/dl/{sn}") }
                            ]
                        },
                        {
                            "tag_name": "v2026.12.01",
                            "name": "Olo 2026.12.01",
                            "body": "## What's new\n- Older release with no summary",
                            "published_at": "2026-12-01T10:00:00Z",
                            "draft": false,
                            "prerelease": false,
                            "assets": [
                                { "name": mn, "size": 900, "browser_download_url": format!("{root}/dl/{mn}") },
                                { "name": sn, "size": 100, "browser_download_url": format!("{root}/dl/{sn}") }
                            ]
                        }
                    ]);
                    Some(("application/json".into(), v.to_string().into_bytes()))
                }
                "/repos/dana/olo/releases/latest" => {
                    let v = serde_json::json!({
                        "tag_name": "v2026.12.10",
                        "name": "Olo\x07 \u{202E}2026.12.10 (dana)",
                        "body": "Adds\u{202E} fork\x00 support.\n\n## What's new\n- More",
                        "published_at": "2026-12-10T10:00:00Z",
                        "assets": [
                            { "name": mn, "size": 1000, "browser_download_url": format!("{root}/dl/{mn}") },
                            { "name": sn, "size": 100, "browser_download_url": format!("{root}/dl/{sn}") }
                        ]
                    });
                    Some(("application/json".into(), v.to_string().into_bytes()))
                }
                "/repos/dana/empty/releases?per_page=30" => Some(("application/json".into(), b"[]".to_vec())),
                "/repos/dana/wrong-arch/releases?per_page=30" => {
                    let v = serde_json::json!([{
                        "tag_name": "v1",
                        "name": "Olo 1",
                        "published_at": "2026-12-10T10:00:00Z",
                        "draft": false,
                        "prerelease": false,
                        "assets": [{ "name": on, "size": 1000, "browser_download_url": format!("{root}/dl/{on}") }]
                    }]);
                    Some(("application/json".into(), v.to_string().into_bytes()))
                }
                "/repos/dana/evil-host/releases/latest" => {
                    let v = serde_json::json!({
                        "tag_name": "v1",
                        "name": "Olo Evil",
                        "published_at": "2026-12-10T10:00:00Z",
                        "assets": [
                            { "name": mn, "size": 1000, "browser_download_url": "https://evil.example/olo.tar.zst" },
                            { "name": sn, "size": 100, "browser_download_url": "https://evil.example/olo.tar.zst.sha256" }
                        ]
                    });
                    Some(("application/json".into(), v.to_string().into_bytes()))
                }
                p if p == format!("/dl/{sn}") => Some(("text/plain".into(), sb.as_bytes().to_vec())),
                _ => None,
            }
        });
        at.set(base.clone()).unwrap();

        let listed = probe_from(&format!("{base}/repos/dana/olo")).unwrap();
        assert_eq!(listed.len(), 2);
        assert_eq!(listed[0].title, "Olo 2026.12.10 (dana)");
        assert_eq!(listed[0].summary.as_deref(), Some("Adds fork support."));
        assert_eq!(listed[1].summary, None);

        let rel = latest_from_repo(&format!("{base}/repos/dana/olo"), "dana/olo").unwrap();
        assert_eq!(rel.repo, "dana/olo");
        assert_eq!(rel.title, "Olo 2026.12.10 (dana)");
        assert_eq!(rel.summary.as_deref(), Some("Adds fork support."));

        assert!(matches!(probe_from(&format!("{base}/repos/dana/missing")), Err(ProbeError::Unreachable(_))));
        assert_eq!(probe_from(&format!("{base}/repos/dana/empty")), Err(ProbeError::NoReleases));
        assert_eq!(probe_from(&format!("{base}/repos/dana/wrong-arch")), Err(ProbeError::NoneForArch(arch())));

        let evil_err = latest_from_repo(&format!("{base}/repos/dana/evil-host"), "dana/evil-host").unwrap_err();
        assert!(evil_err.contains("isn't on GitHub"), "unexpected error: {evil_err}");
    }

    /// `by_tag_or_version_from` matches an exact tag or exact archive version
    /// when a newer `latest` release exists, and refuses unknown selectors
    /// rather than falling back to `latest`.
    #[test]
    fn by_tag_or_version_matches_exact_release_and_never_falls_back_to_latest() {
        let arch = arch();
        let x_archive = format!("olo-2026.12.10-aaaa1111-{arch}.tar.zst");
        let x_sums_name = format!("{x_archive}.sha256");
        let y_archive = format!("olo-2026.12.11-bbbb2222-{arch}.tar.zst");
        let y_sums_name = format!("{y_archive}.sha256");
        let hash_x = "1".repeat(64);
        let hash_y = "2".repeat(64);
        let x_sums = format!("{hash_x}  {x_archive}\n");
        let y_sums = format!("{hash_y}  {y_archive}\n");
        let at = std::sync::Arc::new(std::sync::OnceLock::<String>::new());
        let at_in = at.clone();
        let (xa, xs, ya, ys, xsb, ysb) = (x_archive.clone(), x_sums_name.clone(), y_archive.clone(), y_sums_name.clone(), x_sums.clone(), y_sums.clone());
        let base = serve(move |path| {
            let root = at_in.get().cloned().unwrap_or_default();
            let rel_x = serde_json::json!({
                "tag_name": "v2026.12.10.3",
                "name": "Olo 2026.12.10 (update 3)",
                "published_at": "2026-12-10T18:00:00Z",
                "draft": false,
                "prerelease": false,
                "assets": [
                    { "name": xa, "size": 1000, "browser_download_url": format!("{root}/dl/{xa}") },
                    { "name": xs, "size": 100, "browser_download_url": format!("{root}/dl/{xs}") }
                ]
            });
            let rel_y = serde_json::json!({
                "tag_name": "v2026.12.11",
                "name": "Olo 2026.12.11",
                "published_at": "2026-12-11T10:00:00Z",
                "draft": false,
                "prerelease": false,
                "assets": [
                    { "name": ya, "size": 1200, "browser_download_url": format!("{root}/dl/{ya}") },
                    { "name": ys, "size": 100, "browser_download_url": format!("{root}/dl/{ys}") }
                ]
            });
            match path {
                "/releases?per_page=30" => Some(("application/json".into(), serde_json::Value::Array(vec![rel_y, rel_x]).to_string().into_bytes())),
                "/releases/latest" => Some(("application/json".into(), rel_y.to_string().into_bytes())),
                "/releases/tags/v2026.12.10.3" => Some(("application/json".into(), rel_x.to_string().into_bytes())),
                "/releases/tags/v2026.12.11" => Some(("application/json".into(), rel_y.to_string().into_bytes())),
                p if p == format!("/dl/{xs}") => Some(("text/plain".into(), xsb.as_bytes().to_vec())),
                p if p == format!("/dl/{ys}") => Some(("text/plain".into(), ysb.as_bytes().to_vec())),
                _ => None,
            }
        });
        at.set(base.clone()).unwrap();

        // Exact tag selects X even though Y is latest.
        let by_t = by_tag_or_version_from(&base, "v2026.12.10.3").unwrap();
        assert_eq!(by_t.tag, "v2026.12.10.3");
        assert_eq!(by_t.version, "2026.12.10-aaaa1111");

        // Exact archive version resolves to X, never Y.
        let by_v = by_tag_or_version_from(&base, "2026.12.10-aaaa1111").unwrap();
        assert_eq!(by_v.tag, "v2026.12.10.3");
        assert_eq!(by_v.version, "2026.12.10-aaaa1111");

        // Unknown tag or version fails cleanly instead of returning latest (Y).
        assert!(by_tag_or_version_from(&base, "v2026.12.99").is_err());
        assert!(by_tag_or_version_from(&base, "2026.12.10-deadbeef").is_err());
    }
}
