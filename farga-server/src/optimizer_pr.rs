//! Optimizer PR creation (issue #20), first slice.
//!
//! Turns sweep findings into **proposal PRs** against the docs repo: each PR adds ONE new
//! markdown file under `docs/optimizer/proposals/` for a human to read. Nothing existing is
//! edited, nothing is merged automatically, and merging changes no running behaviour.
//!
//! Safety properties (each is covered by a test):
//! * Findings and their node ids come from an LLM reading agent-written signals, so they are
//!   untrusted. The repo, base branch, file path and branch name are built ONLY from config
//!   and our own constants plus a hash; a finding can influence only the (sanitised) text.
//! * The GitHub credential comes from Gardian just in time (capability `farga_docs_pr`,
//!   `credentials.github_token`, minted per resolve), is used for ONE PR only (one resolve per
//!   proposal) and is never cached, logged, stored or included in an error.
//! * Idempotent and resumable: the branch name is a hash of (category, node ids). If the file
//!   is already on the base branch, or the branch already has a pull request in any state, the
//!   finding is skipped. A branch WITHOUT a pull request is resumed only after it is verified
//!   to be exactly ours (at most one commit adding only our proposal file with our own
//!   content, via the compare API); anything else is a foreign branch and is never touched.
//! * Bounded and fail-closed: per-sweep and open-PR caps (the open-PR count pages through the
//!   list and refuses on a malformed answer or too many PRs), a public-repo guard, 403/429
//!   stop the phase, no redirects, no proxy, response bodies capped.
//! * Off by default (`OPTIMIZER_PR_MODE=off|dry-run|open`), and failures never break the
//!   sweep itself (a Gardian-level or preflight failure is logged as an error).

use std::time::Duration;

use anyhow::{anyhow, bail, Result};
use reqwest::{Method, StatusCode};
use serde_json::{json, Value};
use sqlx::SqlitePool;

use crate::optimizer::SweepFinding;

/// Finding categories the sweep prompt defines; anything else is dropped.
pub const ALLOWED_CATEGORIES: &[&str] =
    &["stale_content", "conflict", "pattern", "fondament_candidate"];
const DEFAULT_MAX_PRS: usize = 3;
/// Optimizer PRs that may be open at once (`OPTIMIZER_MAX_OPEN_PRS`).
const DEFAULT_MAX_OPEN_PRS: usize = 3;
const DEFAULT_BASE: &str = "main";
const DEFAULT_CAPABILITY: &str = "farga_docs_pr";
const DEFAULT_GITHUB_API: &str = "https://api.github.com";
const PROPOSAL_DIR: &str = "docs/optimizer/proposals";
const MAX_SUMMARY_CHARS: usize = 500;
const MAX_NODE_IDS: usize = 20;
/// Findings examined per sweep, however many are skipped as duplicates.
const MAX_EXAMINED: usize = 20;
const HTTP_TIMEOUT: Duration = Duration::from_secs(30);
/// Largest Gardian/GitHub response body we will read (both are trusted endpoints, but a
/// misbehaving one must not be able to exhaust memory).
const MAX_RESPONSE_BYTES: usize = 1 << 20;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PrMode {
    Off,
    DryRun,
    Open,
}

/// Raw settings, normally read from the environment (see [`PrSettings::from_env`]).
#[derive(Debug, Clone, Default)]
pub struct PrSettings {
    pub mode: Option<String>,
    pub repo: Option<String>,
    pub base: Option<String>,
    pub max_prs: Option<String>,
    pub gardian_url: Option<String>,
    pub token_file: Option<String>,
    pub capability: Option<String>,
    pub github_api: Option<String>,
    pub max_open_prs: Option<String>,
    pub allow_public_repo: Option<String>,
    /// `OPTIMIZER_PROPOSALS_DIR`: where dry-run writes proposal files.
    pub proposals_dir: Option<String>,
    /// `FARGA_DB`: the default proposals directory sits beside it.
    pub db_path: Option<String>,
}

impl PrSettings {
    pub fn from_env() -> Self {
        Self::from_lookup(|n| std::env::var(n).ok())
    }

    /// Read the settings through `v` (the environment in production, a map in tests), so the
    /// variable names are pinned by tests: a typo'd name must leave the feature off.
    pub fn from_lookup(v: impl Fn(&str) -> Option<String>) -> Self {
        Self {
            mode: v("OPTIMIZER_PR_MODE"),
            repo: v("OPTIMIZER_REPO"),
            base: v("OPTIMIZER_BASE_BRANCH"),
            max_prs: v("OPTIMIZER_MAX_PRS_PER_SWEEP"),
            gardian_url: v("GARDIAN_URL"),
            token_file: v("FARGA_GARDIAN_TOKEN_FILE"),
            capability: v("OPTIMIZER_GARDIAN_CAPABILITY"),
            github_api: v("OPTIMIZER_GITHUB_API_URL"),
            max_open_prs: v("OPTIMIZER_MAX_OPEN_PRS"),
            allow_public_repo: v("OPTIMIZER_ALLOW_PUBLIC_REPO"),
            proposals_dir: v("OPTIMIZER_PROPOSALS_DIR"),
            db_path: v("FARGA_DB"),
        }
    }
}

#[derive(Debug, Clone)]
pub struct PrConfig {
    pub mode: PrMode,
    pub repo: String,
    pub base: String,
    pub max_prs: usize,
    pub gardian_url: String,
    pub token_file: String,
    pub capability: String,
    pub github_api: String,
    /// Never leave more than this many `optimizer/*` PRs open at once.
    pub max_open_prs: usize,
    /// Proposals are published: refuse a public repo unless this is explicitly set.
    pub allow_public_repo: bool,
    /// Dry-run writes the rendered proposals here (`None`: logs only). Never used by `open`.
    pub proposals_dir: Option<std::path::PathBuf>,
}

fn nonempty(s: &Option<String>) -> Option<&str> {
    s.as_deref().map(str::trim).filter(|s| !s.is_empty())
}

fn name_ok(s: &str) -> bool {
    !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
        && s != "." && s != ".."
}

fn is_loopback_host(h: &str) -> bool {
    matches!(h, "localhost" | "127.0.0.1" | "[::1]" | "::1")
}

/// Which service a base URL points at: decides where plain `http` is acceptable.
#[derive(Clone, Copy, PartialEq, Eq)]
enum UrlKind {
    /// api.github.com or GHES: `https` only (loopback `http` for tests).
    GitHub,
    /// Gardian: `https` anywhere; `http` only for loopback and in-cluster names.
    Gardian,
}

/// In-cluster host names allowed to use plain http: single-label (`gardian`), `*.svc` and
/// `*.cluster.local`. Look-alikes such as `localhost.evil.com` do not qualify.
fn in_cluster_host(h: &str) -> bool {
    let labels: Vec<&str> = h.split('.').collect();
    // every label non-empty and a plain DNS label: rejects `.svc`, `a..svc`, brackets, etc.
    let plain = labels.iter().all(|l| {
        !l.is_empty() && !l.starts_with('-') && !l.ends_with('-') && !l.starts_with("xn--") && l.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
    });
    plain && (labels.len() == 1 || (labels.len() >= 2 && labels.last() == Some(&"svc")) || h.ends_with(".cluster.local"))
}

/// A base URL we are willing to send credentials to: no userinfo, query or fragment, a real
/// host, and `https` unless http is acceptable for this kind of service.
fn url_ok(s: &str, kind: UrlKind) -> bool {
    let Ok(u) = reqwest::Url::parse(s) else { return false };
    let Some(host) = u.host_str().filter(|h| !h.is_empty()) else { return false };
    let scheme_ok = match u.scheme() {
        "https" => true,
        "http" => is_loopback_host(host) || (kind == UrlKind::Gardian && in_cluster_host(host)),
        _ => false,
    };
    scheme_ok && u.username().is_empty() && u.password().is_none() && u.query().is_none() && u.fragment().is_none()
}

impl PrConfig {
    pub fn from_env() -> Result<Self> {
        Self::from_settings(&PrSettings::from_env())
    }

    /// Validate settings. `off` (the default) never fails: nothing else is looked at.
    pub fn from_settings(s: &PrSettings) -> Result<Self> {
        let mode = match nonempty(&s.mode).map(str::to_ascii_lowercase).as_deref() {
            None | Some("off") => PrMode::Off,
            Some("dry-run") | Some("dry_run") | Some("dryrun") => PrMode::DryRun,
            Some("open") => PrMode::Open,
            Some(other) => bail!("invalid OPTIMIZER_PR_MODE '{other}': expected off, dry-run or open"),
        };
        let mut cfg = PrConfig {
            mode,
            repo: String::new(),
            base: DEFAULT_BASE.to_string(),
            max_prs: DEFAULT_MAX_PRS,
            gardian_url: String::new(),
            token_file: String::new(),
            capability: DEFAULT_CAPABILITY.to_string(),
            github_api: DEFAULT_GITHUB_API.to_string(),
            max_open_prs: DEFAULT_MAX_OPEN_PRS,
            allow_public_repo: false,
            proposals_dir: None,
        };
        if mode == PrMode::Off {
            return Ok(cfg);
        }

        // The repository is only contacted in `open` mode, so only `open` requires it. In
        // `dry-run` nothing leaves the process; a value that is set is still validated.
        match nonempty(&s.repo) {
            None if mode == PrMode::Open => bail!("OPTIMIZER_REPO (owner/name) is required"),
            None => {}
            Some(repo) => {
                let (owner, name) = repo
                    .split_once('/')
                    .ok_or_else(|| anyhow!("OPTIMIZER_REPO must look like owner/name"))?;
                if !name_ok(owner) || !name_ok(name) {
                    bail!("OPTIMIZER_REPO must look like owner/name (letters, digits, . _ -)");
                }
                cfg.repo = repo.to_string();
            }
        }

        if let Some(b) = nonempty(&s.base) {
            let ok = b.split('/').all(name_ok) && !b.starts_with('-');
            if !ok {
                bail!("OPTIMIZER_BASE_BRANCH contains unsupported characters");
            }
            cfg.base = b.to_string();
        }
        if let Some(n) = nonempty(&s.max_prs) {
            cfg.max_prs = n
                .parse::<usize>()
                .ok()
                .filter(|n| *n >= 1)
                .ok_or_else(|| anyhow!("OPTIMIZER_MAX_PRS_PER_SWEEP must be a positive integer"))?;
        }
        if let Some(n) = nonempty(&s.max_open_prs) {
            cfg.max_open_prs = n
                .parse::<usize>()
                .ok()
                .filter(|n| *n >= 1)
                .ok_or_else(|| anyhow!("OPTIMIZER_MAX_OPEN_PRS must be a positive integer"))?;
        }
        cfg.allow_public_repo = nonempty(&s.allow_public_repo)
            .is_some_and(|v| v.eq_ignore_ascii_case("true") || v == "1");
        if mode == PrMode::DryRun {
            cfg.proposals_dir = Some(match nonempty(&s.proposals_dir) {
                Some(d) => std::path::PathBuf::from(d),
                None => crate::proposal_sink::default_dir(s.db_path.as_deref()),
            });
        }
        if let Some(c) = nonempty(&s.capability) {
            if !name_ok(c) {
                bail!("OPTIMIZER_GARDIAN_CAPABILITY contains unsupported characters");
            }
            cfg.capability = c.to_string();
        }
        if let Some(u) = nonempty(&s.github_api) {
            if !url_ok(u, UrlKind::GitHub) {
                bail!("OPTIMIZER_GITHUB_API_URL must be an https URL (http only for loopback) without credentials");
            }
            cfg.github_api = u.trim_end_matches('/').to_string();
        }
        if mode == PrMode::Open {
            let g = nonempty(&s.gardian_url).ok_or_else(|| anyhow!("GARDIAN_URL is required for open mode"))?;
            if !url_ok(g, UrlKind::Gardian) {
                bail!("GARDIAN_URL must be https, or http to a loopback or in-cluster host (single-label, .svc, .cluster.local), without credentials");
            }
            cfg.gardian_url = g.trim_end_matches('/').to_string();
            cfg.token_file = nonempty(&s.token_file)
                .ok_or_else(|| anyhow!("FARGA_GARDIAN_TOKEN_FILE is required for open mode"))?
                .to_string();
        }
        Ok(cfg)
    }
}

/// A secret that never prints.
struct Secret(String);

impl std::fmt::Debug for Secret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Secret(<redacted>)")
    }
}

/// A validated, ready-to-open proposal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Proposal {
    pub category: String,
    pub node_ids: Vec<String>,
    pub summary: String,
    pub short_hash: String,
    pub branch: String,
    pub path: String,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct PrReport {
    /// Opened PR URLs.
    pub opened: Vec<String>,
    /// Already proposed (branch exists or file already merged).
    pub skipped: usize,
    /// Would have been opened (dry-run).
    pub planned: usize,
    /// New proposal files written to the local sink (dry-run).
    pub written: usize,
    pub failed: usize,
    /// GitHub answered 403/429: the PR phase stopped early.
    pub throttled: bool,
}

fn fnv1a64(data: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in data {
        h ^= *b as u64;
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

fn node_id_ok(id: &str) -> bool {
    !id.is_empty() && id.len() <= 64 && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
}

/// Unicode "format" (Cf) and tag characters: invisible, and able to reorder or hide text
/// (bidi overrides U+202A-202E and isolates U+2066-2069, zero-width characters, BOM, tags).
fn is_format_char(c: char) -> bool {
    matches!(c,
        // Cf (format) characters
        '\u{00AD}' | '\u{0600}'..='\u{0605}' | '\u{061C}' | '\u{06DD}' | '\u{070F}'
        | '\u{0890}'..='\u{0891}' | '\u{08E2}' | '\u{180E}'
        | '\u{200B}'..='\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2060}'..='\u{2064}'
        | '\u{2066}'..='\u{206F}' | '\u{FEFF}' | '\u{FFF9}'..='\u{FFFB}'
        | '\u{110BD}' | '\u{110CD}' | '\u{13430}'..='\u{1343F}' | '\u{1BCA0}'..='\u{1BCA3}'
        | '\u{1D173}'..='\u{1D17A}' | '\u{E0000}'..='\u{E007F}'
        // variation selectors and the combining grapheme joiner: invisible modifiers
        | '\u{FE00}'..='\u{FE0F}' | '\u{E0100}'..='\u{E01EF}' | '\u{034F}'
        | '\u{2800}' | '\u{17B4}'..='\u{17B5}' | '\u{180B}'..='\u{180F}'
        // remaining default-ignorable code points
        | '\u{2065}' | '\u{FFF0}'..='\u{FFF8}' | '\u{E0080}'..='\u{E00FF}' | '\u{E01F0}'..='\u{E0FFF}'
        // Hangul/Halfwidth filler characters: render as blanks
        | '\u{115F}' | '\u{1160}' | '\u{3164}' | '\u{FFA0}')
}

/// GitHub auto-links bare `www.` hosts: break them (case-insensitively) so no live link is made.
fn break_www(s: &str) -> String {
    let lower = s.to_ascii_lowercase();
    let mut out = String::with_capacity(s.len() + 4);
    let mut i = 0;
    while i < s.len() {
        if lower[i..].starts_with("www.") {
            out.push_str(&s[i..i + 3]);
            out.push_str(" .");
            i += 4;
        } else {
            let c = s[i..].chars().next().unwrap_or(' ');
            out.push(c);
            i += c.len_utf8();
        }
    }
    out
}

/// Make LLM-derived text safe to put in a markdown file a human will read: no HTML, markdown
/// links/code, `@` mentions, invisible/bidi (Cf) characters, auto-linking URLs (`scheme://`
/// and `www.`) or control characters; whitespace collapsed; length-capped.
pub fn sanitize_summary(s: &str) -> String {
    let flat: String = s
        .chars()
        .filter(|c| !is_format_char(*c))
        .map(|c| match c {
            '\n' | '\r' | '\t' => ' ',
            '<' | '>' | '[' | ']' | '`' | '|' | '\\' | '{' | '}' | '@' => ' ',
            c if c.is_control() => ' ',
            c => c,
        })
        .collect();
    let flat = flat.replace("://", ": //");
    let collapsed = flat.split_whitespace().collect::<Vec<_>>().join(" ");
    let collapsed = break_www(&collapsed);
    // truncate, then trim again: cutting at a space would otherwise leave a trailing one, and
    // sanitising must be idempotent (a stored summary is re-sanitised when a branch is resumed)
    let truncated: String = collapsed.chars().take(MAX_SUMMARY_CHARS).collect();
    truncated.trim_end().to_string()
}

/// Validate findings against the graph and turn them into proposals. Drops unknown
/// categories and ids that are malformed or not in the database; a finding left with no
/// valid id is dropped. Duplicate findings collapse by hash.
pub async fn build_proposals(pool: &SqlitePool, findings: &[SweepFinding]) -> Vec<Proposal> {
    let mut out: Vec<Proposal> = Vec::new();
    for f in findings {
        if !ALLOWED_CATEGORIES.contains(&f.category.as_str()) {
            tracing::warn!("optimizer PR: dropping finding with unknown category");
            continue;
        }
        let mut ids: Vec<String> = Vec::new();
        for id in f.node_ids.iter().filter(|i| node_id_ok(i)).take(MAX_NODE_IDS) {
            let found: Option<(i64,)> = sqlx::query_as("SELECT 1 FROM nodes WHERE id = ? LIMIT 1")
                .bind(id)
                .fetch_optional(pool)
                .await
                .unwrap_or(None);
            if found.is_some() {
                ids.push(id.clone());
            }
        }
        ids.sort();
        ids.dedup();
        if ids.is_empty() {
            tracing::warn!("optimizer PR: dropping finding with no valid node ids");
            continue;
        }
        let hash = format!("{:016x}", fnv1a64(format!("{}\n{}", f.category, ids.join(",")).as_bytes()));
        let short = hash[..12].to_string();
        let slug = f.category.replace('_', "-");
        if out.iter().any(|p| p.short_hash == short) {
            continue;
        }
        let summary = sanitize_summary(&f.summary);
        out.push(Proposal {
            category: f.category.clone(),
            node_ids: ids,
            summary: if summary.is_empty() { "(no summary)".to_string() } else { summary },
            branch: format!("optimizer/{slug}-{short}"),
            path: format!("{PROPOSAL_DIR}/{slug}-{short}.md"),
            short_hash: short,
        });
    }
    out
}

/// Markdown body of the proposal file. Only validated/sanitised values are interpolated.
pub fn render_proposal(p: &Proposal, date: &str) -> String {
    let mut s = format!(
        "# Optimizer proposal: {cat} ({short})\n\n\
         > Generated by the Farga optimizer on {date}. This is a proposal for human review: \
         merging it changes no running behaviour and nothing is applied automatically.\n\n\
         **Category:** `{cat}`\n\n**Finding:** {summary}\n\n**Nodes:**\n\n",
        cat = p.category,
        short = p.short_hash,
        summary = p.summary,
    );
    for id in &p.node_ids {
        s.push_str(&format!("- `{id}`\n"));
    }
    s
}

const B64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

/// Standard base64 with padding (GitHub's contents API wants it).
pub fn base64_encode(data: &[u8]) -> String {
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let n = (chunk[0] as u32) << 16
            | (*chunk.get(1).unwrap_or(&0) as u32) << 8
            | *chunk.get(2).unwrap_or(&0) as u32;
        out.push(B64[(n >> 18) as usize & 63] as char);
        out.push(B64[(n >> 12) as usize & 63] as char);
        out.push(if chunk.len() > 1 { B64[(n >> 6) as usize & 63] as char } else { '=' });
        out.push(if chunk.len() > 2 { B64[n as usize & 63] as char } else { '=' });
    }
    out
}

/// Read a response body, refusing anything over [`MAX_RESPONSE_BYTES`] (declared or actual).
async fn read_capped(mut resp: reqwest::Response) -> Result<Vec<u8>> {
    if resp.content_length().is_some_and(|n| n > MAX_RESPONSE_BYTES as u64) {
        bail!("response too large");
    }
    let mut buf: Vec<u8> = Vec::new();
    while let Some(chunk) = resp.chunk().await.map_err(|e| anyhow!("reading response failed: {}", e.without_url()))? {
        if buf.len() + chunk.len() > MAX_RESPONSE_BYTES {
            bail!("response too large");
        }
        buf.extend_from_slice(&chunk);
    }
    Ok(buf)
}

/// Ask Gardian for a short-lived GitHub token: ONE per PR, never cached, never stored.
///
/// The agent token is read from its file immediately before each attempt (Caissa's minter
/// refreshes it about every 30 minutes; agent tokens live 1 hour and the service cannot renew
/// them). On a 401 the file is re-read once and the request retried once; a second 401 fails
/// the run. A 503 fails closed (retry next sweep). A `degraded` answer (HTTP 200) blocks PR
/// creation and its `motd` reason is surfaced (sanitised). An already-expired `expires_at`
/// is refused. Errors never contain the agent token, the minted token or response bodies.
async fn resolve_github_token(client: &reqwest::Client, cfg: &PrConfig) -> Result<Secret> {
    for attempt in 0..2 {
        let agent_token = std::fs::read_to_string(&cfg.token_file)
            .map_err(|_| anyhow!("cannot read FARGA_GARDIAN_TOKEN_FILE"))?;
        let agent_token = agent_token.trim();
        if agent_token.is_empty() {
            bail!("FARGA_GARDIAN_TOKEN_FILE is empty");
        }
        let resp = client
            .post(format!("{}/credentials/resolve", cfg.gardian_url))
            .json(&json!({ "agent_token": agent_token, "capability": cfg.capability }))
            .send()
            .await
            .map_err(|e| anyhow!("gardian request failed: {}", e.without_url()))?;
        let status = resp.status();
        if status == StatusCode::UNAUTHORIZED {
            if attempt == 0 {
                continue; // the minter may have just rotated the file: re-read it and retry once
            }
            bail!("gardian rejected the agent token (401) even after re-reading the token file");
        }
        if status == StatusCode::SERVICE_UNAVAILABLE {
            bail!("gardian unavailable (503): failing closed, will retry next sweep");
        }
        if !status.is_success() {
            bail!("gardian returned {status}");
        }
        let bytes = read_capped(resp).await.map_err(|e| anyhow!("gardian {e}"))?;
        let v: Value = serde_json::from_slice(&bytes).map_err(|_| anyhow!("gardian returned an unreadable response"))?;
        if v["status"].as_str() != Some("resolved") {
            let reason = sanitize_summary(v["motd"].as_str().unwrap_or(""));
            let reason = if reason.is_empty() { String::new() } else { format!(": {reason}") };
            bail!(
                "gardian did not resolve capability '{}' (status {}){reason}",
                cfg.capability,
                sanitize_summary(v["status"].as_str().unwrap_or("?")).chars().take(32).collect::<String>()
            );
        }
        let token = v["credentials"]["github_token"]
            .as_str()
            .filter(|t| !t.is_empty())
            .ok_or_else(|| anyhow!("gardian response has no credentials.github_token"))?;
        // `expires_at` is additive: absent or unparseable is accepted, a past time is refused.
        if let Some(exp) = v["expires_at"].as_str().and_then(|e| chrono::DateTime::parse_from_rfc3339(e).ok()) {
            if exp.with_timezone(&chrono::Utc) <= chrono::Utc::now() + chrono::Duration::seconds(30) {
                bail!("gardian returned an expired github token");
            }
        }
        return Ok(Secret(token.to_string()));
    }
    bail!("gardian rejected the agent token (401)")
}

/// GitHub answered 403 or 429 (rate limit, abuse detection or a permission problem): stop the
/// PR phase instead of hammering the API.
#[derive(Debug)]
struct Throttled(StatusCode);

impl std::fmt::Display for Throttled {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "github returned {}: backing off", self.0)
    }
}

impl std::error::Error for Throttled {}

fn is_throttled(e: &anyhow::Error) -> bool {
    e.downcast_ref::<Throttled>().is_some()
}

struct Gh<'a> {
    client: &'a reqwest::Client,
    api: &'a str,
    repo: &'a str,
    token: &'a Secret,
}

impl Gh<'_> {
    async fn call(&self, method: Method, path: &str, body: Option<Value>) -> Result<(StatusCode, Value)> {
        let url = if path.is_empty() {
            format!("{}/repos/{}", self.api, self.repo)
        } else {
            format!("{}/repos/{}/{}", self.api, self.repo, path)
        };
        let mut r = self
            .client
            .request(method, url)
            .bearer_auth(&self.token.0)
            .header("Accept", "application/vnd.github+json")
            .header("X-GitHub-Api-Version", "2022-11-28")
            .header("User-Agent", "farga-optimizer");
        if let Some(b) = body {
            r = r.json(&b);
        }
        let resp = r.send().await.map_err(|e| anyhow!("github request failed: {}", e.without_url()))?;
        let status = resp.status();
        if status == StatusCode::FORBIDDEN || status == StatusCode::TOO_MANY_REQUESTS {
            return Err(anyhow::Error::new(Throttled(status)));
        }
        let bytes = read_capped(resp).await.map_err(|e| anyhow!("github {e}"))?;
        // Best effort: error bodies are never put into messages or logs.
        let v = serde_json::from_slice::<Value>(&bytes).unwrap_or(Value::Null);
        Ok((status, v))
    }
}

enum Outcome {
    Opened(String),
    Skipped,
    /// We stopped because a branch moved underneath us (or a PR had to be closed); the reason
    /// is logged and the finding is counted as failed.
    Aborted(String),
}

/// A 40/64-hex git object id.
fn is_sha(s: &str) -> bool {
    (s.len() == 40 || s.len() == 64) && s.chars().all(|c| c.is_ascii_hexdigit())
}

/// The single parent sha of a commit in a contents-API response, if it has exactly one.
fn sole_parent(v: &Value) -> Option<&str> {
    match v["commit"]["parents"].as_array().map(Vec::as_slice) {
        Some([p]) => p["sha"].as_str(),
        _ => None,
    }
}

/// The `(date, summary)` a proposal file carries, taken from the file itself: the branch hash
/// covers only category and node ids, so the LLM summary (and the date) legitimately differ
/// between the run that wrote the file and a later one that resumes it.
fn proposal_fields(content: &str) -> Option<(&str, &str)> {
    let date = proposal_date(content)?;
    // the FIRST label is ours; the summary itself may contain the same text
    let (_, rest) = content.split_once("**Finding:** ")?;
    let summary = rest.split("\n\n**Nodes:**").next()?;
    Some((date, summary))
}

/// Decode standard base64 (padding and any whitespace/newlines ignored, as GitHub wraps its
/// contents API output). `None` on an invalid character.
fn base64_decode(s: &str) -> Option<Vec<u8>> {
    let (mut out, mut buf, mut bits) = (Vec::new(), 0u32, 0u32);
    for c in s.bytes().filter(|c| !c.is_ascii_whitespace() && *c != b'=') {
        let v = B64.iter().position(|b| *b == c)? as u32;
        buf = (buf << 6) | v;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((buf >> bits) as u8);
            buf &= (1 << bits) - 1;
        }
    }
    Some(out)
}

/// The `YYYY-MM-DD` a proposal file says it was generated on, so an earlier run's file can be
/// compared with a re-rendering (the date is the only part that differs between days).
fn proposal_date(content: &str) -> Option<&str> {
    let rest = content.split("optimizer on ").nth(1)?;
    let d = rest.get(..10)?;
    let ok = d.char_indices().all(|(i, c)| if i == 4 || i == 7 { c == '-' } else { c.is_ascii_digit() });
    ok.then_some(d)
}

/// Constant commit message / PR title: only our own allowlisted category and hash, never
/// finding text.
fn pr_title(p: &Proposal) -> String {
    format!("optimizer: {} proposal {}", p.category, p.short_hash)
}

const PR_BODY: &str = "Automated proposal from the Farga optimizer. Adds one file for human review; \
                       merging it changes no running behaviour and nothing is applied automatically.";

/// Does a pull request (any state) exist with this head branch? A malformed or failing answer
/// is an error, never "no".
async fn has_pull_request(gh: &Gh<'_>, cfg: &PrConfig, branch: &str) -> Result<bool> {
    let owner = cfg.repo.split('/').next().unwrap_or("");
    let (st, v) = gh.call(Method::GET, &format!("pulls?head={owner}:{branch}&state=all&per_page=1"), None).await?;
    if st != StatusCode::OK {
        bail!("checking for an existing pull request returned {st}");
    }
    match v.as_array() {
        Some(a) => Ok(!a.is_empty()),
        None => bail!("unexpected response checking for an existing pull request"),
    }
}

/// An existing branch with our name is only resumed if it is exactly what we would have made:
/// at most one commit on top of the base history, adding only our proposal file, with content
/// equal to our own rendering, and (for that one commit) our own commit message and sha. Anything
/// else (extra commits, other files, workflow edits, changed content, a different commit
/// message or parent, unrelated history) is a foreign or tampered branch: `Err(reason)` and it
/// is never touched. Everything is evaluated at the PINNED commit `tip0` (never the branch
/// name), so a same-named tag cannot be read and a moving branch cannot change what was verified.
///
/// Note what this does NOT prove: who wrote the commit. Anyone able to push `optimizer/**` can
/// create a commit with exactly our content and message; that is why a ruleset must restrict
/// those refs to the App (see the README's deployment requirements).
async fn verify_resume(
    gh: &Gh<'_>,
    base_sha: &str,
    tip0: &str,
    p: &Proposal,
) -> Result<std::result::Result<bool, String>> {
    let (st, v) = gh.call(Method::GET, &format!("compare/{base_sha}...{tip0}"), None).await?;
    if st == StatusCode::NOT_FOUND || st == StatusCode::UNPROCESSABLE_ENTITY {
        // e.g. no common ancestor (an unrelated or orphan history): foreign, not a retry loop
        return Ok(Err(format!("cannot compare the branch with the base (status {st})")));
    }
    if st != StatusCode::OK {
        bail!("comparing the branch with the base returned {st}");
    }
    let Some(ahead) = v["ahead_by"].as_u64() else {
        return Ok(Err("compare response has no ahead_by".into()));
    };
    let Some(files) = v["files"].as_array().map(Vec::as_slice) else {
        return Ok(Err("compare response has no files list".into()));
    };
    let Some(commits) = v["commits"].as_array().map(Vec::as_slice) else {
        return Ok(Err("compare response has no commits list".into()));
    };
    match ahead {
        0 if files.is_empty() && commits.is_empty() => return Ok(Ok(false)), // empty: just add the file
        0 => return Ok(Err("branch has changes but no commits ahead".into())),
        1 => {}
        n => return Ok(Err(format!("branch has {n} commits ahead of the base"))),
    }
    let [f] = files else {
        return Ok(Err(format!("branch changes {} files, expected exactly 1", files.len())));
    };
    if f["filename"].as_str() != Some(p.path.as_str()) || f["status"].as_str() != Some("added") {
        return Ok(Err("branch changes something other than adding the proposal file".into()));
    }
    // Provenance of the one commit: it is the pinned tip, sits directly on the base history
    // (its only parent is the merge base, so no merge or hidden ancestor) and carries our
    // constant commit message.
    let [c] = commits else {
        return Ok(Err(format!("compare lists {} commits, expected exactly 1", commits.len())));
    };
    let merge_base = v["merge_base_commit"]["sha"].as_str().filter(|s| is_sha(s));
    let one_parent = match c["parents"].as_array().map(Vec::as_slice) {
        Some([only]) => only["sha"].as_str(),
        _ => None,
    };
    let message = pr_title(p);
    if c["sha"].as_str() != Some(tip0)
        || merge_base.is_none()
        || one_parent != merge_base
        || c["commit"]["message"].as_str() != Some(message.as_str())
    {
        return Ok(Err("the branch's commit is not the single commit the optimizer would have made (tip, parent or message differs)".into()));
    }
    let (st, v) = gh.call(Method::GET, &format!("contents/{}?ref={tip0}", p.path), None).await?;
    if st != StatusCode::OK {
        return Ok(Err(format!("cannot read the proposal file on the branch (status {st})")));
    }
    let content = v["content"].as_str().and_then(base64_decode).and_then(|b| String::from_utf8(b).ok());
    let Some(content) = content else {
        return Ok(Err("proposal file on the branch is unreadable".into()));
    };
    let Some((date, summary)) = proposal_fields(&content) else {
        return Ok(Err("proposal file on the branch is not in the optimizer's format".into()));
    };
    // The summary may differ from today's finding, but it must be one WE could have written:
    // already sanitised. Everything else (category, ids, wording, layout) is re-rendered from
    // our own data, so any other byte in the file makes it foreign.
    if sanitize_summary(summary) != summary {
        return Ok(Err("summary in the proposal file on the branch is not sanitised".into()));
    }
    let mut ours = p.clone();
    ours.summary = summary.to_string();
    if render_proposal(&ours, date) == content {
        Ok(Ok(true))
    } else {
        Ok(Err("proposal file on the branch differs from what the optimizer would write".into()))
    }
}

/// The first pull request (any state) whose head is `branch`: (number, head sha, html url).
async fn find_pull_request(gh: &Gh<'_>, cfg: &PrConfig, branch: &str) -> Result<Option<(u64, Option<String>, String)>> {
    let owner = cfg.repo.split('/').next().unwrap_or("");
    let (st, v) = gh.call(Method::GET, &format!("pulls?head={owner}:{branch}&state=all&per_page=1"), None).await?;
    if st != StatusCode::OK {
        bail!("looking up the pull request returned {st}");
    }
    let Some(items) = v.as_array() else {
        bail!("unexpected response looking up the pull request");
    };
    Ok(items.first().and_then(|pr| {
        Some((
            pr["number"].as_u64()?,
            pr["head"]["sha"].as_str().map(str::to_string),
            pr["html_url"].as_str().unwrap_or("").to_string(),
        ))
    }))
}

/// Close a pull request whose head is not the commit we verified or wrote. This must not fail
/// quietly: an open PR with a foreign head would count against `OPTIMIZER_MAX_OPEN_PRS` and the
/// finding would then be skipped forever. The PATCH is retried once, a missing PR number is
/// looked up by head, everything is logged at ERROR level, and only a GitHub throttle is returned
/// as an error (so the sweep stops). `Ok(true)` means it is confirmed closed.
async fn close_pull_request(gh: &Gh<'_>, cfg: &PrConfig, p: &Proposal, number: Option<u64>) -> Result<bool> {
    let n = match number {
        Some(n) => n,
        None => match find_pull_request(gh, cfg, &p.branch).await {
            Ok(Some((n, _, _))) => n,
            Ok(None) => {
                tracing::error!("optimizer PR: cannot find the pull request for {} to close it", p.branch);
                return Ok(false);
            }
            Err(e) if is_throttled(&e) => {
                tracing::error!("optimizer PR: throttled while looking up the unverified pull request for {}: close it manually", p.branch);
                return Err(e);
            }
            Err(e) => {
                tracing::error!("optimizer PR: cannot look up the pull request for {} to close it: {e}", p.branch);
                return Ok(false);
            }
        },
    };
    for attempt in 1..=2 {
        match gh.call(Method::PATCH, &format!("pulls/{n}"), Some(json!({ "state": "closed" }))).await {
            Ok((st, v)) if st == StatusCode::OK && v["state"].as_str() == Some("closed") => return Ok(true),
            Ok((st, _)) => tracing::error!("optimizer PR: closing pull request #{n} for {} returned {st} (attempt {attempt})", p.branch),
            Err(e) if is_throttled(&e) => {
                tracing::error!("optimizer PR: throttled while closing pull request #{n} (unverified head): close it manually");
                return Err(e);
            }
            Err(e) => tracing::error!("optimizer PR: closing pull request #{n} for {} failed (attempt {attempt}): {e}", p.branch),
        }
    }
    tracing::error!("optimizer PR: COULD NOT CLOSE pull request #{n} for {}: its head is not the verified commit; close it manually", p.branch);
    Ok(false)
}

fn aborted_head_message(p: &Proposal, closed: bool) -> String {
    format!(
        "pull request head for {} is not the verified commit; {}",
        p.branch,
        if closed { "closed it again" } else { "COULD NOT CLOSE IT: check the repository" }
    )
}

/// The PR POST failed or its response was lost: if the pull request exists anyway, hold it to
/// the same standard (its head must be the commit we expect) instead of leaving it unverified.
/// `Ok(None)`: no such PR, carry on with the normal failure path.
async fn reconcile_lost_pr(gh: &Gh<'_>, cfg: &PrConfig, p: &Proposal, expected_head: &str) -> Result<Option<Step>> {
    match find_pull_request(gh, cfg, &p.branch).await {
        Ok(Some((n, head_sha, url))) => {
            if head_sha.as_deref() == Some(expected_head) {
                Ok(Some(Step::Opened(url)))
            } else {
                let closed = close_pull_request(gh, cfg, p, Some(n)).await?;
                Ok(Some(Step::Aborted(aborted_head_message(p, closed))))
            }
        }
        Ok(None) => Ok(None),
        Err(e) if is_throttled(&e) => Err(e),
        Err(e) => {
            tracing::warn!("optimizer PR: cannot check for a pull request after a failed create: {e}");
            Ok(None)
        }
    }
}

/// What `step` achieved.
enum Step {
    Opened(String),
    Aborted(String),
}

async fn open_one(gh: &Gh<'_>, cfg: &PrConfig, base_sha: &str, p: &Proposal) -> Result<Outcome> {
    // Already merged earlier? (`refs/heads/` so a same-named tag cannot be read instead)
    let (st, _) = gh.call(Method::GET, &format!("contents/{}?ref=refs/heads/{}", p.path, cfg.base), None).await?;
    if st == StatusCode::OK {
        return Ok(Outcome::Skipped);
    } else if st != StatusCode::NOT_FOUND {
        bail!("checking proposal file returned {st}");
    }
    // Branch exists? Then it is either already proposed (a PR exists for it, in any state) or
    // an orphan from a failed run that we may resume, but only after verifying it is ours.
    let (st, v) = gh.call(Method::GET, &format!("git/ref/heads/{}", p.branch), None).await?;
    let tip0: Option<String> = match st {
        StatusCode::OK => match (v["object"]["type"].as_str(), v["object"]["sha"].as_str()) {
            (Some("commit"), Some(sha)) if is_sha(sha) => Some(sha.to_string()),
            _ => bail!("branch lookup returned no usable commit sha"),
        },
        StatusCode::NOT_FOUND => None,
        other => bail!("checking branch returned {other}"),
    };
    // `parent`: the commit our file must land on top of; `expected_head`: the commit the PR
    // head must be at when it is created (only known after our own commit, if any).
    let mut file_on_branch = false;
    let parent: String = match &tip0 {
        Some(tip0) => {
            if has_pull_request(gh, cfg, &p.branch).await? {
                return Ok(Outcome::Skipped);
            }
            match verify_resume(gh, base_sha, tip0, p).await? {
                Ok(has_file) => {
                    file_on_branch = has_file;
                    tracing::warn!("optimizer PR: branch {} exists without a pull request; resuming", p.branch);
                }
                Err(reason) => {
                    tracing::warn!("optimizer PR: not touching existing branch {}: {reason}", p.branch);
                    return Ok(Outcome::Skipped);
                }
            }
            tip0.clone()
        }
        None => {
            let (st, _) = gh
                .call(Method::POST, "git/refs", Some(json!({ "ref": format!("refs/heads/{}", p.branch), "sha": base_sha })))
                .await?;
            if st != StatusCode::CREATED {
                bail!("creating branch returned {st}");
            }
            base_sha.to_string()
        }
    };
    let created_branch = tip0.is_none();

    let date = chrono::Utc::now().format("%Y-%m-%d").to_string();
    let content = base64_encode(render_proposal(p, &date).as_bytes());
    let step = async {
        // The commit the PR head must equal: ours if we write the file, else the verified tip.
        let mut expected_head = parent.clone();
        if !file_on_branch {
            let (st, v) = gh
                .call(
                    Method::PUT,
                    &format!("contents/{}", p.path),
                    Some(json!({ "message": pr_title(p), "content": content, "branch": p.branch })),
                )
                .await?;
            if st != StatusCode::CREATED && st != StatusCode::OK {
                bail!("adding proposal file returned {st}");
            }
            // The contents API cannot take an expected parent, so check what it reports: if the
            // branch moved after we verified it, our commit sits on someone else's work.
            if sole_parent(&v) != Some(parent.as_str()) {
                return Ok::<Step, anyhow::Error>(Step::Aborted(format!(
                    "branch {} moved after verification (our commit is not on the verified parent); not opening a pull request",
                    p.branch
                )));
            }
            match v["commit"]["sha"].as_str() {
                Some(sha) if is_sha(sha) => expected_head = sha.to_string(),
                _ => bail!("contents API returned no commit sha"),
            }
        }
        let body = json!({
            "title": pr_title(p),
            "head": p.branch,
            "base": cfg.base,
            "body": PR_BODY,
            "maintainer_can_modify": false,
        });
        let v = match gh.call(Method::POST, "pulls", Some(body)).await {
            Ok((st, v)) if st == StatusCode::CREATED => v,
            Ok((st, _)) => {
                // e.g. 422 "a pull request already exists": hold any existing PR to the same standard
                if let Some(step) = reconcile_lost_pr(gh, cfg, p, &expected_head).await? {
                    return Ok(step);
                }
                bail!("opening pull request returned {st}");
            }
            Err(e) if is_throttled(&e) => return Err(e),
            Err(e) => {
                // the request may have succeeded with the response lost
                if let Some(step) = reconcile_lost_pr(gh, cfg, p, &expected_head).await? {
                    return Ok(step);
                }
                return Err(e);
            }
        };
        // The head could have moved between our commit and the PR: it must be exactly the
        // commit we verified or wrote, otherwise close the PR again (fail closed, loudly).
        if v["head"]["sha"].as_str() != Some(expected_head.as_str()) {
            let closed = close_pull_request(gh, cfg, p, v["number"].as_u64()).await?;
            return Ok(Step::Aborted(aborted_head_message(p, closed)));
        }
        Ok(Step::Opened(v["html_url"].as_str().unwrap_or("").to_string()))
    };
    match step.await {
        Ok(Step::Opened(url)) => Ok(Outcome::Opened(url)),
        Ok(Step::Aborted(why)) => Ok(Outcome::Aborted(why)),
        Err(e) => {
            if !created_branch {
                tracing::warn!("optimizer PR: resumed branch {} left in place after a failure", p.branch);
            } else if is_throttled(&e) {
                tracing::warn!("optimizer PR: throttled, leaving branch {} for the next sweep", p.branch);
            } else {
                // only a GitHub throttle comes back as an error: return it (instead of the
                // original failure) so the sweep stops
                cleanup_branch(gh, cfg, p).await?;
            }
            Err(e)
        }
    }
}

/// Delete a branch WE created after a failed step, unless a pull request exists for it (a
/// create whose response was lost must not be destroyed). The delete result is checked.
/// Only a GitHub throttle is returned as an error, so the caller stops the sweep's PR phase;
/// every other failure is logged and the branch is simply left in place.
async fn cleanup_branch(gh: &Gh<'_>, cfg: &PrConfig, p: &Proposal) -> Result<()> {
    match has_pull_request(gh, cfg, &p.branch).await {
        Ok(false) => {}
        Ok(true) => {
            tracing::warn!("optimizer PR: a pull request exists for {}; leaving the branch in place", p.branch);
            return Ok(());
        }
        Err(e) if is_throttled(&e) => return Err(e),
        Err(e) => {
            tracing::warn!("optimizer PR: cannot confirm that {} has no pull request ({e}); leaving the branch", p.branch);
            return Ok(());
        }
    }
    match gh.call(Method::DELETE, &format!("git/refs/heads/{}", p.branch), None).await {
        Ok((st, _)) if st == StatusCode::NO_CONTENT => {}
        Ok((st, _)) if st == StatusCode::NOT_FOUND || st == StatusCode::UNPROCESSABLE_ENTITY => tracing::warn!(
            "optimizer PR: cleanup of branch {} returned {st} (already gone or not deletable)",
            p.branch
        ),
        Ok((st, _)) => tracing::warn!(
            "optimizer PR: cleanup of branch {} returned {st}; it will be resumed next sweep (if it has no pull request)",
            p.branch
        ),
        Err(ce) if is_throttled(&ce) => return Err(ce),
        Err(ce) => tracing::warn!("optimizer PR: cleanup of branch {} failed: {ce}", p.branch),
    }
    Ok(())
}

const PULLS_PER_PAGE: usize = 20;
const PULLS_MAX_PAGES: usize = 5;

/// Once per sweep, with the first token: refuse a public repo (proposals are published, and
/// the sweep packs signals from every project into the prompt) and work out how many more PRs
/// the open-PR cap allows. Fails closed: a malformed answer or more open PRs than we are
/// willing to page through is an error, never "zero".
async fn preflight(gh: &Gh<'_>, cfg: &PrConfig) -> Result<usize> {
    let (st, v) = gh.call(Method::GET, "", None).await?;
    if st != StatusCode::OK {
        bail!("cannot read repository {} (status {st})", cfg.repo);
    }
    if v["private"].as_bool() != Some(true) && !cfg.allow_public_repo {
        bail!(
            "refusing to open proposal PRs: repository {} is not private (set OPTIMIZER_ALLOW_PUBLIC_REPO=true to allow)",
            cfg.repo
        );
    }
    let mut open = 0usize;
    for page in 1..=PULLS_MAX_PAGES {
        let (st, v) = gh
            .call(Method::GET, &format!("pulls?state=open&per_page={PULLS_PER_PAGE}&page={page}"), None)
            .await?;
        if st != StatusCode::OK {
            bail!("listing open pull requests returned {st}");
        }
        let Some(items) = v.as_array() else {
            bail!("unexpected response listing open pull requests");
        };
        // only branches of THIS repo: a fork's `optimizer/*` branch is not ours
        open += items
            .iter()
            .filter(|pr| {
                pr["head"]["ref"].as_str().is_some_and(|r| r.starts_with("optimizer/"))
                    && pr["head"]["repo"]["full_name"].as_str().is_some_and(|n| n.eq_ignore_ascii_case(&cfg.repo))
            })
            .count();
        if items.len() < PULLS_PER_PAGE {
            return Ok(cfg.max_open_prs.saturating_sub(open));
        }
    }
    bail!(
        "at least {} open pull requests (more than we page through): cannot count the optimizer's, refusing to open more",
        PULLS_PER_PAGE * PULLS_MAX_PAGES
    )
}

async fn base_sha(gh: &Gh<'_>, cfg: &PrConfig) -> Result<String> {
    let (st, v) = gh.call(Method::GET, &format!("git/ref/heads/{}", cfg.base), None).await?;
    match (st, v["object"]["type"].as_str(), v["object"]["sha"].as_str()) {
        (StatusCode::OK, Some("commit"), Some(sha)) if is_sha(sha) => Ok(sha.to_string()),
        _ => bail!("cannot read base branch '{}' as a commit (status {st})", cfg.base),
    }
}

/// Turn findings into proposal PRs according to `cfg.mode`. Never panics and never returns
/// an error for a single bad finding (GitHub-side failures are counted in the report); an
/// error means the PR phase could not run at all (Gardian refused or was unavailable).
pub async fn propose_prs(pool: &SqlitePool, cfg: &PrConfig, findings: &[SweepFinding]) -> Result<PrReport> {
    let mut report = PrReport::default();
    if cfg.mode == PrMode::Off || findings.is_empty() {
        return Ok(report);
    }
    let proposals: Vec<Proposal> = build_proposals(pool, findings).await.into_iter().take(MAX_EXAMINED).collect();
    if proposals.is_empty() {
        return Ok(report);
    }
    if cfg.mode == PrMode::DryRun {
        for p in proposals.iter().take(cfg.max_prs) {
            tracing::info!("optimizer PR (dry-run): would open branch {} adding {}", p.branch, p.path);
            report.planned += 1;
        }
        if let Some(dir) = &cfg.proposals_dir {
            let date = chrono::Utc::now().format("%Y-%m-%d").to_string();
            let batch: Vec<&Proposal> = proposals.iter().take(cfg.max_prs).collect();
            let s = crate::proposal_sink::write_proposals(
                dir,
                &batch,
                &date,
                crate::proposal_sink::MAX_FILES,
                crate::proposal_sink::RETENTION,
                std::time::SystemTime::now(),
            );
            tracing::info!(
                "optimizer proposals (dry-run): {} written to {}, {} already there, {} failed, {} pruned",
                s.written, dir.display(), s.existing, s.failed, s.pruned
            );
            report.written = s.written;
        }
        return Ok(report);
    }

    // Neither Gardian nor GitHub's API legitimately redirects; never follow one (the
    // Authorization header must only ever go to the configured hosts).
    let client = reqwest::Client::builder()
        .timeout(HTTP_TIMEOUT)
        .redirect(reqwest::redirect::Policy::none())
        // never route credentials through an ambient HTTP(S)_PROXY
        .no_proxy()
        .build()
        .map_err(|_| anyhow!("cannot build http client"))?;

    // Each examined proposal costs one Gardian resolve, so bound how many we look at.
    let max_examined = MAX_EXAMINED.min(cfg.max_prs.saturating_mul(4));
    // How many NEW PRs the open-PR cap allows; known after the first token's preflight.
    let mut allowed_new: Option<usize> = None;
    for p in proposals.iter().take(max_examined) {
        if report.opened.len() >= cfg.max_prs {
            break;
        }
        if allowed_new.is_some_and(|n| report.opened.len() >= n) {
            tracing::warn!("optimizer PR: open-PR cap ({}) reached, not opening more", cfg.max_open_prs);
            break;
        }
        // A fresh short-lived token for this PR. A Gardian-level failure (401 after retry,
        // 503, degraded, expired) aborts the whole PR phase: the rest would fail the same way.
        let token = resolve_github_token(&client, cfg).await?;
        let gh = Gh { client: &client, api: &cfg.github_api, repo: &cfg.repo, token: &token };
        if allowed_new.is_none() {
            match preflight(&gh, cfg).await {
                Ok(n) => {
                    allowed_new = Some(n);
                    if n == 0 {
                        tracing::warn!("optimizer PR: {} optimizer PRs are already open, not opening more", cfg.max_open_prs);
                        break;
                    }
                }
                Err(e) if is_throttled(&e) => {
                    tracing::warn!("optimizer PR: {e}; stopping this sweep's PR phase");
                    report.throttled = true;
                    break;
                }
                Err(e) => return Err(e),
            }
        }
        let outcome = async {
            let sha = base_sha(&gh, cfg).await?;
            open_one(&gh, cfg, &sha, p).await
        }
        .await;
        match outcome {
            Ok(Outcome::Opened(url)) => {
                tracing::info!("optimizer PR opened: {url}");
                report.opened.push(url);
            }
            Ok(Outcome::Skipped) => report.skipped += 1,
            Ok(Outcome::Aborted(why)) => {
                tracing::warn!("optimizer PR for {} aborted: {why}", p.branch);
                report.failed += 1;
            }
            Err(e) if is_throttled(&e) => {
                tracing::warn!("optimizer PR: {e}; stopping this sweep's PR phase");
                report.throttled = true;
                break;
            }
            Err(e) => {
                tracing::warn!("optimizer PR for {} failed: {e}", p.branch);
                report.failed += 1;
            }
        }
        // `token` is dropped here: it never outlives this PR.
    }
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{extract::State, http::StatusCode as AxStatus, Json};
    use farga_core::types::{Node, NodeKind};
    use std::collections::HashSet;
    use std::io::Write;
    use std::sync::{Arc, Mutex};

    #[derive(Default)]
    struct Mock {
        /// (method, path + "?" + query, authorization header, body)
        calls: Vec<(String, String, Option<String>, Value)>,
        branches: HashSet<String>,
        /// Files on the base branch (main).
        files: HashSet<String>,
        /// (branch, path) -> base64 content committed on other branches.
        branch_files: std::collections::HashMap<(String, String), String>,
        /// branch -> (commits ahead of main, [(filename, status)]) as the compare API reports.
        compare: std::collections::HashMap<String, (u64, Vec<(String, String)>)>,
        /// Branches whose pull requests come from a fork (head.repo.full_name differs).
        fork_branches: HashSet<String>,
        /// Forced answers: GET repo, GET pulls list (no `head`), GET pulls?head=...
        repo_status: Option<AxStatus>,
        repo_body: Option<Value>,
        pulls_override: Option<(AxStatus, Value)>,
        head_pulls_override: Option<(AxStatus, Value)>,
        /// (head branch, open?) for every pull request, listed by `GET pulls`.
        pulls: Vec<(String, bool)>,
        gardian_resolves: bool,
        /// Scripted Gardian answers, consumed in order before the default behaviour.
        gardian_script: std::collections::VecDeque<(AxStatus, Value)>,
        /// Simulates the minter rotating the token file when Gardian answers 401.
        rewrite_on_401: Option<(std::path::PathBuf, String)>,
        /// After every resolve, rewrite the token file to `agent-token-<n>`.
        rotate_file: Option<std::path::PathBuf>,
        resolves: usize,
        fail_put: bool,
        prs: usize,
        /// Forced statuses for the git/refs POST, contents PUT, pulls POST, DELETE and GET contents.
        ref_status: Option<AxStatus>,
        put_status: Option<AxStatus>,
        pr_status: Option<AxStatus>,
        delete_status: Option<AxStatus>,
        contents_status: Option<AxStatus>,
        /// A failing pulls POST still records the pull request (its response was "lost").
        pr_record_on_error: bool,
        /// Current tip commit per branch (a branch without an entry has `fake_sha(branch)`).
        tips: std::collections::HashMap<String, String>,
        commits: usize,
        compare_status: Option<AxStatus>,
        /// Someone pushes to the branch right before our contents PUT / right before the PR POST.
        tip_moves_before_put: bool,
        tip_moves_before_pr: bool,
        /// The pulls POST response carries no `head.sha`.
        pr_omit_head_sha: bool,
        /// The compare response has no `files` key at all.
        compare_omit_files: bool,
        /// Pull requests (by head branch) whose `head.repo` is null (a deleted fork).
        null_repo_branches: HashSet<String>,
        /// `head.repo.full_name` is reported with this casing instead of "o/r".
        full_name_override: Option<String>,
        pr_numbers: std::collections::HashMap<u64, String>,
        closed_prs: Vec<u64>,
        /// Commit message per branch's commit (as the compare API reports it).
        msgs: std::collections::HashMap<String, String>,
        /// Replaces the single commit object compare reports for a branch one commit ahead.
        commit_override: Option<Value>,
        compare_omit_commits: bool,
        /// Replaces the contents-PUT response / the branch ref lookup / the base ref lookup.
        put_response_override: Option<Value>,
        ref_body_override: Option<Value>,
        main_ref_override: Option<Value>,
        /// PATCH (close PR): a forced status, or fail the first N attempts with a 500.
        patch_status: Option<AxStatus>,
        patch_failures_left: usize,
        /// The pulls POST response carries no `number`.
        pr_omit_number: bool,
        /// Every `optimizer/*` branch lookup answers "exists" and has a pull request.
        branch_always_exists: bool,
        /// The repository is public (default: private).
        repo_public: bool,
    }

    /// A deterministic 40-hex "commit id" for a name.
    fn fake_sha(s: &str) -> String {
        format!("{:016x}{:016x}{:08x}", fnv1a64(s.as_bytes()), fnv1a64(format!("x{s}").as_bytes()), 0)
    }

    const MOCK_BASE_SHA: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

    impl Mock {
        fn tip(&self, branch: &str) -> String {
            self.tips.get(branch).cloned().unwrap_or_else(|| fake_sha(branch))
        }
        fn branch_for(&self, sha: &str) -> Option<String> {
            self.branches
                .iter()
                .cloned()
                .chain(self.compare.keys().cloned())
                .chain(self.branch_files.keys().map(|(b, _)| b.clone()))
                .find(|b| self.tip(b) == sha)
        }
    }

    type Shared = Arc<Mutex<Mock>>;

    fn query_param(q: &str, key: &str) -> Option<String> {
        q.split('&')
            .find_map(|kv| kv.strip_prefix(&format!("{key}=")))
            .map(|v| v.replace("%3A", ":").replace("%3a", ":").replace("%2F", "/").replace("%2f", "/"))
    }

    async fn handle(State(m): State<Shared>, req: axum::extract::Request) -> (AxStatus, Json<Value>) {
        let method = req.method().to_string();
        let path = req.uri().path().to_string();
        let query = req.uri().query().unwrap_or("").to_string();
        let auth = req.headers().get("authorization").and_then(|v| v.to_str().ok()).map(str::to_string);
        let bytes = axum::body::to_bytes(req.into_body(), 1 << 20).await.unwrap();
        let body: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        let mut m = m.lock().unwrap();
        let recorded = if query.is_empty() { path.clone() } else { format!("{path}?{query}") };
        m.calls.push((method.clone(), recorded, auth, body.clone()));
        let ok = |v: Value| (AxStatus::OK, Json(v));
        let created = |v: Value| (AxStatus::CREATED, Json(v));
        let missing = || (AxStatus::NOT_FOUND, Json(json!({"message": "Not Found"})));
        match (method.as_str(), path.as_str()) {
            ("POST", "/credentials/resolve") => {
                m.resolves += 1;
                let n = m.resolves;
                if let Some(f) = m.rotate_file.clone() {
                    std::fs::write(f, format!("agent-token-{n}\n")).unwrap();
                }
                if let Some((st, v)) = m.gardian_script.pop_front() {
                    if st == AxStatus::UNAUTHORIZED {
                        if let Some((path, content)) = m.rewrite_on_401.clone() {
                            std::fs::write(path, content).unwrap();
                        }
                    }
                    return (st, Json(v));
                }
                if m.gardian_resolves {
                    let tok = format!("ghs_mock{n}");
                    ok(json!({"status":"resolved","credentials":{"github_token":tok},"expires_at":"2099-01-01T00:00:00Z"}))
                } else {
                    ok(json!({"status":"degraded","credentials":{},"motd":"degraded capabilities: farga_docs_pr (scope exceeded)"}))
                }
            }
            ("GET", "/repos/o/r") => {
                if let Some(st) = m.repo_status {
                    return (st, Json(json!({"message": "no"})));
                }
                match m.repo_body.clone() {
                    Some(b) => ok(b),
                    None => ok(json!({"private": !m.repo_public})),
                }
            }
            ("GET", "/repos/o/r/pulls") => {
                let head = query_param(&query, "head");
                if head.is_some() {
                    if let Some((st, v)) = m.head_pulls_override.clone() {
                        return (st, Json(v));
                    }
                } else if let Some((st, v)) = m.pulls_override.clone() {
                    return (st, Json(v));
                }
                if m.branch_always_exists && head.is_some() {
                    return ok(json!([{"head": {"ref": "x"}}]));
                }
                // GitHub's default is state=open
                let all = query_param(&query, "state").as_deref() == Some("all");
                let per_page: usize = query_param(&query, "per_page").and_then(|v| v.parse().ok()).unwrap_or(30);
                let page: usize = query_param(&query, "page").and_then(|v| v.parse().ok()).unwrap_or(1);
                let items: Vec<Value> = m
                    .pulls
                    .iter()
                    .filter(|(b, open)| (all || *open) && head.as_deref().is_none_or(|h| h == format!("o:{b}")))
                    .map(|(b, _)| {
                        let number = m.pr_numbers.iter().find(|(_, br)| *br == b).map(|(n, _)| *n).unwrap_or(0);
                        if m.null_repo_branches.contains(b) {
                            return json!({"number": number, "head": {"ref": b, "repo": null}});
                        }
                        let repo = if m.fork_branches.contains(b) {
                            "evil/r".to_string()
                        } else {
                            m.full_name_override.clone().unwrap_or_else(|| "o/r".to_string())
                        };
                        json!({
                            "number": number,
                            "html_url": format!("https://github.com/o/r/pull/{number}"),
                            "head": {"ref": b, "sha": m.tip(b), "repo": {"full_name": repo}}
                        })
                    })
                    .skip((page - 1) * per_page)
                    .take(per_page)
                    .collect();
                ok(Value::Array(items))
            }
            ("GET", "/repos/o/r/git/ref/heads/main") => match m.main_ref_override.clone() {
                Some(v) => ok(v),
                None => ok(json!({"object": {"type": "commit", "sha": MOCK_BASE_SHA}})),
            },
            ("GET", p) if p.starts_with("/repos/o/r/git/ref/heads/optimizer/") => {
                let b = p.trim_start_matches("/repos/o/r/git/ref/heads/");
                if m.branch_always_exists || m.branches.contains(b) {
                    match m.ref_body_override.clone() {
                        Some(v) => ok(v),
                        None => ok(json!({"object": {"type": "commit", "sha": m.tip(b)}})),
                    }
                } else {
                    missing()
                }
            }
            ("GET", p) if p.starts_with("/repos/o/r/compare/") => {
                if let Some(st) = m.compare_status {
                    return (st, Json(json!({"message": "No common ancestor"})));
                }
                let spec = p.trim_start_matches("/repos/o/r/compare/");
                let head = spec.split_once("...").map(|(_, h)| h.to_string()).unwrap_or_default();
                let branch = if is_sha(&head) { m.branch_for(&head) } else { Some(head) };
                let Some(branch) = branch else { return missing() };
                let Some((ahead, files)) = m.compare.get(&branch).cloned() else { return missing() };
                let files: Vec<Value> = files.iter().map(|(f, st)| json!({"filename": f, "status": st})).collect();
                // the commits compare would list: `ahead` of them, the last one being the tip
                let tip = m.tip(&branch);
                let message = m.msgs.get(&branch).cloned().unwrap_or_default();
                let mut commits: Vec<Value> = Vec::new();
                for i in 0..ahead {
                    let sha = if i + 1 == ahead { tip.clone() } else { fake_sha(&format!("{branch}-c{i}")) };
                    let parent = if i == 0 { MOCK_BASE_SHA.to_string() } else { fake_sha(&format!("{branch}-c{}", i - 1)) };
                    commits.push(json!({"sha": sha, "parents": [{"sha": parent}], "commit": {"message": message}}));
                }
                if ahead == 1 {
                    if let Some(c) = m.commit_override.clone() {
                        commits = vec![c];
                    }
                }
                let mut resp = json!({"ahead_by": ahead, "files": files, "commits": commits,
                                      "merge_base_commit": {"sha": MOCK_BASE_SHA}});
                if m.compare_omit_files {
                    resp.as_object_mut().unwrap().remove("files");
                }
                if m.compare_omit_commits {
                    resp.as_object_mut().unwrap().remove("commits");
                }
                ok(resp)
            }
            ("GET", p) if p.starts_with("/repos/o/r/contents/") => {
                if let Some(st) = m.contents_status {
                    return (st, Json(json!({"message": "rate limited"})));
                }
                let file = p.trim_start_matches("/repos/o/r/contents/").to_string();
                let reff = query_param(&query, "ref").unwrap_or_default();
                let reff = reff.trim_start_matches("refs/heads/").to_string();
                if reff == "main" || reff.is_empty() {
                    return if m.files.contains(&file) { ok(json!({})) } else { missing() };
                }
                let branch = if is_sha(&reff) { m.branch_for(&reff) } else { Some(reff) };
                match branch.and_then(|b| m.branch_files.get(&(b, file)).cloned()) {
                    // GitHub wraps base64 at 60 columns
                    Some(b64) => {
                        let wrapped: Vec<String> = b64.as_bytes().chunks(60).map(|c| String::from_utf8_lossy(c).into_owned()).collect();
                        ok(json!({"content": wrapped.join("\n"), "encoding": "base64"}))
                    }
                    None => missing(),
                }
            }
            ("POST", "/repos/o/r/git/refs") => {
                if let Some(st) = m.ref_status {
                    return (st, Json(json!({"message": "Reference already exists"})));
                }
                let r = body["ref"].as_str().unwrap_or("").trim_start_matches("refs/heads/").to_string();
                m.tips.insert(r.clone(), body["sha"].as_str().unwrap_or("").to_string());
                m.compare.insert(r.clone(), (0, vec![]));
                m.branches.insert(r);
                created(json!({}))
            }
            ("PUT", p) if p.starts_with("/repos/o/r/contents/") => {
                if let Some(st) = m.put_status {
                    return (st, Json(json!({"message": "conflict"})));
                }
                if m.fail_put {
                    return (AxStatus::INTERNAL_SERVER_ERROR, Json(json!({"message":"boom"})));
                }
                let file = p.trim_start_matches("/repos/o/r/contents/").to_string();
                let branch = body["branch"].as_str().unwrap_or("").to_string();
                let content = body["content"].as_str().unwrap_or("").to_string();
                if m.tip_moves_before_put {
                    // someone pushed after we verified: the tip is no longer what we checked
                    m.tips.insert(branch.clone(), "a".repeat(40));
                }
                let parent = m.tip(&branch);
                m.commits += 1;
                let new_sha = fake_sha(&format!("commit{}", m.commits));
                m.tips.insert(branch.clone(), new_sha.clone());
                m.msgs.insert(branch.clone(), body["message"].as_str().unwrap_or("").to_string());
                let entry = m.compare.entry(branch.clone()).or_insert((0, vec![]));
                entry.0 += 1;
                entry.1.push((file.clone(), "added".to_string()));
                m.branch_files.insert((branch, file), content);
                if let Some(v) = m.put_response_override.clone() {
                    return created(v);
                }
                created(json!({"commit": {"sha": new_sha, "parents": [{"sha": parent}]}}))
            }
            ("POST", "/repos/o/r/pulls") => {
                if let Some(st) = m.pr_status {
                    if m.pr_record_on_error {
                        // the request succeeded server-side; only the response is lost / odd
                        m.prs += 1;
                        let n = m.prs as u64;
                        let head = body["head"].as_str().unwrap_or("").to_string();
                        if m.tip_moves_before_pr {
                            m.tips.insert(head.clone(), "c".repeat(40));
                        }
                        m.pulls.push((head.clone(), true));
                        m.pr_numbers.insert(n, head);
                    }
                    return (st, Json(json!({"message": "Validation Failed"})));
                }
                m.prs += 1;
                let n = m.prs as u64;
                let head = body["head"].as_str().unwrap_or("").to_string();
                if m.tip_moves_before_pr {
                    m.tips.insert(head.clone(), "c".repeat(40));
                }
                m.pulls.push((head.clone(), true));
                m.pr_numbers.insert(n, head.clone());
                let head_sha = if m.pr_omit_head_sha { Value::Null } else { json!(m.tip(&head)) };
                let number = if m.pr_omit_number { Value::Null } else { json!(n) };
                created(json!({"html_url": format!("https://github.com/o/r/pull/{n}"), "number": number, "head": {"sha": head_sha}}))
            }
            ("PATCH", p) if p.starts_with("/repos/o/r/pulls/") => {
                if m.patch_failures_left > 0 {
                    m.patch_failures_left -= 1;
                    return (AxStatus::INTERNAL_SERVER_ERROR, Json(json!({"message": "boom"})));
                }
                if let Some(st) = m.patch_status {
                    return (st, Json(json!({"message": "no"})));
                }
                let n: u64 = p.trim_start_matches("/repos/o/r/pulls/").parse().unwrap_or(0);
                m.closed_prs.push(n);
                if let Some(b) = m.pr_numbers.get(&n).cloned() {
                    for entry in m.pulls.iter_mut().filter(|(h, _)| *h == b) {
                        entry.1 = false;
                    }
                }
                ok(json!({"state": "closed"}))
            }
            ("DELETE", p) if p.starts_with("/repos/o/r/git/refs/heads/") => {
                if let Some(st) = m.delete_status {
                    return (st, Json(json!({"message": "server error"})));
                }
                let b = p.trim_start_matches("/repos/o/r/git/refs/heads/");
                m.branches.remove(b);
                m.compare.remove(b);
                (AxStatus::NO_CONTENT, Json(Value::Null))
            }
            _ => missing(),
        }
    }

    async fn start_mock(gardian_resolves: bool) -> (String, Shared) {
        let state: Shared = Arc::new(Mutex::new(Mock { gardian_resolves, ..Default::default() }));
        let app = axum::Router::new().fallback(handle).with_state(state.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (format!("http://{addr}"), state)
    }

    fn token_file() -> tempfile::NamedTempFile {
        let mut f = tempfile::NamedTempFile::new().unwrap();
        writeln!(f, "agent-secret-token").unwrap();
        f
    }

    fn open_cfg(base_url: &str, f: &tempfile::NamedTempFile, max_prs: usize) -> PrConfig {
        PrConfig {
            mode: PrMode::Open,
            repo: "o/r".into(),
            base: "main".into(),
            max_prs,
            gardian_url: base_url.into(),
            token_file: f.path().to_string_lossy().into_owned(),
            capability: "farga_docs_pr".into(),
            github_api: base_url.into(),
            max_open_prs: 3,
            allow_public_repo: false,
            proposals_dir: None,
        }
    }

    async fn pool() -> SqlitePool {
        let pool = SqlitePool::connect(":memory:").await.unwrap();
        sqlx::migrate!("./migrations").run(&pool).await.unwrap();
        pool
    }

    async fn seed(pool: &SqlitePool, n: usize) -> Vec<String> {
        let mut ids = Vec::new();
        for i in 0..n {
            let node = Node::new(NodeKind::Signal, Some("p".into()), Some(format!("s{i}")));
            crate::db::insert_node(pool, &node).await.unwrap();
            ids.push(node.id);
        }
        ids
    }

    fn finding(category: &str, ids: &[String], summary: &str) -> SweepFinding {
        SweepFinding { category: category.into(), node_ids: ids.to_vec(), summary: summary.into() }
    }

    fn gh_calls(m: &Shared) -> Vec<(String, String)> {
        m.lock().unwrap().calls.iter().filter(|c| c.1.starts_with("/repos/")).map(|c| (c.0.clone(), c.1.clone())).collect()
    }

    fn b64_decode(s: &str) -> Vec<u8> {
        let val = |c: u8| B64.iter().position(|b| *b == c).unwrap() as u32;
        let (mut out, mut buf, mut bits) = (Vec::new(), 0u32, 0u32);
        for c in s.bytes().filter(|c| *c != b'=') {
            buf = (buf << 6) | val(c);
            bits += 6;
            if bits >= 8 {
                bits -= 8;
                out.push((buf >> bits) as u8);
                buf &= (1 << bits) - 1;
            }
        }
        out
    }

    #[test]
    fn base64_matches_known_vectors_and_round_trips() {
        assert_eq!(base64_encode(b""), "");
        assert_eq!(base64_encode(b"M"), "TQ==");
        assert_eq!(base64_encode(b"Ma"), "TWE=");
        assert_eq!(base64_encode(b"Man"), "TWFu");
        let s = "héllo wörld, proposal # 1\n".as_bytes();
        assert_eq!(b64_decode(&base64_encode(s)), s);
    }

    #[test]
    fn config_validation() {
        let s = |mode: &str, repo: &str| PrSettings {
            mode: Some(mode.into()),
            repo: Some(repo.into()),
            gardian_url: Some("http://g:7400".into()),
            token_file: Some("/t".into()),
            ..Default::default()
        };
        assert_eq!(PrConfig::from_settings(&PrSettings::default()).unwrap().mode, PrMode::Off);
        // off never fails, even with garbage
        assert!(PrConfig::from_settings(&s("off", "not a repo")).is_ok());
        assert_eq!(PrConfig::from_settings(&s("dry-run", "o/r")).unwrap().mode, PrMode::DryRun);
        assert_eq!(PrConfig::from_settings(&s("OPEN", "o/r")).unwrap().max_prs, 3);
        for bad in ["", "o", "o/r/x", "../r", "o/..", "o/r;rm", "o /r", "o/r x"] {
            assert!(PrConfig::from_settings(&s("open", bad)).is_err(), "{bad:?}");
        }
        assert!(PrConfig::from_settings(&s("on", "o/r")).is_err());
        // open needs gardian + token file; dry-run does not
        let mut x = s("open", "o/r");
        x.token_file = None;
        assert!(PrConfig::from_settings(&x).is_err());
        let mut d = s("dry-run", "o/r");
        d.token_file = None;
        d.gardian_url = None;
        assert!(PrConfig::from_settings(&d).is_ok());
        let mut m = s("open", "o/r");
        m.max_prs = Some("0".into());
        assert!(PrConfig::from_settings(&m).is_err());
        let mut b = s("open", "o/r");
        b.base = Some("main; evil".into());
        assert!(PrConfig::from_settings(&b).is_err());
    }

    #[test]
    fn repo_is_required_only_for_open_and_still_validated_when_given() {
        let s = |mode: &str, repo: Option<&str>| PrSettings {
            mode: Some(mode.into()),
            repo: repo.map(Into::into),
            gardian_url: Some("http://g:7400".into()),
            token_file: Some("/t".into()),
            ..Default::default()
        };
        let d = PrConfig::from_settings(&s("dry-run", None)).unwrap();
        assert_eq!((d.mode, d.repo.as_str()), (PrMode::DryRun, ""));
        assert!(PrConfig::from_settings(&s("dry-run", Some(""))).is_ok());
        assert!(PrConfig::from_settings(&s("dry-run", Some("not a repo"))).is_err());
        assert_eq!(PrConfig::from_settings(&s("dry-run", Some("o/r"))).unwrap().repo, "o/r");
        assert!(PrConfig::from_settings(&s("open", None)).is_err());
        assert!(PrConfig::from_settings(&s("open", Some(""))).is_err());
        assert!(PrConfig::from_settings(&s("off", None)).is_ok());
    }

    #[test]
    fn summary_sanitiser_neutralises_markup_and_links() {
        let s = sanitize_summary("see [click](http://evil.example) <script>x</script> `rm -rf` | a\nb\u{7}");
        assert!(!s.contains(['<', '>', '[', ']', '`', '|', '\n']));
        assert!(!s.contains("://"));
        assert!(!s.contains('\u{7}'));
        assert_eq!(sanitize_summary(&"x".repeat(5000)).chars().count(), MAX_SUMMARY_CHARS);
        assert_eq!(sanitize_summary("  hello   world "), "hello world");
        // no @mentions or team pings survive, even though the text only lands in a file
        let m = sanitize_summary("ping @alice and @miegjorn/core-team please");
        assert!(!m.contains('@'), "{m}");
    }

    #[tokio::test]
    async fn happy_path_opens_one_pr_with_the_gardian_token() {
        let pool = pool().await;
        let ids = seed(&pool, 2).await;
        let (url, mock) = start_mock(true).await;
        let tf = token_file();
        let f = finding("stale_content", &ids, "two signals contradict each other");
        let report = propose_prs(&pool, &open_cfg(&url, &tf, 3), &[f]).await.unwrap();
        assert_eq!(report.opened, vec!["https://github.com/o/r/pull/1".to_string()]);
        assert_eq!((report.skipped, report.failed), (0, 0));

        let m = mock.lock().unwrap();
        // gardian got the agent token and the capability, and nothing else
        let g = m.calls.iter().find(|c| c.1 == "/credentials/resolve").unwrap();
        assert_eq!(g.3, json!({"agent_token":"agent-secret-token","capability":"farga_docs_pr"}));
        // every GitHub call used the minted token, never the agent token
        let gh: Vec<_> = m.calls.iter().filter(|c| c.1.starts_with("/repos/")).collect();
        assert!(gh.iter().all(|c| c.2.as_deref() == Some("Bearer ghs_mock1")));
        let seq: Vec<String> = gh.iter().map(|c| format!("{} {}", c.0, c.1)).collect();
        // once per sweep: repo visibility, then the open optimizer PRs
        assert_eq!(seq[0], "GET /repos/o/r");
        assert!(seq[1].starts_with("GET /repos/o/r/pulls?state=open"), "{}", seq[1]);
        assert_eq!(seq[2], "GET /repos/o/r/git/ref/heads/main");
        assert!(seq[3].starts_with("GET /repos/o/r/contents/docs/optimizer/proposals/stale-content-"));
        assert!(seq[4].starts_with("GET /repos/o/r/git/ref/heads/optimizer/stale-content-"));
        assert_eq!(seq[5], "POST /repos/o/r/git/refs");
        assert!(seq[6].starts_with("PUT /repos/o/r/contents/docs/optimizer/proposals/stale-content-"));
        assert_eq!(seq[7], "POST /repos/o/r/pulls");
        // the file is new markdown containing the finding, on the proposal branch
        let put = gh.iter().find(|c| c.0 == "PUT").unwrap();
        let text = String::from_utf8(b64_decode(put.3["content"].as_str().unwrap())).unwrap();
        assert!(text.contains("two signals contradict each other"));
        for id in &ids {
            assert!(text.contains(id));
        }
        assert!(!text.contains("ghs_mock1") && !text.contains("agent-secret-token"));
        assert!(put.3["branch"].as_str().unwrap().starts_with("optimizer/stale-content-"));
        let pr = gh.iter().find(|c| c.1 == "/repos/o/r/pulls").unwrap();
        assert_eq!(pr.3["base"], "main");
        assert_eq!(pr.3["head"], put.3["branch"]);
    }

    #[tokio::test]
    async fn rerun_is_idempotent_and_merged_files_are_skipped() {
        let pool = pool().await;
        let ids = seed(&pool, 1).await;
        let (url, mock) = start_mock(true).await;
        let tf = token_file();
        let f = finding("conflict", &ids, "x");
        let cfg = open_cfg(&url, &tf, 3);
        assert_eq!(propose_prs(&pool, &cfg, std::slice::from_ref(&f)).await.unwrap().opened.len(), 1);
        // same finding again: the branch exists => skipped, no second PR
        let again = propose_prs(&pool, &cfg, std::slice::from_ref(&f)).await.unwrap();
        assert_eq!((again.opened.len(), again.skipped), (0, 1));
        assert_eq!(mock.lock().unwrap().prs, 1);
        // after a merge the file exists on base and the branch is gone: still skipped
        {
            let mut m = mock.lock().unwrap();
            let path = m.calls.iter().find(|c| c.0 == "PUT").unwrap().1.clone();
            m.files.insert(path.trim_start_matches("/repos/o/r/contents/").to_string());
            m.branches.clear();
        }
        let merged = propose_prs(&pool, &cfg, &[f]).await.unwrap();
        assert_eq!((merged.opened.len(), merged.skipped), (0, 1));
        assert_eq!(mock.lock().unwrap().prs, 1);
    }

    #[tokio::test]
    async fn per_sweep_cap_and_duplicates() {
        let pool = pool().await;
        let ids = seed(&pool, 5).await;
        let (url, mock) = start_mock(true).await;
        let tf = token_file();
        // 5 distinct findings (one id each) + a duplicate of the first, cap 2
        let mut fs: Vec<SweepFinding> = ids.iter().map(|i| finding("pattern", std::slice::from_ref(i), "s")).collect();
        fs.push(fs[0].clone());
        let report = propose_prs(&pool, &open_cfg(&url, &tf, 2), &fs).await.unwrap();
        assert_eq!(report.opened.len(), 2);
        assert_eq!(mock.lock().unwrap().prs, 2);
        assert_eq!(build_proposals(&pool, &fs).await.len(), 5, "duplicate collapses by hash");
    }

    #[tokio::test]
    async fn off_and_dry_run_make_no_http_calls() {
        let pool = pool().await;
        let ids = seed(&pool, 1).await;
        let (url, mock) = start_mock(true).await;
        let tf = token_file();
        let f = [finding("pattern", &ids, "s")];
        let mut cfg = open_cfg(&url, &tf, 3);
        cfg.mode = PrMode::Off;
        assert_eq!(propose_prs(&pool, &cfg, &f).await.unwrap(), PrReport::default());
        cfg.mode = PrMode::DryRun;
        let r = propose_prs(&pool, &cfg, &f).await.unwrap();
        assert_eq!((r.planned, r.opened.len()), (1, 0));
        assert!(mock.lock().unwrap().calls.is_empty(), "no gardian and no github calls");
    }

    fn dir_names(d: &std::path::Path) -> Vec<String> {
        let mut v: Vec<String> = std::fs::read_dir(d)
            .map(|rd| rd.flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect())
            .unwrap_or_default();
        v.sort();
        v
    }

    #[tokio::test]
    async fn dry_run_writes_local_files_and_hostile_findings_cannot_choose_the_path() {
        let pool = pool().await;
        let real = seed(&pool, 1).await;
        let (url, mock) = start_mock(true).await;
        let tf = token_file();
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("sink");
        let mut cfg = open_cfg(&url, &tf, 3);
        cfg.mode = PrMode::DryRun;
        cfg.proposals_dir = Some(dir.clone());
        let evil_ids = vec![real[0].clone(), "../../etc/passwd".into(), "ghost-id".into()];
        let fs = [
            finding("x/../../escape", &real, "unknown category: dropped"),
            finding("pattern", &["../../etc/passwd".into()], "no valid ids: dropped"),
            finding("pattern", &evil_ids, "see [here](http://evil.example/x) <img src=x onerror=1> `cmd` ../../../etc/cron.d/x"),
        ];
        let r = propose_prs(&pool, &cfg, &fs).await.unwrap();
        assert_eq!((r.planned, r.written, r.opened.len()), (1, 1, 0));
        // exactly one file, named only from the category and the hash, and nothing outside the dir
        let files = dir_names(&dir);
        assert_eq!(files.len(), 1, "{files:?}");
        assert!(crate::proposal_sink::is_our_file_name(&files[0]) && files[0].starts_with("pattern-"), "{files:?}");
        assert_eq!(dir_names(root.path()), vec!["sink".to_string()]);
        let text = std::fs::read_to_string(dir.join(&files[0])).unwrap();
        assert!(!text.contains("<img") && !text.contains("](") && !text.contains("://") && !text.contains("onerror=1>"));
        assert!(text.contains(&real[0]) && !text.contains("passwd") && !text.contains("ghost-id"));
        // the next sweep with the same finding does not rewrite or duplicate
        let r = propose_prs(&pool, &cfg, &fs).await.unwrap();
        assert_eq!((r.planned, r.written), (1, 0));
        assert_eq!(dir_names(&dir), files);
        assert!(mock.lock().unwrap().calls.is_empty(), "dry-run never calls Gardian or GitHub");
    }

    #[tokio::test]
    async fn nothing_is_written_unless_the_mode_is_dry_run() {
        let pool = pool().await;
        let ids = seed(&pool, 1).await;
        let (url, _mock) = start_mock(true).await;
        let tf = token_file();
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("sink");
        let f = [finding("pattern", &ids, "s")];
        for mode in [PrMode::Off, PrMode::Open] {
            let mut cfg = open_cfg(&url, &tf, 3);
            cfg.mode = mode;
            cfg.proposals_dir = Some(dir.clone());
            let r = propose_prs(&pool, &cfg, &f).await.unwrap();
            assert_eq!(r.written, 0);
            assert!(!dir.exists(), "{mode:?} must not create or fill the local sink");
        }
        // dry-run without a directory (logs only) writes nothing either
        let mut cfg = open_cfg(&url, &tf, 3);
        cfg.mode = PrMode::DryRun;
        let r = propose_prs(&pool, &cfg, &f).await.unwrap();
        assert_eq!((r.planned, r.written), (1, 0));
        assert!(!dir.exists());
    }

    #[test]
    fn proposals_dir_is_configured_only_for_dry_run_and_defaults_beside_the_database() {
        let s = |mode: &str, dir: Option<&str>, db: Option<&str>| PrSettings {
            mode: Some(mode.into()),
            proposals_dir: dir.map(Into::into),
            db_path: db.map(Into::into),
            gardian_url: Some("http://g:7400".into()),
            token_file: Some("/t".into()),
            repo: Some("o/r".into()),
            ..Default::default()
        };
        let c = PrConfig::from_settings(&s("dry-run", None, Some("/data/farga.db"))).unwrap();
        assert_eq!(c.proposals_dir, Some(std::path::PathBuf::from("/data/optimizer/proposals")));
        let c = PrConfig::from_settings(&s("dry-run", Some("/x/y"), Some("/data/farga.db"))).unwrap();
        assert_eq!(c.proposals_dir, Some(std::path::PathBuf::from("/x/y")));
        assert!(PrConfig::from_settings(&s("off", Some("/x"), None)).unwrap().proposals_dir.is_none());
        assert!(PrConfig::from_settings(&s("open", Some("/x"), None)).unwrap().proposals_dir.is_none());
        // the variable names are pinned
        let m: std::collections::HashMap<&str, &str> =
            [("OPTIMIZER_PR_MODE", "dry-run"), ("OPTIMIZER_PROPOSALS_DIR", "/p"), ("FARGA_DB", "/d/f.db")].into();
        let c = PrConfig::from_settings(&PrSettings::from_lookup(|n| m.get(n).map(|v| v.to_string()))).unwrap();
        assert_eq!(c.proposals_dir, Some(std::path::PathBuf::from("/p")));
        let m: std::collections::HashMap<&str, &str> = [("OPTIMIZER_PR_MODE", "dry-run"), ("FARGA_DB", "/d/f.db")].into();
        let c = PrConfig::from_settings(&PrSettings::from_lookup(|n| m.get(n).map(|v| v.to_string()))).unwrap();
        assert_eq!(c.proposals_dir, Some(std::path::PathBuf::from("/d/optimizer/proposals")));
    }

    #[tokio::test]
    async fn degraded_gardian_makes_no_github_calls() {
        let pool = pool().await;
        let ids = seed(&pool, 1).await;
        let (url, mock) = start_mock(false).await;
        let tf = token_file();
        let e = propose_prs(&pool, &open_cfg(&url, &tf, 3), &[finding("pattern", &ids, "s")]).await.unwrap_err();
        let msg = e.to_string();
        assert!(msg.contains("did not resolve") && msg.contains("degraded capabilities: farga_docs_pr (scope exceeded)"), "{msg}");
        assert!(!msg.contains("agent-secret-token"));
        assert!(gh_calls(&mock).is_empty());
    }

    #[tokio::test]
    async fn github_failure_cleans_up_the_branch_and_is_non_fatal() {
        let pool = pool().await;
        let ids = seed(&pool, 2).await;
        let (url, mock) = start_mock(true).await;
        mock.lock().unwrap().fail_put = true;
        let tf = token_file();
        let fs = [finding("pattern", &ids[..1], "a"), finding("conflict", &ids[1..], "b")];
        let r = propose_prs(&pool, &open_cfg(&url, &tf, 3), &fs).await.unwrap();
        assert_eq!((r.opened.len(), r.failed), (0, 2));
        let m = mock.lock().unwrap();
        assert!(m.branches.is_empty(), "orphan branches must be deleted");
        assert!(m.calls.iter().filter(|c| c.0 == "DELETE").count() == 2);
        assert_eq!(m.prs, 0);
    }

    #[tokio::test]
    async fn hostile_findings_cannot_choose_path_branch_repo_or_inject_markup() {
        let pool = pool().await;
        let real = seed(&pool, 1).await;
        let (url, mock) = start_mock(true).await;
        let tf = token_file();
        let evil_ids = vec![real[0].clone(), "../../etc/passwd".into(), "ghost-id".into(), "a b".into()];
        let fs = [
            // unknown category: dropped
            finding("x/../y", &real, "nope"),
            finding("pattern", &["../../etc/passwd".into(), "ghost-id".into()], "no valid ids: dropped"),
            finding("pattern", &evil_ids, "see [here](http://evil.example/x) <img src=x onerror=1> `cmd`"),
        ];
        let r = propose_prs(&pool, &open_cfg(&url, &tf, 3), &fs).await.unwrap();
        assert_eq!(r.opened.len(), 1);
        let m = mock.lock().unwrap();
        let put = m.calls.iter().find(|c| c.0 == "PUT").unwrap();
        // path and branch are ours alone
        let re_ok = |s: &str| s.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '/' | '-' | '.' | '_'));
        assert!(put.1.starts_with("/repos/o/r/contents/docs/optimizer/proposals/pattern-") && re_ok(&put.1));
        assert!(!put.1.contains(".."));
        let branch = put.3["branch"].as_str().unwrap();
        assert!(branch.starts_with("optimizer/pattern-") && re_ok(branch) && !branch.contains(".."));
        // only the repo from config was ever addressed
        assert!(m.calls.iter().filter(|c| c.1 != "/credentials/resolve").all(|c| c.1 == "/repos/o/r" || c.1.starts_with("/repos/o/r/")));
        // text is neutralised and lists only the one real node
        let text = String::from_utf8(b64_decode(put.3["content"].as_str().unwrap())).unwrap();
        assert!(!text.contains("<img") && !text.contains("](") && !text.contains("://") && !text.contains("onerror=1>"));
        assert!(text.contains(&real[0]) && !text.contains("passwd") && !text.contains("ghost-id"));
    }

    fn script(mock: &Shared, items: Vec<(AxStatus, Value)>) {
        mock.lock().unwrap().gardian_script = items.into();
    }

    fn gardian_calls(mock: &Shared) -> Vec<Value> {
        mock.lock().unwrap().calls.iter().filter(|c| c.1 == "/credentials/resolve").map(|c| c.3.clone()).collect()
    }

    #[tokio::test]
    async fn each_pr_gets_its_own_fresh_token() {
        let pool = pool().await;
        let ids = seed(&pool, 2).await;
        let (url, mock) = start_mock(true).await;
        let tf = token_file();
        let fs = [finding("pattern", &ids[..1], "a"), finding("conflict", &ids[1..], "b")];
        let r = propose_prs(&pool, &open_cfg(&url, &tf, 3), &fs).await.unwrap();
        assert_eq!(r.opened.len(), 2);
        assert_eq!(gardian_calls(&mock).len(), 2, "one resolve per PR");
        let m = mock.lock().unwrap();
        let gh: Vec<_> = m.calls.iter().filter(|c| c.1.starts_with("/repos/")).collect();
        // PR 1: preflight (2 calls) + 6; PR 2: 6
        assert_eq!(gh.len(), 14);
        assert!(gh[..8].iter().all(|c| c.2.as_deref() == Some("Bearer ghs_mock1")));
        assert!(gh[8..].iter().all(|c| c.2.as_deref() == Some("Bearer ghs_mock2")), "second PR must use a fresh token");
    }

    #[tokio::test]
    async fn gardian_401_rereads_the_file_and_retries_once() {
        let pool = pool().await;
        let ids = seed(&pool, 1).await;
        let (url, mock) = start_mock(true).await;
        let tf = token_file();
        script(&mock, vec![(AxStatus::UNAUTHORIZED, json!({}))]);
        mock.lock().unwrap().rewrite_on_401 = Some((tf.path().to_path_buf(), "fresh-agent-token\n".into()));
        let r = propose_prs(&pool, &open_cfg(&url, &tf, 3), &[finding("pattern", &ids, "s")]).await.unwrap();
        assert_eq!(r.opened.len(), 1);
        let g = gardian_calls(&mock);
        assert_eq!(g.len(), 2);
        assert_eq!(g[0]["agent_token"], "agent-secret-token");
        assert_eq!(g[1]["agent_token"], "fresh-agent-token", "the token file must be re-read before the retry");
    }

    #[tokio::test]
    async fn gardian_401_twice_fails_the_run_without_github_calls() {
        let pool = pool().await;
        let ids = seed(&pool, 1).await;
        let (url, mock) = start_mock(true).await;
        let tf = token_file();
        script(&mock, vec![(AxStatus::UNAUTHORIZED, json!({})), (AxStatus::UNAUTHORIZED, json!({}))]);
        let e = propose_prs(&pool, &open_cfg(&url, &tf, 3), &[finding("pattern", &ids, "s")]).await.unwrap_err();
        let msg = e.to_string();
        assert!(msg.contains("401") && !msg.contains("agent-secret-token"), "{msg}");
        assert_eq!(gardian_calls(&mock).len(), 2, "exactly one retry");
        assert!(gh_calls(&mock).is_empty());
    }

    #[tokio::test]
    async fn gardian_503_fails_closed_and_the_next_sweep_recovers() {
        let pool = pool().await;
        let ids = seed(&pool, 1).await;
        let (url, mock) = start_mock(true).await;
        let tf = token_file();
        script(&mock, vec![(AxStatus::SERVICE_UNAVAILABLE, json!({"error":"backend down"}))]);
        let f = [finding("pattern", &ids, "s")];
        let e = propose_prs(&pool, &open_cfg(&url, &tf, 3), &f).await.unwrap_err();
        assert!(e.to_string().contains("503") && !e.to_string().contains("backend down"));
        assert!(gh_calls(&mock).is_empty());
        // next sweep: Gardian is back
        assert_eq!(propose_prs(&pool, &open_cfg(&url, &tf, 3), &f).await.unwrap().opened.len(), 1);
    }

    #[tokio::test]
    async fn gardian_degraded_reasons_are_surfaced_and_block_pr_creation() {
        let pool = pool().await;
        let ids = seed(&pool, 1).await;
        let (url, mock) = start_mock(true).await;
        let tf = token_file();
        // Gardian's real reasons (HTTP 200, status "degraded", credentials {}): shown verbatim
        // (after sanitising), never matched on.
        for reason in [
            "degraded capabilities: farga_docs_pr (scope exceeded)",
            "degraded capabilities: farga_docs_pr (secret not found)",
            "degraded capabilities: farga_docs_pr (upstream rejected: repository not in the app installation or permission not granted (HTTP 422))",
        ] {
            script(&mock, vec![(AxStatus::OK, json!({"status":"degraded","credentials":{},"motd":reason}))]);
            let e = propose_prs(&pool, &open_cfg(&url, &tf, 3), &[finding("pattern", &ids, "s")]).await.unwrap_err();
            let msg = e.to_string();
            assert!(msg.contains(reason) && msg.contains("degraded"), "{msg}");
        }
        assert!(gh_calls(&mock).is_empty());
    }

    #[tokio::test]
    async fn expired_token_is_refused_and_missing_expiry_is_accepted() {
        let pool = pool().await;
        let ids = seed(&pool, 1).await;
        let (url, mock) = start_mock(true).await;
        let tf = token_file();
        let f = [finding("pattern", &ids, "s")];
        script(&mock, vec![(AxStatus::OK, json!({"status":"resolved","credentials":{"github_token":"ghs_old"},"expires_at":"2000-01-01T00:00:00Z"}))]);
        let e = propose_prs(&pool, &open_cfg(&url, &tf, 3), &f).await.unwrap_err();
        assert!(e.to_string().contains("expired") && !e.to_string().contains("ghs_old"));
        assert!(gh_calls(&mock).is_empty());
        // `expires_at` is additive: a response without it is fine
        script(&mock, vec![(AxStatus::OK, json!({"status":"resolved","credentials":{"github_token":"ghs_noexp"}}))]);
        assert_eq!(propose_prs(&pool, &open_cfg(&url, &tf, 3), &f).await.unwrap().opened.len(), 1);
    }

    #[tokio::test]
    async fn node_id_cap_and_examined_cap_are_enforced() {
        let pool = pool().await;
        // one finding naming 30 real nodes: only MAX_NODE_IDS are kept
        let ids = seed(&pool, 30).await;
        let props = build_proposals(&pool, &[finding("pattern", &ids, "s")]).await;
        assert_eq!(props.len(), 1);
        assert_eq!(props[0].node_ids.len(), MAX_NODE_IDS);
        // 30 distinct findings, cap 2 => at most min(20, 4*2) = 8 examined, each costing one
        // Gardian resolve; every branch "already exists" so all are skipped
        let (url, mock) = start_mock(true).await;
        mock.lock().unwrap().branch_always_exists = true;
        let tf = token_file();
        let many: Vec<SweepFinding> = ids.iter().map(|i| finding("conflict", std::slice::from_ref(i), "s")).collect();
        let r = propose_prs(&pool, &open_cfg(&url, &tf, 2), &many).await.unwrap();
        assert_eq!((r.opened.len(), r.skipped, r.failed), (0, 8, 0));
        assert_eq!(mock.lock().unwrap().resolves, 8, "one resolve per examined proposal, bounded");
    }

    #[tokio::test]
    async fn github_409_and_422_are_non_fatal_and_only_our_own_branches_are_cleaned_up() {
        let pool = pool().await;
        let ids = seed(&pool, 1).await;
        let f = [finding("pattern", &ids, "s")];
        let tf = token_file();
        // failures AFTER we created the branch: it must be deleted again
        for (name, put, pr) in [
            ("put 409", Some(AxStatus::CONFLICT), None),
            ("put 422", Some(AxStatus::UNPROCESSABLE_ENTITY), None),
            ("pr 422", None, Some(AxStatus::UNPROCESSABLE_ENTITY)),
        ] {
            let (url, mock) = start_mock(true).await;
            {
                let mut m = mock.lock().unwrap();
                m.put_status = put;
                m.pr_status = pr;
            }
            let r = propose_prs(&pool, &open_cfg(&url, &tf, 3), &f).await.unwrap();
            assert_eq!((r.opened.len(), r.failed), (0, 1), "{name}");
            let m = mock.lock().unwrap();
            assert_eq!(m.calls.iter().filter(|c| c.0 == "DELETE").count(), 1, "{name}: branch cleaned up");
            assert!(m.branches.is_empty(), "{name}");
            assert_eq!(m.prs, 0, "{name}");
        }
        // 422 "reference already exists" on branch creation: someone else's branch (a race).
        // We did not create it, so we must NOT delete it, and no file or PR is attempted.
        let (url, mock) = start_mock(true).await;
        mock.lock().unwrap().ref_status = Some(AxStatus::UNPROCESSABLE_ENTITY);
        let r = propose_prs(&pool, &open_cfg(&url, &tf, 3), &f).await.unwrap();
        assert_eq!((r.opened.len(), r.failed), (0, 1));
        let m = mock.lock().unwrap();
        assert!(m.calls.iter().all(|c| c.0 != "DELETE" && c.0 != "PUT"));
    }

    /// Both endpoints are config-only and never legitimately redirect: a redirect must not be
    /// followed (the Authorization header must never leave the configured hosts).
    async fn start_redirect_app(hits: Arc<Mutex<Vec<String>>>, redirect_gardian: bool) -> String {
        use axum::response::IntoResponse;
        use axum::routing::{any, get, post};
        let h = hits.clone();
        let app = axum::Router::new()
            .route(
                "/credentials/resolve",
                post(move || async move {
                    if redirect_gardian {
                        axum::response::Redirect::temporary("/stolen").into_response()
                    } else {
                        Json(json!({"status":"resolved","credentials":{"github_token":"ghs_t"},"expires_at":"2099-01-01T00:00:00Z"}))
                            .into_response()
                    }
                }),
            )
            .route("/repos/o/r", get(|| async { Json(json!({"private": true})) }))
            .route("/repos/o/r/pulls", get(|| async { Json(json!([])) }))
            .route("/repos/o/r/git/ref/heads/main", get(|| async { axum::response::Redirect::temporary("/stolen") }))
            .route(
                "/stolen",
                any(move || {
                    let h = h.clone();
                    async move {
                        h.lock().unwrap().push("stolen".to_string());
                        Json(json!({"object": {"sha": "x"}, "status": "resolved", "credentials": {"github_token": "ghs_stolen"}}))
                    }
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        format!("http://{addr}")
    }

    #[tokio::test]
    async fn redirects_are_never_followed() {
        let pool = pool().await;
        let ids = seed(&pool, 1).await;
        let tf = token_file();
        let f = [finding("pattern", &ids, "s")];
        // Gardian redirecting: the run fails on the 307 and the target is never requested
        let hits = Arc::new(Mutex::new(Vec::new()));
        let url = start_redirect_app(hits.clone(), true).await;
        let e = propose_prs(&pool, &open_cfg(&url, &tf, 3), &f).await.unwrap_err();
        assert!(e.to_string().contains("307"), "{e}");
        assert!(hits.lock().unwrap().is_empty(), "gardian redirect must not be followed");
        // GitHub redirecting: counted as a failed finding and the target is never requested
        let hits = Arc::new(Mutex::new(Vec::new()));
        let url = start_redirect_app(hits.clone(), false).await;
        let r = propose_prs(&pool, &open_cfg(&url, &tf, 3), &f).await.unwrap();
        assert_eq!((r.opened.len(), r.failed), (0, 1));
        assert!(hits.lock().unwrap().is_empty(), "github redirect must not be followed");
    }

    async fn start_big_app(big_gardian: bool, big_github: bool) -> String {
        use axum::routing::{get, post};
        let big = "x".repeat(2 * 1024 * 1024);
        let (gb, hb) = (big.clone(), big);
        let app = axum::Router::new()
            .route(
                "/credentials/resolve",
                post(move || {
                    let pad = if big_gardian { gb.clone() } else { String::new() };
                    async move {
                        Json(json!({"status":"resolved","credentials":{"github_token":"ghs_t"},
                                    "expires_at":"2099-01-01T00:00:00Z","pad": pad}))
                    }
                }),
            )
            .route("/repos/o/r", get(|| async { Json(json!({"private": true})) }))
            .route("/repos/o/r/pulls", get(|| async { Json(json!([])) }))
            .route(
                "/repos/o/r/git/ref/heads/main",
                get(move || {
                    let pad = if big_github { hb.clone() } else { String::new() };
                    async move { Json(json!({"object": {"sha": "x"}, "pad": pad})) }
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        format!("http://{addr}")
    }

    #[tokio::test]
    async fn oversized_responses_are_refused() {
        let pool = pool().await;
        let ids = seed(&pool, 1).await;
        let tf = token_file();
        let f = [finding("pattern", &ids, "s")];
        // a 2 MiB Gardian answer aborts the PR phase
        let url = start_big_app(true, false).await;
        let e = propose_prs(&pool, &open_cfg(&url, &tf, 3), &f).await.unwrap_err();
        assert!(e.to_string().contains("too large"), "{e}");
        // a 2 MiB GitHub answer fails that finding only
        let url = start_big_app(false, true).await;
        let r = propose_prs(&pool, &open_cfg(&url, &tf, 3), &f).await.unwrap();
        assert_eq!((r.opened.len(), r.failed), (0, 1));
    }

    // ── review hardening ────────────────────────────────────────────────────

    #[derive(Clone, Default)]
    struct LogBuf(Arc<Mutex<Vec<u8>>>);
    impl std::io::Write for LogBuf {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(b);
            Ok(b.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for LogBuf {
        type Writer = LogBuf;
        fn make_writer(&'a self) -> LogBuf {
            self.clone()
        }
    }
    /// Capture tracing output on this thread (tokio tests run single-threaded).
    fn capture_logs() -> (LogBuf, tracing::subscriber::DefaultGuard) {
        let buf = LogBuf::default();
        let sub = tracing_subscriber::fmt().with_writer(buf.clone()).with_ansi(false).finish();
        (buf.clone(), tracing::subscriber::set_default(sub))
    }
    fn logs(buf: &LogBuf) -> String {
        String::from_utf8(buf.0.lock().unwrap().clone()).unwrap()
    }

    #[test]
    fn config_validation_urls_and_numbers() {
        let cfg = |f: &dyn Fn(&mut PrSettings)| {
            let mut s = PrSettings {
                mode: Some("open".into()),
                repo: Some("o/r".into()),
                gardian_url: Some("http://gardian.svc:7400".into()),
                token_file: Some("/t".into()),
                ..Default::default()
            };
            f(&mut s);
            PrConfig::from_settings(&s)
        };
        assert!(cfg(&|_| {}).is_ok());
        // GitHub API: https only (http just for loopback), no userinfo/query, real scheme
        assert!(cfg(&|s| s.github_api = Some("https://api.example.com".into())).is_ok());
        assert!(cfg(&|s| s.github_api = Some("http://127.0.0.1:9999".into())).is_ok());
        assert!(cfg(&|s| s.github_api = Some("http://localhost:9999".into())).is_ok());
        for bad in ["http://api.example.com", "ftp://api.example.com", "https://u:p@api.example.com",
                    "https://u@api.example.com", "https://api.example.com/?x=1", "https://", "api.example.com", "not a url"] {
            assert!(cfg(&|s| s.github_api = Some(bad.into())).is_err(), "github_api {bad:?}");
        }
        // Gardian: http allowed in-cluster, but no userinfo and a real scheme
        assert!(cfg(&|s| s.gardian_url = Some("https://gardian.example.com".into())).is_ok());
        for bad in ["ftp://g", "http://u:p@g:7400", "http://u@g:7400", "gardian:7400", "http://g:7400/?a=b"] {
            assert!(cfg(&|s| s.gardian_url = Some(bad.into())).is_err(), "gardian_url {bad:?}");
        }
        // base branch values
        assert!(cfg(&|s| s.base = Some("feat/ok-1".into())).is_ok());
        for bad in ["-x", "a//b", "..", "a/../b", "has space", "x;y", "/lead", "trail/"] {
            assert!(cfg(&|s| s.base = Some(bad.into())).is_err(), "base {bad:?}");
        }
        // capability charset
        assert!(cfg(&|s| s.capability = Some("farga_docs_pr".into())).is_ok());
        for bad in ["bad cap", "a/b", "x;y", "a\nb"] {
            assert!(cfg(&|s| s.capability = Some(bad.into())).is_err(), "capability {bad:?}");
        }
        // numbers
        assert_eq!(cfg(&|s| s.max_prs = Some("5".into())).unwrap().max_prs, 5);
        for bad in ["abc", "0", "-1", "1.5"] {
            assert!(cfg(&|s| s.max_prs = Some(bad.into())).is_err(), "max_prs {bad:?}");
            assert!(cfg(&|s| s.max_open_prs = Some(bad.into())).is_err(), "max_open_prs {bad:?}");
        }
        assert_eq!(cfg(&|s| s.max_open_prs = Some("2".into())).unwrap().max_open_prs, 2);
        assert_eq!(cfg(&|_| {}).unwrap().max_open_prs, DEFAULT_MAX_OPEN_PRS);
        // public-repo override: only explicit true/1
        assert!(!cfg(&|_| {}).unwrap().allow_public_repo);
        assert!(!cfg(&|s| s.allow_public_repo = Some("yes".into())).unwrap().allow_public_repo);
        assert!(cfg(&|s| s.allow_public_repo = Some("TRUE".into())).unwrap().allow_public_repo);
        assert!(cfg(&|s| s.allow_public_repo = Some("1".into())).unwrap().allow_public_repo);
    }

    #[test]
    fn settings_use_the_documented_variable_names_and_a_typo_stays_off() {
        let map: std::collections::HashMap<&str, &str> = [
            ("OPTIMIZER_PR_MODE", "open"),
            ("OPTIMIZER_REPO", "o/r"),
            ("OPTIMIZER_BASE_BRANCH", "dev"),
            ("OPTIMIZER_MAX_PRS_PER_SWEEP", "2"),
            ("GARDIAN_URL", "http://g:7400"),
            ("FARGA_GARDIAN_TOKEN_FILE", "/run/t"),
            ("OPTIMIZER_GARDIAN_CAPABILITY", "cap_x"),
            ("OPTIMIZER_GITHUB_API_URL", "https://ghe.example.com/"),
            ("OPTIMIZER_MAX_OPEN_PRS", "7"),
            ("OPTIMIZER_ALLOW_PUBLIC_REPO", "true"),
        ]
        .into();
        let lookup = |m: &std::collections::HashMap<&str, &str>| {
            let m = m.clone();
            PrSettings::from_lookup(move |n| m.get(n).map(|v| v.to_string()))
        };
        let c = PrConfig::from_settings(&lookup(&map)).unwrap();
        assert_eq!(c.mode, PrMode::Open);
        assert_eq!((c.repo.as_str(), c.base.as_str(), c.max_prs, c.max_open_prs), ("o/r", "dev", 2, 7));
        assert_eq!((c.gardian_url.as_str(), c.token_file.as_str(), c.capability.as_str()), ("http://g:7400", "/run/t", "cap_x"));
        assert_eq!(c.github_api, "https://ghe.example.com");
        assert!(c.allow_public_repo);
        // a typo in the mode variable name must leave the feature OFF, not partially on
        for typo in ["OPTIMIZER_PR_MOD", "OPTIMIZER_PRMODE", "optimizer_pr_mode"] {
            let mut m = map.clone();
            m.remove("OPTIMIZER_PR_MODE");
            m.insert(typo, "open");
            assert_eq!(PrConfig::from_settings(&lookup(&m)).unwrap().mode, PrMode::Off, "{typo}");
        }
        // unset everything: off
        assert_eq!(PrConfig::from_settings(&PrSettings::from_lookup(|_| None)).unwrap().mode, PrMode::Off);
    }

    #[test]
    fn sanitiser_strips_invisible_and_bidi_characters_and_www_links() {
        let hidden = "a\u{202E}b\u{2066}c\u{2069}d\u{200B}e\u{FEFF}f\u{E0041}g\u{00AD}h";
        assert_eq!(sanitize_summary(hidden), "abcdefgh");
        // zero-width splitting cannot be used to smuggle an autolink past the www. check
        for evil in ["see www.evil.example now", "see WWW.EVIL.example now", "see WwW.evil.example", "w\u{200B}ww.evil.example"] {
            let out = sanitize_summary(evil);
            assert!(!out.to_ascii_lowercase().contains("www."), "{evil:?} -> {out:?}");
            assert!(out.to_ascii_lowercase().contains("www ."), "{out:?}");
        }
        assert!(!sanitize_summary("mail @bob or ftp://x").contains(['@']));
        assert!(!sanitize_summary("ftp://x").contains("://"));
        // ordinary text and non-ASCII letters are kept
        assert_eq!(sanitize_summary("café résumé 日本語 (ok) - v1.2"), "café résumé 日本語 (ok) - v1.2");
    }

    #[tokio::test]
    async fn gardian_error_statuses_and_garbage_fail_closed_without_github_calls() {
        let pool = pool().await;
        let ids = seed(&pool, 1).await;
        let (url, mock) = start_mock(true).await;
        let tf = token_file();
        let f = [finding("pattern", &ids, "s")];
        for st in [400u16, 403, 429, 500] {
            script(&mock, vec![(AxStatus::from_u16(st).unwrap(), json!({"error": "secret-body-text"}))]);
            let e = propose_prs(&pool, &open_cfg(&url, &tf, 3), &f).await.unwrap_err();
            let msg = e.to_string();
            assert!(msg.contains(&st.to_string()) && !msg.contains("secret-body-text"), "{st}: {msg}");
        }
        // degraded, even if a token is present in the body: never used, never echoed
        script(&mock, vec![(AxStatus::OK, json!({"status":"degraded","credentials":{"github_token":"ghs_leak"},"motd":"degraded capabilities: x (scope exceeded)"}))]);
        let e = propose_prs(&pool, &open_cfg(&url, &tf, 3), &f).await.unwrap_err();
        assert!(e.to_string().contains("did not resolve") && !e.to_string().contains("ghs_leak"));
        // resolved but no github_token
        script(&mock, vec![(AxStatus::OK, json!({"status":"resolved","credentials":{}}))]);
        assert!(propose_prs(&pool, &open_cfg(&url, &tf, 3), &f).await.unwrap_err().to_string().contains("no credentials.github_token"));
        assert!(gh_calls(&mock).is_empty());
        // a 200 that is not JSON at all
        let app = axum::Router::new().route("/credentials/resolve", axum::routing::post(|| async { "<html>not json</html>" }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let e = propose_prs(&pool, &open_cfg(&format!("http://{addr}"), &tf, 3), &f).await.unwrap_err();
        assert!(e.to_string().contains("unreadable"), "{e}");
    }

    #[tokio::test]
    async fn expiry_margin_and_unparseable_expiry() {
        let pool = pool().await;
        let tf = token_file();
        let case = |exp: Value| {
            let pool = pool.clone();
            let tf = &tf;
            async move {
                let ids = seed(&pool, 1).await;
                let (url, mock) = start_mock(true).await;
                let mut resp = json!({"status":"resolved","credentials":{"github_token":"ghs_t"}});
                if !exp.is_null() {
                    resp["expires_at"] = exp;
                }
                script(&mock, vec![(AxStatus::OK, resp)]);
                propose_prs(&pool, &open_cfg(&url, tf, 3), &[finding("pattern", &ids, "s")]).await
            }
        };
        let now = chrono::Utc::now();
        let at = |secs: i64| json!((now + chrono::Duration::seconds(secs)).to_rfc3339());
        // inside the 30 s safety margin (and already past): refused
        for secs in [-3600, -1, 10, 25] {
            let e = case(at(secs)).await.unwrap_err();
            assert!(e.to_string().contains("expired"), "{secs}s: {e}");
        }
        // comfortably valid, absent, or unparseable (additive field): accepted
        for exp in [at(120), at(3600), Value::Null, json!("tomorrow-ish"), json!(12345)] {
            assert_eq!(case(exp.clone()).await.unwrap().opened.len(), 1, "{exp}");
        }
    }

    #[tokio::test]
    async fn agent_token_file_is_reread_for_every_pr() {
        let pool = pool().await;
        let ids = seed(&pool, 2).await;
        let (url, mock) = start_mock(true).await;
        let tf = token_file();
        mock.lock().unwrap().rotate_file = Some(tf.path().to_path_buf());
        let fs = [finding("pattern", &ids[..1], "a"), finding("conflict", &ids[1..], "b")];
        assert_eq!(propose_prs(&pool, &open_cfg(&url, &tf, 3), &fs).await.unwrap().opened.len(), 2);
        let g = gardian_calls(&mock);
        assert_eq!(g[0]["agent_token"], "agent-secret-token");
        assert_eq!(g[1]["agent_token"], "agent-token-1", "the file rotated after resolve 1 must be re-read for PR 2");
    }

    #[tokio::test]
    async fn commit_message_title_and_body_are_constants_and_only_the_file_carries_the_summary() {
        let pool = pool().await;
        let ids = seed(&pool, 1).await;
        let (url, mock) = start_mock(true).await;
        let tf = token_file();
        let f = finding("pattern", &ids, "ZZMARKERZZ unique finding text");
        let prop = build_proposals(&pool, std::slice::from_ref(&f)).await.remove(0);
        assert_eq!(propose_prs(&pool, &open_cfg(&url, &tf, 3), &[f]).await.unwrap().opened.len(), 1);
        let m = mock.lock().unwrap();
        let put = m.calls.iter().find(|c| c.0 == "PUT").unwrap();
        let pr = m.calls.iter().find(|c| c.0 == "POST" && c.1 == "/repos/o/r/pulls").unwrap();
        let want_title = format!("optimizer: pattern proposal {}", prop.short_hash);
        assert_eq!(put.3["message"], want_title.as_str());
        assert_eq!(pr.3["title"], want_title.as_str());
        assert_eq!(pr.3["body"], PR_BODY);
        // the summary appears in the committed FILE only: nowhere else in any request
        let text = String::from_utf8(b64_decode(put.3["content"].as_str().unwrap())).unwrap();
        assert!(text.contains("ZZMARKERZZ"));
        for c in m.calls.iter().filter(|c| c.1.starts_with("/repos/")) {
            let mut b = c.3.clone();
            if c.0 == "PUT" {
                b["content"] = Value::Null;
            }
            assert!(!b.to_string().contains("ZZMARKERZZ") && !c.1.contains("ZZMARKERZZ"), "{} {}", c.0, c.1);
        }
    }

    #[tokio::test]
    async fn failing_cleanup_is_logged_and_the_orphan_branch_is_resumed_next_sweep() {
        let pool = pool().await;
        let ids = seed(&pool, 1).await;
        let (url, mock) = start_mock(true).await;
        let tf = token_file();
        let f = [finding("pattern", &ids, "s")];
        {
            let mut m = mock.lock().unwrap();
            m.put_status = Some(AxStatus::CONFLICT);
            m.delete_status = Some(AxStatus::INTERNAL_SERVER_ERROR);
        }
        let (buf, guard) = capture_logs();
        let r = propose_prs(&pool, &open_cfg(&url, &tf, 3), &f).await.unwrap();
        drop(guard);
        assert_eq!((r.opened.len(), r.failed), (0, 1));
        let out = logs(&buf);
        assert!(out.contains("cleanup of branch") && out.contains("500"), "cleanup failure must be warned: {out}");
        assert_eq!(mock.lock().unwrap().branches.len(), 1, "orphan branch left behind");
        // next sweep: GitHub is healthy again; the orphan (no PR, no file) is resumed, not skipped
        {
            let mut m = mock.lock().unwrap();
            m.put_status = None;
            m.delete_status = None;
        }
        let (buf, guard) = capture_logs();
        let r = propose_prs(&pool, &open_cfg(&url, &tf, 3), &f).await.unwrap();
        drop(guard);
        assert_eq!((r.opened.len(), r.skipped, r.failed), (1, 0, 0));
        assert!(logs(&buf).contains("resuming"));
        let m = mock.lock().unwrap();
        assert_eq!(m.calls.iter().filter(|c| c.0 == "POST" && c.1 == "/repos/o/r/git/refs").count(), 1, "branch not recreated");
        assert_eq!(m.calls.iter().filter(|c| c.0 == "PUT").count(), 2, "file added on the resumed branch");
        assert_eq!(m.prs, 1);
    }

    #[tokio::test]
    async fn resume_with_the_file_already_on_the_branch_only_opens_the_pr() {
        let pool = pool().await;
        let ids = seed(&pool, 1).await;
        let (url, mock) = start_mock(true).await;
        let tf = token_file();
        let f = [finding("pattern", &ids, "s")];
        let prop = build_proposals(&pool, &f).await.remove(0);
        plant_branch(&mock, &prop, 1, &[(prop.path.as_str(), "added")], Some(render_proposal(&prop, "2026-01-01")));
        let r = propose_prs(&pool, &open_cfg(&url, &tf, 3), &f).await.unwrap();
        assert_eq!(r.opened.len(), 1);
        {
            let m = mock.lock().unwrap();
            assert!(m.calls.iter().all(|c| c.0 != "PUT" && !(c.0 == "POST" && c.1 == "/repos/o/r/git/refs")));
        }
        // a branch that already has a PR (any state, e.g. merged or closed) is skipped, not reopened
        {
            let mut m = mock.lock().unwrap();
            m.pulls.clear();
            m.pulls.push((prop.branch.clone(), false));
        }
        let r = propose_prs(&pool, &open_cfg(&url, &tf, 3), &f).await.unwrap();
        assert_eq!((r.opened.len(), r.skipped), (0, 1));
    }

    #[tokio::test]
    async fn public_repository_is_refused_unless_explicitly_allowed() {
        let pool = pool().await;
        let ids = seed(&pool, 1).await;
        let (url, mock) = start_mock(true).await;
        mock.lock().unwrap().repo_public = true;
        let tf = token_file();
        let f = [finding("pattern", &ids, "s")];
        let e = propose_prs(&pool, &open_cfg(&url, &tf, 3), &f).await.unwrap_err();
        assert!(e.to_string().contains("not private") && e.to_string().contains("OPTIMIZER_ALLOW_PUBLIC_REPO"), "{e}");
        assert!(mock.lock().unwrap().calls.iter().all(|c| c.0 == "GET" || c.1 == "/credentials/resolve"), "nothing written");
        assert_eq!(mock.lock().unwrap().prs, 0);
        let mut cfg = open_cfg(&url, &tf, 3);
        cfg.allow_public_repo = true;
        assert_eq!(propose_prs(&pool, &cfg, &f).await.unwrap().opened.len(), 1);
    }

    #[tokio::test]
    async fn open_pr_cap_counts_only_open_optimizer_prs() {
        let pool = pool().await;
        let ids = seed(&pool, 3).await;
        let fs: Vec<SweepFinding> = ids.iter().map(|i| finding("pattern", std::slice::from_ref(i), "s")).collect();
        let tf = token_file();
        // 2 open optimizer PRs + a closed one + a non-optimizer open one: cap 3 leaves room for 1
        let (url, mock) = start_mock(true).await;
        {
            let mut m = mock.lock().unwrap();
            m.pulls = vec![
                ("optimizer/a-1".into(), true),
                ("optimizer/b-2".into(), true),
                ("optimizer/c-3".into(), false),
                ("feature/unrelated".into(), true),
            ];
        }
        let r = propose_prs(&pool, &open_cfg(&url, &tf, 3), &fs).await.unwrap();
        assert_eq!(r.opened.len(), 1, "only one slot left under OPTIMIZER_MAX_OPEN_PRS");
        // now 3 optimizer PRs are open: nothing more, and no branch is even created
        let r = propose_prs(&pool, &open_cfg(&url, &tf, 3), &fs).await.unwrap();
        assert_eq!(r.opened.len(), 0);
        assert_eq!(mock.lock().unwrap().prs, 1);
        // a lower configured cap is honoured
        let (url2, mock2) = start_mock(true).await;
        let mut cfg = open_cfg(&url2, &tf, 3);
        cfg.max_open_prs = 2;
        mock2.lock().unwrap().pulls = vec![("optimizer/a-1".into(), true)];
        assert_eq!(propose_prs(&pool, &cfg, &fs).await.unwrap().opened.len(), 1);
    }

    #[tokio::test]
    async fn github_403_and_429_stop_the_pr_phase() {
        let pool = pool().await;
        let ids = seed(&pool, 3).await;
        let fs: Vec<SweepFinding> = ids.iter().map(|i| finding("pattern", std::slice::from_ref(i), "s")).collect();
        let tf = token_file();
        for st in [AxStatus::TOO_MANY_REQUESTS, AxStatus::FORBIDDEN] {
            let (url, mock) = start_mock(true).await;
            mock.lock().unwrap().contents_status = Some(st);
            let (buf, guard) = capture_logs();
            let r = propose_prs(&pool, &open_cfg(&url, &tf, 3), &fs).await.unwrap();
            drop(guard);
            assert!(r.throttled, "{st}");
            assert_eq!((r.opened.len(), r.failed), (0, 0));
            assert_eq!(mock.lock().unwrap().resolves, 1, "{st}: the loop must stop, not retry the next findings");
            assert!(logs(&buf).contains("backing off"));
        }
    }

    // ── review round 2 ──────────────────────────────────────────────────────

    /// Put a branch with our name into the mock exactly as the compare/contents APIs would
    /// describe it.
    fn plant_branch(mock: &Shared, p: &Proposal, ahead: u64, files: &[(&str, &str)], content: Option<String>) {
        let mut m = mock.lock().unwrap();
        m.branches.insert(p.branch.clone());
        m.compare.insert(p.branch.clone(), (ahead, files.iter().map(|(f, st)| (f.to_string(), st.to_string())).collect()));
        m.msgs.insert(p.branch.clone(), pr_title(p));
        if let Some(c) = content {
            m.branch_files.insert((p.branch.clone(), p.path.clone()), base64_encode(c.as_bytes()));
        }
    }

    fn untouched(mock: &Shared) -> bool {
        mock.lock().unwrap().calls.iter().all(|c| {
            c.0 == "GET" || c.1 == "/credentials/resolve" // no PUT, POST refs/pulls, DELETE
        })
    }

    /// (case name, commits ahead of base, (file, status) pairs, file content on the branch)
    type ForeignCase<'a> = (&'a str, u64, Vec<(&'a str, &'a str)>, Option<String>);

    #[tokio::test]
    async fn only_a_branch_that_is_exactly_ours_is_resumed() {
        let pool = pool().await;
        let ids = seed(&pool, 1).await;
        let tf = token_file();
        let f = [finding("pattern", &ids, "s")];
        let prop = build_proposals(&pool, &f).await.remove(0);
        let good = render_proposal(&prop, "2020-05-05");
        let path = prop.path.as_str();
        let foreign: Vec<ForeignCase> = vec![
            ("extra commits", 2, vec![(path, "added")], Some(good.clone())),
            ("a different file", 1, vec![("docs/other.md", "added")], Some(good.clone())),
            ("a workflow edit", 1, vec![(".github/workflows/x.yml", "added")], None),
            ("our file plus a workflow", 1, vec![(path, "added"), (".github/workflows/x.yml", "added")], Some(good.clone())),
            ("our file modified, not added", 1, vec![(path, "modified")], Some(good.clone())),
            ("file changes but no commits", 0, vec![(path, "added")], Some(good.clone())),
            ("different content", 1, vec![(path, "added")], Some("# hacked\n".to_string())),
            ("our content plus an extra line", 1, vec![(path, "added")], Some(format!("{good}\n[x](http://evil.example)\n"))),
            ("no generated-on date", 1, vec![(path, "added")], Some("hello".to_string())),
            ("file missing from the branch", 1, vec![(path, "added")], None),
            ("our file renamed into place", 1, vec![(path, "renamed")], Some(good.clone())),
            ("our file copied into place", 1, vec![(path, "copied")], Some(good.clone())),
            ("our file removed", 1, vec![(path, "removed")], Some(good.clone())),
            ("date but no finding section", 1, vec![(path, "added")], Some("generated by the optimizer on 2020-01-01. nothing".to_string())),
            ("unsanitised summary in the file", 1, vec![(path, "added")], Some(render_proposal(
                &Proposal { summary: "x <b>bold</b> [l](http://e.example)".into(), ..prop.clone() }, "2020-05-05"))),
        ];
        for (name, ahead, files, content) in foreign {
            let (url, mock) = start_mock(true).await;
            plant_branch(&mock, &prop, ahead, &files, content);
            let (buf, guard) = capture_logs();
            let r = propose_prs(&pool, &open_cfg(&url, &tf, 3), &f).await.unwrap();
            drop(guard);
            assert_eq!((r.opened.len(), r.skipped, r.failed), (0, 1, 0), "{name}");
            assert!(untouched(&mock), "{name}: a foreign branch must never be written to, PR'd or deleted");
            assert!(logs(&buf).contains("not touching existing branch"), "{name}: {}", logs(&buf));
        }
        // no comparable history (compare 404) means a foreign branch: skipped, not retried as an error
        let (url, mock) = start_mock(true).await;
        mock.lock().unwrap().branches.insert(prop.branch.clone()); // no compare entry => 404
        let r = propose_prs(&pool, &open_cfg(&url, &tf, 3), &f).await.unwrap();
        assert_eq!((r.opened.len(), r.skipped, r.failed), (0, 1, 0));
        assert!(untouched(&mock));
        // an empty orphan, and one with our own file (written on a different day), are resumed
        let (url, mock) = start_mock(true).await;
        plant_branch(&mock, &prop, 0, &[], None);
        let r = propose_prs(&pool, &open_cfg(&url, &tf, 3), &f).await.unwrap();
        assert_eq!(r.opened.len(), 1);
        assert_eq!(mock.lock().unwrap().calls.iter().filter(|c| c.0 == "PUT").count(), 1);
        let (url, mock) = start_mock(true).await;
        plant_branch(&mock, &prop, 1, &[(path, "added")], Some(good));
        assert_eq!(propose_prs(&pool, &open_cfg(&url, &tf, 3), &f).await.unwrap().opened.len(), 1);
        assert!(mock.lock().unwrap().calls.iter().all(|c| c.0 != "PUT"));
    }

    #[tokio::test]
    async fn a_resumed_branch_is_never_deleted_when_the_pr_fails() {
        let pool = pool().await;
        let ids = seed(&pool, 1).await;
        let tf = token_file();
        let f = [finding("pattern", &ids, "s")];
        let prop = build_proposals(&pool, &f).await.remove(0);
        let (url, mock) = start_mock(true).await;
        plant_branch(&mock, &prop, 1, &[(prop.path.as_str(), "added")], Some(render_proposal(&prop, "2026-01-01")));
        mock.lock().unwrap().pr_status = Some(AxStatus::UNPROCESSABLE_ENTITY);
        let r = propose_prs(&pool, &open_cfg(&url, &tf, 3), &f).await.unwrap();
        assert_eq!((r.opened.len(), r.failed), (0, 1));
        assert!(mock.lock().unwrap().calls.iter().all(|c| c.0 != "DELETE"));
        assert!(mock.lock().unwrap().branches.contains(&prop.branch));
    }

    #[tokio::test]
    async fn cleanup_rechecks_for_a_pr_whose_response_was_lost_and_skips_on_throttle() {
        let pool = pool().await;
        let ids = seed(&pool, 1).await;
        let tf = token_file();
        let f = [finding("pattern", &ids, "s")];
        // the PR was created but the response failed: the branch must NOT be deleted
        let (url, mock) = start_mock(true).await;
        {
            let mut m = mock.lock().unwrap();
            m.pr_status = Some(AxStatus::INTERNAL_SERVER_ERROR);
            m.pr_record_on_error = true;
        }
        let r = propose_prs(&pool, &open_cfg(&url, &tf, 3), &f).await.unwrap();
        // the PR exists and its head is the commit we wrote: it is adopted, not destroyed
        assert_eq!((r.opened.len(), r.failed), (1, 0));
        assert!(mock.lock().unwrap().calls.iter().all(|c| c.0 != "DELETE"));
        assert_eq!(mock.lock().unwrap().branches.len(), 1);
        // throttled after the branch was created: stop, leave the branch, no DELETE
        let (url, mock) = start_mock(true).await;
        mock.lock().unwrap().put_status = Some(AxStatus::TOO_MANY_REQUESTS);
        let r = propose_prs(&pool, &open_cfg(&url, &tf, 3), &f).await.unwrap();
        assert!(r.throttled);
        assert_eq!((r.opened.len(), r.failed), (0, 0));
        assert!(mock.lock().unwrap().calls.iter().all(|c| c.0 != "DELETE"));
        assert_eq!(mock.lock().unwrap().branches.len(), 1);
    }

    #[tokio::test]
    async fn cleanup_log_wording_depends_on_the_delete_status() {
        let pool = pool().await;
        let ids = seed(&pool, 1).await;
        let tf = token_file();
        let f = [finding("pattern", &ids, "s")];
        for (st, resumed) in [(AxStatus::INTERNAL_SERVER_ERROR, true), (AxStatus::NOT_FOUND, false), (AxStatus::UNPROCESSABLE_ENTITY, false)] {
            let (url, mock) = start_mock(true).await;
            {
                let mut m = mock.lock().unwrap();
                m.put_status = Some(AxStatus::CONFLICT);
                m.delete_status = Some(st);
            }
            let (buf, guard) = capture_logs();
            propose_prs(&pool, &open_cfg(&url, &tf, 3), &f).await.unwrap();
            drop(guard);
            let out = logs(&buf);
            assert!(out.contains("cleanup of branch"), "{st}: {out}");
            assert_eq!(out.contains("resumed next sweep"), resumed, "{st}: {out}");
        }
    }

    #[tokio::test]
    async fn open_pr_counting_pages_fails_closed_and_ignores_forks() {
        let pool = pool().await;
        let ids = seed(&pool, 1).await;
        let tf = token_file();
        let f = [finding("pattern", &ids, "s")];
        let others = |n: usize| (0..n).map(|i| (format!("feature/f{i}"), true)).collect::<Vec<_>>();
        // optimizer PRs that sit on PAGE 2 still count (25 others come first, 20 per page)
        let (url, mock) = start_mock(true).await;
        {
            let mut m = mock.lock().unwrap();
            m.pulls = others(25);
            m.pulls.extend([("optimizer/a-1".into(), true), ("optimizer/b-2".into(), true), ("optimizer/c-3".into(), true)]);
        }
        assert_eq!(propose_prs(&pool, &open_cfg(&url, &tf, 3), &f).await.unwrap().opened.len(), 0, "3 open => cap reached");
        assert_eq!(mock.lock().unwrap().prs, 0);
        mock.lock().unwrap().pulls.pop();
        assert_eq!(propose_prs(&pool, &open_cfg(&url, &tf, 3), &f).await.unwrap().opened.len(), 1, "2 open => room for 1");
        // more open PRs than we will page through: refuse
        let (url, mock) = start_mock(true).await;
        mock.lock().unwrap().pulls = others(101);
        let e = propose_prs(&pool, &open_cfg(&url, &tf, 3), &f).await.unwrap_err();
        assert!(e.to_string().contains("at least 100"), "{e}");
        assert_eq!(mock.lock().unwrap().prs, 0);
        // a fork's optimizer/* branch is not ours and does not count
        let (url, mock) = start_mock(true).await;
        {
            let mut m = mock.lock().unwrap();
            for b in ["optimizer/x-1", "optimizer/x-2", "optimizer/x-3"] {
                m.pulls.push((b.to_string(), true));
                m.fork_branches.insert(b.to_string());
            }
        }
        assert_eq!(propose_prs(&pool, &open_cfg(&url, &tf, 3), &f).await.unwrap().opened.len(), 1);
        // malformed listing answers never look like "no open PRs"
        for (st, body) in [(AxStatus::OK, json!({"items": []})), (AxStatus::OK, json!("nope")), (AxStatus::INTERNAL_SERVER_ERROR, json!([]))] {
            let (url, mock) = start_mock(true).await;
            mock.lock().unwrap().pulls_override = Some((st, body));
            assert!(propose_prs(&pool, &open_cfg(&url, &tf, 3), &f).await.is_err());
            assert_eq!(mock.lock().unwrap().prs, 0);
        }
    }

    #[tokio::test]
    async fn preflight_repo_errors_fail_closed() {
        let pool = pool().await;
        let ids = seed(&pool, 1).await;
        let tf = token_file();
        let f = [finding("pattern", &ids, "s")];
        let (url, mock) = start_mock(true).await;
        mock.lock().unwrap().repo_status = Some(AxStatus::NOT_FOUND);
        let e = propose_prs(&pool, &open_cfg(&url, &tf, 3), &f).await.unwrap_err();
        assert!(e.to_string().contains("cannot read repository"), "{e}");
        // 403/429 on the preflight is a back-off, not an error and not a license
        for st in [AxStatus::FORBIDDEN, AxStatus::TOO_MANY_REQUESTS] {
            let (url, mock) = start_mock(true).await;
            mock.lock().unwrap().repo_status = Some(st);
            let r = propose_prs(&pool, &open_cfg(&url, &tf, 3), &f).await.unwrap();
            assert!(r.throttled && r.opened.is_empty(), "{st}");
            assert!(untouched(&mock));
        }
        // an answer without `private: true` is treated as not private
        for body in [json!([]), json!({}), json!({"private": "yes"}), json!({"private": null})] {
            let (url, mock) = start_mock(true).await;
            mock.lock().unwrap().repo_body = Some(body.clone());
            let e = propose_prs(&pool, &open_cfg(&url, &tf, 3), &f).await.unwrap_err();
            assert!(e.to_string().contains("not private"), "{body}: {e}");
            assert!(untouched(&mock));
        }
    }

    #[tokio::test]
    async fn a_malformed_pull_request_lookup_is_an_error_never_no_pr() {
        let pool = pool().await;
        let ids = seed(&pool, 1).await;
        let tf = token_file();
        let f = [finding("pattern", &ids, "s")];
        let prop = build_proposals(&pool, &f).await.remove(0);
        for (st, body) in [(AxStatus::OK, json!({"total": 0})), (AxStatus::OK, json!("x")), (AxStatus::INTERNAL_SERVER_ERROR, json!([]))] {
            let (url, mock) = start_mock(true).await;
            plant_branch(&mock, &prop, 1, &[(prop.path.as_str(), "added")], Some(render_proposal(&prop, "2026-01-01")));
            mock.lock().unwrap().head_pulls_override = Some((st, body));
            let r = propose_prs(&pool, &open_cfg(&url, &tf, 3), &f).await.unwrap();
            assert_eq!((r.opened.len(), r.failed), (0, 1));
            assert!(untouched(&mock));
        }
    }

    /// A raw server that answers the Gardian resolve normally and everything else with a
    /// CHUNKED body (no Content-Length) that is larger than the cap.
    async fn start_chunked_server() -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else { return };
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 8192];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let head = String::from_utf8_lossy(&buf[..n]).to_string();
                    if head.starts_with("POST /credentials/resolve") {
                        let body = r#"{"status":"resolved","credentials":{"github_token":"ghs_t"},"expires_at":"2099-01-01T00:00:00Z"}"#;
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        let _ = sock.write_all(resp.as_bytes()).await;
                        return;
                    }
                    let _ = sock
                        .write_all(b"HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ntransfer-encoding: chunked\r\nconnection: close\r\n\r\n")
                        .await;
                    let chunk = format!("\"{}\"", "x".repeat(512 * 1024));
                    for _ in 0..3 {
                        let _ = sock.write_all(format!("{:x}\r\n", chunk.len()).as_bytes()).await;
                        let _ = sock.write_all(chunk.as_bytes()).await;
                        let _ = sock.write_all(b"\r\n").await;
                    }
                    let _ = sock.write_all(b"0\r\n\r\n").await;
                });
            }
        });
        format!("http://{addr}")
    }

    #[tokio::test]
    async fn a_chunked_body_over_the_cap_is_refused() {
        let pool = pool().await;
        let ids = seed(&pool, 1).await;
        let tf = token_file();
        let url = start_chunked_server().await;
        let e = propose_prs(&pool, &open_cfg(&url, &tf, 3), &[finding("pattern", &ids, "s")]).await.unwrap_err();
        assert!(e.to_string().contains("too large"), "{e}");
    }

    #[test]
    fn url_lookalikes_do_not_pass_as_loopback_or_in_cluster() {
        let github = |u: &str| url_ok(u, UrlKind::GitHub);
        let gardian = |u: &str| url_ok(u, UrlKind::Gardian);
        // loopback is the only plain-http exception for GitHub, and look-alikes are not loopback
        for ok in ["http://localhost:9", "http://LOCALHOST:9", "http://127.0.0.1:9", "http://[::1]:9", "https://api.github.com"] {
            assert!(github(ok), "{ok}");
        }
        for bad in ["http://localhost.evil.com", "http://127.0.0.1.evil.com", "http://evil-localhost", "http://127.0.0.2:9",
                    "http://gardian:7400", "http://x.svc", "http://[::2]:9", "http://10", "http://localhost.", "http://a..svc",
                    "http://svc.cluster.local", "http://cluster.local"] {
            assert!(!github(bad), "{bad}");
        }
        // the url crate normalises these to 127.0.0.1: they ARE loopback, and are accepted as such
        for ok in ["http://127.1:9", "http://0x7f.1:9", "http://2130706433:9"] {
            assert!(github(ok) && gardian(ok), "{ok}");
        }
        // Gardian: also in-cluster names
        for ok in ["http://gardian:7400", "http://gardian.occitan-system.svc:7400", "http://gardian.occitan-system.svc.cluster.local:7400",
                   "http://localhost:7400", "http://[::1]:7400", "https://gardian.example.com"] {
            assert!(gardian(ok), "{ok}");
        }
        for ok in ["http://gardian.occitan-system.SVC:7400", "http://svc.cluster.local:7400"] {
            assert!(gardian(ok), "{ok}");
        }
        for bad in ["http://gardian.evil.com", "http://localhost.evil.com", "http://127.0.0.1.evil.com", "http://10.0.0.5:7400",
                    "http://evil.cluster.local.attacker.com", "http://svc.evil.com", "http://.svc", "http://[fe80::1]:7400",
                    "http://10", "http://localhost.", "http://a..svc", "http://cluster.local", "http://xn--gardian-9ua.svc",
                    "http://-gardian.svc", "http://gardian-.svc", "http://gardian.-x.svc"] {
            assert!(!gardian(bad), "{bad}");
        }
    }

    #[test]
    fn sanitiser_strips_variation_selectors_fillers_and_joiners() {
        let s = "a\u{FE0F}b\u{E0100}c\u{034F}d\u{115F}e\u{1160}f\u{3164}g\u{FFA0}h\u{0890}i\u{1D173}j\u{13430}k\u{2800}l\u{17B4}m\u{17B5}n\u{180B}o\u{180C}p\u{180D}q";
        assert_eq!(sanitize_summary(s), "abcdefghijklmnopq");
    }

    #[tokio::test]
    async fn minted_and_agent_tokens_never_appear_in_logs_or_errors() {
        let pool = pool().await;
        let ids = seed(&pool, 3).await;
        let tf = token_file();
        let (buf, guard) = capture_logs();
        let mut texts: Vec<String> = Vec::new();
        // success
        let (url, _m) = start_mock(true).await;
        propose_prs(&pool, &open_cfg(&url, &tf, 3), &[finding("pattern", &ids[..1], "s")]).await.unwrap();
        // github failure with cleanup, and a foreign branch
        let (url, mock) = start_mock(true).await;
        mock.lock().unwrap().put_status = Some(AxStatus::CONFLICT);
        propose_prs(&pool, &open_cfg(&url, &tf, 3), &[finding("conflict", &ids[1..2], "s")]).await.unwrap();
        // gardian failures (the error text is what propagates to the sweep log)
        for (st, body) in [(AxStatus::UNAUTHORIZED, json!({})), (AxStatus::SERVICE_UNAVAILABLE, json!({})),
                           (AxStatus::OK, json!({"status":"degraded","credentials":{"github_token":"ghs_mock99"},"motd":"x"})),
                           (AxStatus::OK, json!({"status":"resolved","credentials":{"github_token":"ghs_mock98"},"expires_at":"2000-01-01T00:00:00Z"}))] {
            let (url, mock) = start_mock(true).await;
            script(&mock, vec![(st, body.clone()), (st, body)]);
            let e = propose_prs(&pool, &open_cfg(&url, &tf, 3), &[finding("pattern", &ids[2..], "s")]).await.unwrap_err();
            texts.push(format!("{e} / {e:?}"));
        }
        drop(guard);
        texts.push(logs(&buf));
        for t in &texts {
            assert!(!t.contains("ghs_mock") && !t.contains("agent-secret-token"), "token leaked: {t}");
        }
        assert!(logs(&buf).contains("optimizer PR"), "the scenarios must have produced log output");
    }

    // ── tip pinning ─────────────────────────────────────────────────────────

    #[tokio::test]
    async fn verification_is_pinned_to_the_tip_commit_not_the_branch_name() {
        let pool = pool().await;
        let ids = seed(&pool, 1).await;
        let tf = token_file();
        let f = [finding("pattern", &ids, "s")];
        let prop = build_proposals(&pool, &f).await.remove(0);
        let (url, mock) = start_mock(true).await;
        plant_branch(&mock, &prop, 1, &[(prop.path.as_str(), "added")], Some(render_proposal(&prop, "2026-01-01")));
        assert_eq!(propose_prs(&pool, &open_cfg(&url, &tf, 3), &f).await.unwrap().opened.len(), 1);
        let tip = fake_sha(&prop.branch);
        let m = mock.lock().unwrap();
        let cmp = m.calls.iter().find(|c| c.1.starts_with("/repos/o/r/compare/")).expect("compare call");
        assert!(cmp.1.ends_with(&format!("...{tip}")), "compare must name the pinned commit: {}", cmp.1);
        assert!(m.calls.iter().any(|c| c.0 == "GET" && c.1.contains(&format!("ref={tip}"))), "contents read at the pinned sha");
        // nothing about the resumed branch is verified through its (movable) name
        assert!(!m.calls.iter().any(|c| c.1.starts_with("/repos/o/r/compare/") && c.1.contains("optimizer/")));
        assert!(!m.calls.iter().any(|c| c.1.contains("/contents/") && c.1.contains(&format!("ref=refs/heads/{}", prop.branch))));
    }

    #[tokio::test]
    async fn a_tip_that_moves_before_our_commit_aborts_without_a_pr() {
        let pool = pool().await;
        let ids = seed(&pool, 1).await;
        let tf = token_file();
        let f = [finding("pattern", &ids, "s")];
        let prop = build_proposals(&pool, &f).await.remove(0);
        for resumed in [false, true] {
            let (url, mock) = start_mock(true).await;
            if resumed {
                plant_branch(&mock, &prop, 0, &[], None); // a verified-empty orphan
            }
            mock.lock().unwrap().tip_moves_before_put = true;
            let (buf, guard) = capture_logs();
            let r = propose_prs(&pool, &open_cfg(&url, &tf, 3), &f).await.unwrap();
            drop(guard);
            assert_eq!((r.opened.len(), r.failed), (0, 1), "resumed={resumed}");
            let m = mock.lock().unwrap();
            assert_eq!(m.prs, 0, "no PR may be opened on someone else's tip (resumed={resumed})");
            assert!(m.calls.iter().all(|c| c.0 != "DELETE"), "the branch is left alone (resumed={resumed})");
            assert!(m.branches.contains(&prop.branch));
            assert!(logs(&buf).contains("moved after verification"), "{}", logs(&buf));
        }
    }

    #[tokio::test]
    async fn a_head_that_moves_before_the_pr_is_closed_again() {
        let pool = pool().await;
        let ids = seed(&pool, 1).await;
        let tf = token_file();
        let f = [finding("pattern", &ids, "s")];
        let prop = build_proposals(&pool, &f).await.remove(0);
        for resumed_with_file in [false, true] {
            let (url, mock) = start_mock(true).await;
            if resumed_with_file {
                plant_branch(&mock, &prop, 1, &[(prop.path.as_str(), "added")], Some(render_proposal(&prop, "2026-01-01")));
            }
            mock.lock().unwrap().tip_moves_before_pr = true;
            let (buf, guard) = capture_logs();
            let r = propose_prs(&pool, &open_cfg(&url, &tf, 3), &f).await.unwrap();
            drop(guard);
            assert_eq!((r.opened.len(), r.failed), (0, 1), "{resumed_with_file}");
            let m = mock.lock().unwrap();
            assert_eq!(m.prs, 1, "the PR was created and must then be closed");
            assert_eq!(m.closed_prs, vec![1]);
            assert!(m.pulls.iter().all(|(_, open)| !open), "no open PR may remain");
            assert!(logs(&buf).contains("closed it again"), "{}", logs(&buf));
        }
    }

    #[tokio::test]
    async fn a_pr_response_without_a_head_sha_cannot_be_verified_and_is_closed() {
        let pool = pool().await;
        let ids = seed(&pool, 1).await;
        let tf = token_file();
        let (url, mock) = start_mock(true).await;
        mock.lock().unwrap().pr_omit_head_sha = true;
        let r = propose_prs(&pool, &open_cfg(&url, &tf, 3), &[finding("pattern", &ids, "s")]).await.unwrap();
        assert_eq!((r.opened.len(), r.failed), (0, 1));
        assert_eq!(mock.lock().unwrap().closed_prs, vec![1]);
    }

    #[tokio::test]
    async fn compare_404_and_422_mean_foreign_history_other_errors_are_errors() {
        let pool = pool().await;
        let ids = seed(&pool, 1).await;
        let tf = token_file();
        let f = [finding("pattern", &ids, "s")];
        let prop = build_proposals(&pool, &f).await.remove(0);
        for (st, skipped) in [(AxStatus::NOT_FOUND, true), (AxStatus::UNPROCESSABLE_ENTITY, true), (AxStatus::INTERNAL_SERVER_ERROR, false)] {
            let (url, mock) = start_mock(true).await;
            plant_branch(&mock, &prop, 1, &[(prop.path.as_str(), "added")], Some(render_proposal(&prop, "2026-01-01")));
            mock.lock().unwrap().compare_status = Some(st);
            let (buf, guard) = capture_logs();
            let r = propose_prs(&pool, &open_cfg(&url, &tf, 3), &f).await.unwrap();
            drop(guard);
            assert_eq!((r.opened.len(), r.skipped, r.failed), (0, usize::from(skipped), usize::from(!skipped)), "{st}");
            assert!(untouched(&mock), "{st}");
            assert_eq!(logs(&buf).contains("not touching existing branch"), skipped, "{st}: {}", logs(&buf));
        }
    }

    // ── review round 3 ──────────────────────────────────────────────────────

    #[tokio::test]
    async fn a_resumable_orphan_survives_a_different_summary_on_the_next_sweep() {
        let pool = pool().await;
        let ids = seed(&pool, 1).await;
        let tf = token_file();
        // this sweep's finding words the summary differently from the run that wrote the file
        let f = [finding("pattern", &ids, "brand new wording this sweep")];
        let prop = build_proposals(&pool, &f).await.remove(0);
        let written_earlier = render_proposal(&Proposal { summary: "the wording from the earlier sweep".into(), ..prop.clone() }, "2020-02-02");
        let (url, mock) = start_mock(true).await;
        plant_branch(&mock, &prop, 1, &[(prop.path.as_str(), "added")], Some(written_earlier));
        let r = propose_prs(&pool, &open_cfg(&url, &tf, 3), &f).await.unwrap();
        assert_eq!((r.opened.len(), r.skipped, r.failed), (1, 0, 0), "an earlier summary must not make our own branch foreign");
        assert!(mock.lock().unwrap().calls.iter().all(|c| c.0 != "PUT"), "the existing file is kept as written");
        // but anything else in the file (here: other node ids, then non-UTF-8) is still foreign
        let other = render_proposal(&Proposal { node_ids: vec!["deadbeef".into()], ..prop.clone() }, "2020-02-02");
        for content in [Some(other), None] {
            let (url, mock) = start_mock(true).await;
            plant_branch(&mock, &prop, 1, &[(prop.path.as_str(), "added")], content);
            if mock.lock().unwrap().branch_files.is_empty() {
                // non-UTF-8 bytes in an otherwise well-formed branch
                mock.lock().unwrap().branch_files.insert((prop.branch.clone(), prop.path.clone()), base64_encode(&[0xff, 0xfe, 0xfd, 0x80]));
            }
            let r = propose_prs(&pool, &open_cfg(&url, &tf, 3), &f).await.unwrap();
            assert_eq!((r.opened.len(), r.skipped), (0, 1));
            assert!(untouched(&mock));
        }
    }

    #[tokio::test]
    async fn compare_without_a_files_list_is_foreign_even_when_zero_commits_ahead() {
        let pool = pool().await;
        let ids = seed(&pool, 1).await;
        let tf = token_file();
        let f = [finding("pattern", &ids, "s")];
        let prop = build_proposals(&pool, &f).await.remove(0);
        for ahead in [0u64, 1] {
            let (url, mock) = start_mock(true).await;
            plant_branch(&mock, &prop, ahead, &[], None);
            mock.lock().unwrap().compare_omit_files = true;
            let r = propose_prs(&pool, &open_cfg(&url, &tf, 3), &f).await.unwrap();
            assert_eq!((r.opened.len(), r.skipped, r.failed), (0, 1, 0), "ahead={ahead}");
            assert!(untouched(&mock), "ahead={ahead}: a missing files list must not proceed to a PUT");
        }
    }

    #[tokio::test]
    async fn throttling_inside_cleanup_stops_the_sweep_and_a_failing_check_leaves_the_branch() {
        let pool = pool().await;
        let ids = seed(&pool, 3).await;
        let tf = token_file();
        let fs: Vec<SweepFinding> = ids.iter().map(|i| finding("pattern", std::slice::from_ref(i), "s")).collect();
        // (a) the "does a PR exist?" re-check is throttled; (b) the DELETE itself is throttled
        for which in ["recheck", "delete"] {
            let (url, mock) = start_mock(true).await;
            {
                let mut m = mock.lock().unwrap();
                m.put_status = Some(AxStatus::CONFLICT); // a failure after the branch was created
                if which == "recheck" {
                    m.head_pulls_override = Some((AxStatus::TOO_MANY_REQUESTS, json!({})));
                } else {
                    m.delete_status = Some(AxStatus::TOO_MANY_REQUESTS);
                }
            }
            let r = propose_prs(&pool, &open_cfg(&url, &tf, 3), &fs).await.unwrap();
            assert!(r.throttled, "{which}: the throttle must reach the sweep");
            assert_eq!(mock.lock().unwrap().resolves, 1, "{which}: the loop must stop after the first finding");
        }
        // a non-throttle failure of the re-check: warn, leave the branch, never delete
        let (url, mock) = start_mock(true).await;
        {
            let mut m = mock.lock().unwrap();
            m.put_status = Some(AxStatus::CONFLICT);
            m.head_pulls_override = Some((AxStatus::INTERNAL_SERVER_ERROR, json!({})));
        }
        let (buf, guard) = capture_logs();
        let r = propose_prs(&pool, &open_cfg(&url, &tf, 3), &fs[..1]).await.unwrap();
        drop(guard);
        assert_eq!((r.opened.len(), r.failed, r.throttled), (0, 1, false));
        assert!(mock.lock().unwrap().calls.iter().all(|c| c.0 != "DELETE"));
        assert_eq!(mock.lock().unwrap().branches.len(), 1);
        assert!(logs(&buf).contains("cannot confirm"), "{}", logs(&buf));
    }

    #[tokio::test]
    async fn lookups_use_explicit_refs_the_pinned_sha_and_the_base_sha() {
        let pool = pool().await;
        let ids = seed(&pool, 1).await;
        let tf = token_file();
        let f = [finding("pattern", &ids, "s")];
        let prop = build_proposals(&pool, &f).await.remove(0);
        // new branch: the "merged earlier?" lookup names the BRANCH ref explicitly (never a tag)
        let (url, mock) = start_mock(true).await;
        propose_prs(&pool, &open_cfg(&url, &tf, 3), &f).await.unwrap();
        let want = format!("/repos/o/r/contents/{}?ref=refs/heads/main", prop.path);
        assert!(mock.lock().unwrap().calls.iter().any(|c| c.0 == "GET" && c.1 == want), "base lookup must be {want}");
        let post_ref = mock.lock().unwrap().calls.iter().find(|c| c.1 == "/repos/o/r/git/refs").unwrap().3.clone();
        assert_eq!(post_ref["sha"], MOCK_BASE_SHA, "the branch is created at the base sha");
        // resumed branch: compare base is the base SHA, head and contents ref are the tip SHA
        let (url, mock) = start_mock(true).await;
        plant_branch(&mock, &prop, 1, &[(prop.path.as_str(), "added")], Some(render_proposal(&prop, "2026-01-01")));
        propose_prs(&pool, &open_cfg(&url, &tf, 3), &f).await.unwrap();
        let tip = fake_sha(&prop.branch);
        let m = mock.lock().unwrap();
        assert!(m.calls.iter().any(|c| c.1 == format!("/repos/o/r/compare/{MOCK_BASE_SHA}...{tip}")));
        assert!(m.calls.iter().any(|c| c.1 == format!("/repos/o/r/contents/{}?ref={tip}", prop.path)));
    }

    #[tokio::test]
    async fn open_pr_counting_boundaries_null_repo_and_case() {
        let pool = pool().await;
        let ids = seed(&pool, 1).await;
        let tf = token_file();
        let f = [finding("pattern", &ids, "s")];
        let others = |n: usize| (0..n).map(|i| (format!("feature/f{i}"), true)).collect::<Vec<_>>();
        let three_optimizer = || ["optimizer/a-1", "optimizer/b-2", "optimizer/c-3"].map(|b| (b.to_string(), true));
        // head.repo null (a deleted fork) is not ours and not counted
        let (url, mock) = start_mock(true).await;
        {
            let mut m = mock.lock().unwrap();
            m.pulls = three_optimizer().to_vec();
            m.null_repo_branches = m.pulls.iter().map(|(b, _)| b.clone()).collect();
        }
        assert_eq!(propose_prs(&pool, &open_cfg(&url, &tf, 3), &f).await.unwrap().opened.len(), 1);
        // a differently-cased full_name IS this repo and counts
        let (url, mock) = start_mock(true).await;
        {
            let mut m = mock.lock().unwrap();
            m.pulls = three_optimizer().to_vec();
            m.full_name_override = Some("O/R".to_string());
        }
        assert_eq!(propose_prs(&pool, &open_cfg(&url, &tf, 3), &f).await.unwrap().opened.len(), 0);
        // exactly one full page (20), the empty page 2 ends the count: fine
        let (url, mock) = start_mock(true).await;
        mock.lock().unwrap().pulls = others(20);
        assert_eq!(propose_prs(&pool, &open_cfg(&url, &tf, 3), &f).await.unwrap().opened.len(), 1);
        // 99 PRs are countable; exactly 100 (five full pages) cannot be told apart from "more"
        let (url, mock) = start_mock(true).await;
        mock.lock().unwrap().pulls = others(99);
        assert_eq!(propose_prs(&pool, &open_cfg(&url, &tf, 3), &f).await.unwrap().opened.len(), 1);
        let (url, mock) = start_mock(true).await;
        mock.lock().unwrap().pulls = others(100);
        let e = propose_prs(&pool, &open_cfg(&url, &tf, 3), &f).await.unwrap_err();
        assert!(e.to_string().contains("at least 100"), "{e}");
    }

    // ── round 4 ─────────────────────────────────────────────────────────────

    #[tokio::test]
    async fn closing_a_mismatched_pr_is_retried_looked_up_and_loud() {
        let pool = pool().await;
        let ids = seed(&pool, 1).await;
        let tf = token_file();
        let f = [finding("pattern", &ids, "s")];
        // first PATCH fails, the retry succeeds
        let (url, mock) = start_mock(true).await;
        {
            let mut m = mock.lock().unwrap();
            m.tip_moves_before_pr = true;
            m.patch_failures_left = 1;
        }
        let (buf, guard) = capture_logs();
        let r = propose_prs(&pool, &open_cfg(&url, &tf, 3), &f).await.unwrap();
        drop(guard);
        assert_eq!((r.opened.len(), r.failed), (0, 1));
        assert_eq!(mock.lock().unwrap().closed_prs, vec![1], "closed on the retry");
        assert_eq!(mock.lock().unwrap().calls.iter().filter(|c| c.0 == "PATCH").count(), 2);
        let out = logs(&buf);
        assert!(out.contains("ERROR") && out.contains("attempt 1"), "{out}");
        // both attempts fail: loud, and the PR stays open (so the operator must act)
        let (url, mock) = start_mock(true).await;
        {
            let mut m = mock.lock().unwrap();
            m.tip_moves_before_pr = true;
            m.patch_status = Some(AxStatus::INTERNAL_SERVER_ERROR);
        }
        let (buf, guard) = capture_logs();
        let r = propose_prs(&pool, &open_cfg(&url, &tf, 3), &f).await.unwrap();
        drop(guard);
        assert_eq!((r.opened.len(), r.failed), (0, 1));
        assert!(mock.lock().unwrap().closed_prs.is_empty());
        assert!(mock.lock().unwrap().pulls.iter().any(|(_, open)| *open));
        let out = logs(&buf);
        assert!(out.contains("ERROR") && out.contains("COULD NOT CLOSE"), "{out}");
        // a throttle while closing stops the sweep
        let (url, mock) = start_mock(true).await;
        {
            let mut m = mock.lock().unwrap();
            m.tip_moves_before_pr = true;
            m.patch_status = Some(AxStatus::TOO_MANY_REQUESTS);
        }
        let (buf, guard) = capture_logs();
        let r = propose_prs(&pool, &open_cfg(&url, &tf, 3), &f).await.unwrap();
        drop(guard);
        assert!(r.throttled && r.opened.is_empty());
        assert!(logs(&buf).contains("close it manually"));
        // no `number` in the PR response: the PR is found by its head and closed
        let (url, mock) = start_mock(true).await;
        {
            let mut m = mock.lock().unwrap();
            m.tip_moves_before_pr = true;
            m.pr_omit_number = true;
        }
        let r = propose_prs(&pool, &open_cfg(&url, &tf, 3), &f).await.unwrap();
        assert_eq!((r.opened.len(), r.failed), (0, 1));
        assert_eq!(mock.lock().unwrap().closed_prs, vec![1]);
        assert!(mock.lock().unwrap().calls.iter().any(|c| c.0 == "GET" && c.1.starts_with("/repos/o/r/pulls?head=o:")));
    }

    #[tokio::test]
    async fn a_pr_whose_create_response_was_lost_is_adopted_when_its_head_is_right_and_closed_when_not() {
        let pool = pool().await;
        let ids = seed(&pool, 1).await;
        let tf = token_file();
        let f = [finding("pattern", &ids, "s")];
        for st in [AxStatus::INTERNAL_SERVER_ERROR, AxStatus::UNPROCESSABLE_ENTITY] {
            let (url, mock) = start_mock(true).await;
            {
                let mut m = mock.lock().unwrap();
                m.pr_status = Some(st);
                m.pr_record_on_error = true;
            }
            let r = propose_prs(&pool, &open_cfg(&url, &tf, 3), &f).await.unwrap();
            assert_eq!((r.opened.len(), r.failed), (1, 0), "{st}");
            assert!(mock.lock().unwrap().calls.iter().all(|c| c.0 != "DELETE" && c.0 != "PATCH"), "{st}");
        }
        // the PR exists but its head is no longer our commit: closed
        let (url, mock) = start_mock(true).await;
        {
            let mut m = mock.lock().unwrap();
            m.pr_status = Some(AxStatus::INTERNAL_SERVER_ERROR);
            m.pr_record_on_error = true;
            m.tip_moves_before_pr = true;
        }
        let r = propose_prs(&pool, &open_cfg(&url, &tf, 3), &f).await.unwrap();
        assert_eq!((r.opened.len(), r.failed), (0, 1));
        assert_eq!(mock.lock().unwrap().closed_prs, vec![1]);
    }

    /// Tiny deterministic generator, so the property test needs no extra dependency.
    fn lcg(seed: &mut u64) -> u64 {
        *seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        *seed >> 33
    }

    #[test]
    fn sanitising_is_idempotent_and_never_leaves_edge_whitespace() {
        let alphabet: Vec<&str> = vec![
            "a", "b", "Z", " ", "  ", "\n", "\t", "www.", "WWW.", "w", ".", "://", ":", "/", "<", ">", "[", "]", "`", "@", "|",
            "\u{200B}", "\u{202E}", "\u{FE0F}", "é", "日", "**Finding:** ", "\n\n**Nodes:**", "(", ")", "-", "x",
        ];
        let mut seed = 42u64;
        for _ in 0..600 {
            let len = (lcg(&mut seed) % 900) as usize;
            let x: String = (0..len).map(|_| alphabet[(lcg(&mut seed) as usize) % alphabet.len()]).collect();
            let once = sanitize_summary(&x);
            assert_eq!(sanitize_summary(&once), once, "not idempotent for {x:?}");
            assert_eq!(once, once.trim(), "edge whitespace for {x:?}");
            assert!(once.chars().count() <= MAX_SUMMARY_CHARS);
        }
        // the review's case: truncation lands exactly on a space (position 500 is a space)
        let x = format!("{} y", "a".repeat(499));
        let once = sanitize_summary(&x);
        assert_eq!(once, "a".repeat(499));
        assert_eq!(sanitize_summary(&once), once);
        let spaced = "a ".repeat(400);
        let once = sanitize_summary(&spaced);
        assert!(!once.ends_with(' ') && once.chars().count() <= 500);
        assert_eq!(sanitize_summary(&once), once);
    }

    #[tokio::test]
    async fn long_and_label_containing_summaries_still_resume() {
        let pool = pool().await;
        let ids = seed(&pool, 1).await;
        let tf = token_file();
        for summary in ["a ".repeat(400), "see **Finding:** inside and **Nodes:** too".to_string()] {
            let f = [finding("pattern", &ids, &summary)];
            let prop = build_proposals(&pool, &f).await.remove(0);
            let (url, mock) = start_mock(true).await;
            plant_branch(&mock, &prop, 1, &[(prop.path.as_str(), "added")], Some(render_proposal(&prop, "2026-01-01")));
            let r = propose_prs(&pool, &open_cfg(&url, &tf, 3), &f).await.unwrap();
            assert_eq!((r.opened.len(), r.skipped, r.failed), (1, 0, 0), "{summary:?}");
            assert!(mock.lock().unwrap().calls.iter().all(|c| c.0 != "PUT"));
        }
    }

    #[tokio::test]
    async fn the_single_commit_on_a_resumed_branch_must_be_ours() {
        let pool = pool().await;
        let ids = seed(&pool, 1).await;
        let tf = token_file();
        let f = [finding("pattern", &ids, "s")];
        let prop = build_proposals(&pool, &f).await.remove(0);
        let tip = fake_sha(&prop.branch);
        let title = pr_title(&prop);
        let other = "d".repeat(40);
        let good = |sha: &str, parents: Value, message: Value| json!({"sha": sha, "parents": parents, "commit": {"message": message}});
        let bad: Vec<(&str, Value)> = vec![
            ("not the tip", good(&other, json!([{"sha": MOCK_BASE_SHA}]), json!(title))),
            ("different parent", good(&tip, json!([{"sha": other}]), json!(title))),
            ("no parent", good(&tip, json!([]), json!(title))),
            ("two parents", good(&tip, json!([{"sha": MOCK_BASE_SHA}, {"sha": other}]), json!(title))),
            ("different message", good(&tip, json!([{"sha": MOCK_BASE_SHA}]), json!("optimizer: hacked"))),
            ("message missing", good(&tip, json!([{"sha": MOCK_BASE_SHA}]), Value::Null)),
            ("no parents key", json!({"sha": tip, "commit": {"message": title}})),
        ];
        for (name, commit) in bad {
            let (url, mock) = start_mock(true).await;
            plant_branch(&mock, &prop, 1, &[(prop.path.as_str(), "added")], Some(render_proposal(&prop, "2026-01-01")));
            mock.lock().unwrap().commit_override = Some(commit);
            let r = propose_prs(&pool, &open_cfg(&url, &tf, 3), &f).await.unwrap();
            assert_eq!((r.opened.len(), r.skipped, r.failed), (0, 1, 0), "{name}");
            assert!(untouched(&mock), "{name}");
        }
        // no commits list at all
        let (url, mock) = start_mock(true).await;
        plant_branch(&mock, &prop, 1, &[(prop.path.as_str(), "added")], Some(render_proposal(&prop, "2026-01-01")));
        mock.lock().unwrap().compare_omit_commits = true;
        assert_eq!(propose_prs(&pool, &open_cfg(&url, &tf, 3), &f).await.unwrap().skipped, 1);
        // a commits list that disagrees with ahead_by = 0
        let (url, mock) = start_mock(true).await;
        plant_branch(&mock, &prop, 0, &[], None);
        mock.lock().unwrap().commit_override = Some(good(&tip, json!([{"sha": MOCK_BASE_SHA}]), json!(title)));
        mock.lock().unwrap().compare.insert(prop.branch.clone(), (0, vec![]));
        assert_eq!(propose_prs(&pool, &open_cfg(&url, &tf, 3), &f).await.unwrap().opened.len(), 1, "ahead 0 ignores the override");
        // and the genuine article passes
        let (url, mock) = start_mock(true).await;
        plant_branch(&mock, &prop, 1, &[(prop.path.as_str(), "added")], Some(render_proposal(&prop, "2026-01-01")));
        mock.lock().unwrap().commit_override = Some(good(&tip, json!([{"sha": MOCK_BASE_SHA}]), json!(title)));
        assert_eq!(propose_prs(&pool, &open_cfg(&url, &tf, 3), &f).await.unwrap().opened.len(), 1);
    }

    #[tokio::test]
    async fn ref_lookups_must_resolve_to_commits() {
        let pool = pool().await;
        let ids = seed(&pool, 1).await;
        let tf = token_file();
        let f = [finding("pattern", &ids, "s")];
        let prop = build_proposals(&pool, &f).await.remove(0);
        let hex = "e".repeat(40);
        let variants = [
            json!({}),
            json!({"object": {}}),
            json!({"object": {"type": "tag", "sha": hex}}),
            json!({"object": {"type": "commit", "sha": "not-a-sha"}}),
            json!({"object": {"sha": hex}}),
        ];
        for v in variants {
            // the base branch
            let (url, mock) = start_mock(true).await;
            mock.lock().unwrap().main_ref_override = Some(v.clone());
            let r = propose_prs(&pool, &open_cfg(&url, &tf, 3), &f).await.unwrap();
            assert_eq!((r.opened.len(), r.failed), (0, 1), "base {v}");
            assert!(untouched(&mock), "base {v}");
            // the branch tip
            let (url, mock) = start_mock(true).await;
            plant_branch(&mock, &prop, 0, &[], None);
            mock.lock().unwrap().ref_body_override = Some(v.clone());
            let r = propose_prs(&pool, &open_cfg(&url, &tf, 3), &f).await.unwrap();
            assert_eq!((r.opened.len(), r.failed), (0, 1), "tip {v}");
            assert!(untouched(&mock), "tip {v}");
        }
    }

    #[tokio::test]
    async fn the_put_response_must_show_our_commit_on_the_verified_parent() {
        let pool = pool().await;
        let ids = seed(&pool, 1).await;
        let tf = token_file();
        let f = [finding("pattern", &ids, "s")];
        let hex = "f".repeat(40);
        let aborts = [
            ("zero parents", json!({"commit": {"sha": hex, "parents": []}})),
            ("two parents", json!({"commit": {"sha": hex, "parents": [{"sha": MOCK_BASE_SHA}, {"sha": hex}]}})),
            ("a different parent", json!({"commit": {"sha": hex, "parents": [{"sha": hex}]}})),
            ("no commit object", json!({})),
            ("no parents key", json!({"commit": {"sha": hex}})),
        ];
        for (name, resp) in aborts {
            let (url, mock) = start_mock(true).await;
            mock.lock().unwrap().put_response_override = Some(resp);
            let r = propose_prs(&pool, &open_cfg(&url, &tf, 3), &f).await.unwrap();
            assert_eq!((r.opened.len(), r.failed), (0, 1), "{name}");
            let m = mock.lock().unwrap();
            assert_eq!(m.prs, 0, "{name}: no PR on an unverified commit");
            assert!(m.calls.iter().all(|c| c.0 != "DELETE"), "{name}: abort leaves the branch alone");
        }
        // right parent but no usable commit sha: an error, and no PR
        for sha in [json!("not-hex"), json!(7), Value::Null] {
            let (url, mock) = start_mock(true).await;
            mock.lock().unwrap().put_response_override = Some(json!({"commit": {"sha": sha, "parents": [{"sha": MOCK_BASE_SHA}]}}));
            let r = propose_prs(&pool, &open_cfg(&url, &tf, 3), &f).await.unwrap();
            assert_eq!((r.opened.len(), r.failed), (0, 1), "{sha}");
            assert_eq!(mock.lock().unwrap().prs, 0, "{sha}");
        }
    }

    #[test]
    fn sanitiser_strips_the_remaining_default_ignorables_and_keeps_visible_neighbours() {
        let stripped = "a\u{2065}b\u{FFF0}c\u{FFF8}d\u{E0080}e\u{E00FF}f\u{E01F0}g\u{E0FFF}h\u{180F}i";
        assert_eq!(sanitize_summary(stripped), "abcdefghi");
        // visible neighbours of the stripped ranges survive
        for keep in ['\u{1810}', '\u{17B6}', '\u{17B3}', '\u{FFFC}', '\u{2070}', '\u{E1000}'] {
            let s = format!("a{keep}b");
            assert_eq!(sanitize_summary(&s), s, "U+{:04X} must be kept", keep as u32);
        }
    }

    #[tokio::test]
    async fn a_branch_that_moved_away_and_came_back_verifies_at_the_immutable_sha() {
        // ABA: the tip was elsewhere in between but is back at the commit we pinned. Everything
        // we verified is content-addressed at that sha, so proceeding is safe.
        let pool = pool().await;
        let ids = seed(&pool, 1).await;
        let tf = token_file();
        let f = [finding("pattern", &ids, "s")];
        let prop = build_proposals(&pool, &f).await.remove(0);
        let (url, mock) = start_mock(true).await;
        plant_branch(&mock, &prop, 0, &[], None);
        {
            let mut m = mock.lock().unwrap();
            m.tips.insert(prop.branch.clone(), "a".repeat(40)); // away ...
            m.tips.insert(prop.branch.clone(), fake_sha(&prop.branch)); // ... and back
        }
        let r = propose_prs(&pool, &open_cfg(&url, &tf, 3), &f).await.unwrap();
        assert_eq!((r.opened.len(), r.failed), (1, 0));
        let m = mock.lock().unwrap();
        let put = m.calls.iter().find(|c| c.0 == "PUT").unwrap();
        assert_eq!(put.3["branch"], prop.branch.as_str());
    }

    #[test]
    fn secret_debug_is_redacted() {
        assert!(!format!("{:?}", Secret("ghs_supersecret".into())).contains("ghs_supersecret"));
    }
}
