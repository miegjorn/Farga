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
//!   `credentials.github_token`, minted per resolve), lives in memory for one sweep and is
//!   never logged, stored or included in an error.
//! * Idempotent: the branch name is a hash of (category, node ids); an existing branch or an
//!   already-merged file means "skip".
//! * Off by default (`OPTIMIZER_PR_MODE=off|dry-run|open`), capped per sweep, and every
//!   failure is non-fatal for the sweep.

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
const DEFAULT_BASE: &str = "main";
const DEFAULT_CAPABILITY: &str = "farga_docs_pr";
const DEFAULT_GITHUB_API: &str = "https://api.github.com";
const PROPOSAL_DIR: &str = "docs/optimizer/proposals";
const MAX_SUMMARY_CHARS: usize = 500;
const MAX_NODE_IDS: usize = 20;
/// Findings examined per sweep, however many are skipped as duplicates.
const MAX_EXAMINED: usize = 20;
const HTTP_TIMEOUT: Duration = Duration::from_secs(30);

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
}

impl PrSettings {
    pub fn from_env() -> Self {
        let v = |n: &str| std::env::var(n).ok();
        Self {
            mode: v("OPTIMIZER_PR_MODE"),
            repo: v("OPTIMIZER_REPO"),
            base: v("OPTIMIZER_BASE_BRANCH"),
            max_prs: v("OPTIMIZER_MAX_PRS_PER_SWEEP"),
            gardian_url: v("GARDIAN_URL"),
            token_file: v("FARGA_GARDIAN_TOKEN_FILE"),
            capability: v("OPTIMIZER_GARDIAN_CAPABILITY"),
            github_api: v("OPTIMIZER_GITHUB_API_URL"),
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
}

fn nonempty(s: &Option<String>) -> Option<&str> {
    s.as_deref().map(str::trim).filter(|s| !s.is_empty())
}

fn name_ok(s: &str) -> bool {
    !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
        && s != "." && s != ".."
}

fn http_url_ok(s: &str) -> bool {
    (s.starts_with("http://") || s.starts_with("https://")) && !s.contains(char::is_whitespace)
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
        };
        if mode == PrMode::Off {
            return Ok(cfg);
        }

        let repo = nonempty(&s.repo).ok_or_else(|| anyhow!("OPTIMIZER_REPO (owner/name) is required"))?;
        let (owner, name) = repo
            .split_once('/')
            .ok_or_else(|| anyhow!("OPTIMIZER_REPO must look like owner/name"))?;
        if !name_ok(owner) || !name_ok(name) {
            bail!("OPTIMIZER_REPO must look like owner/name (letters, digits, . _ -)");
        }
        cfg.repo = repo.to_string();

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
        if let Some(c) = nonempty(&s.capability) {
            if !name_ok(c) {
                bail!("OPTIMIZER_GARDIAN_CAPABILITY contains unsupported characters");
            }
            cfg.capability = c.to_string();
        }
        if let Some(u) = nonempty(&s.github_api) {
            if !http_url_ok(u) {
                bail!("OPTIMIZER_GITHUB_API_URL must be an http(s) URL");
            }
            cfg.github_api = u.trim_end_matches('/').to_string();
        }
        if mode == PrMode::Open {
            let g = nonempty(&s.gardian_url).ok_or_else(|| anyhow!("GARDIAN_URL is required for open mode"))?;
            if !http_url_ok(g) {
                bail!("GARDIAN_URL must be an http(s) URL");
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
    pub failed: usize,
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

/// Make LLM-derived text safe to put in a markdown file a human will read: no HTML, no
/// markdown links or code, no auto-linking URLs, no control characters, length-capped.
pub fn sanitize_summary(s: &str) -> String {
    let flat: String = s
        .chars()
        .map(|c| match c {
            '\n' | '\r' | '\t' => ' ',
            '<' | '>' | '[' | ']' | '`' | '|' | '\\' | '{' | '}' => ' ',
            c if c.is_control() => ' ',
            c => c,
        })
        .collect();
    let flat = flat.replace("://", ": //");
    let collapsed = flat.split_whitespace().collect::<Vec<_>>().join(" ");
    collapsed.chars().take(MAX_SUMMARY_CHARS).collect()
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
        let v: Value = resp.json().await.map_err(|_| anyhow!("gardian returned an unreadable response"))?;
        if v["status"].as_str() != Some("resolved") {
            let reason = sanitize_summary(v["motd"].as_str().unwrap_or(""));
            let reason = if reason.is_empty() { String::new() } else { format!(": {reason}") };
            bail!(
                "gardian did not resolve capability '{}' (status {}){reason}",
                cfg.capability,
                v["status"].as_str().unwrap_or("?")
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

struct Gh<'a> {
    client: &'a reqwest::Client,
    api: &'a str,
    repo: &'a str,
    token: &'a Secret,
}

impl Gh<'_> {
    async fn call(&self, method: Method, path: &str, body: Option<Value>) -> Result<(StatusCode, Value)> {
        let url = format!("{}/repos/{}/{}", self.api, self.repo, path);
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
        // Best effort: error bodies are never put into messages or logs.
        let v = resp.json::<Value>().await.unwrap_or(Value::Null);
        Ok((status, v))
    }
}

enum Outcome {
    Opened(String),
    Skipped,
}

async fn open_one(gh: &Gh<'_>, cfg: &PrConfig, base_sha: &str, p: &Proposal) -> Result<Outcome> {
    // Already merged earlier?
    let (st, _) = gh.call(Method::GET, &format!("contents/{}?ref={}", p.path, cfg.base), None).await?;
    if st == StatusCode::OK {
        return Ok(Outcome::Skipped);
    } else if st != StatusCode::NOT_FOUND {
        bail!("checking proposal file returned {st}");
    }
    // Already proposed (branch exists)?
    let (st, _) = gh.call(Method::GET, &format!("git/ref/heads/{}", p.branch), None).await?;
    if st == StatusCode::OK {
        return Ok(Outcome::Skipped);
    } else if st != StatusCode::NOT_FOUND {
        bail!("checking branch returned {st}");
    }

    let (st, _) = gh
        .call(Method::POST, "git/refs", Some(json!({ "ref": format!("refs/heads/{}", p.branch), "sha": base_sha })))
        .await?;
    if st != StatusCode::CREATED {
        bail!("creating branch returned {st}");
    }

    let date = chrono::Utc::now().format("%Y-%m-%d").to_string();
    let content = base64_encode(render_proposal(p, &date).as_bytes());
    let step = async {
        let (st, _) = gh
            .call(
                Method::PUT,
                &format!("contents/{}", p.path),
                Some(json!({
                    "message": format!("optimizer: {} proposal {}", p.category, p.short_hash),
                    "content": content,
                    "branch": p.branch,
                })),
            )
            .await?;
        if st != StatusCode::CREATED && st != StatusCode::OK {
            bail!("adding proposal file returned {st}");
        }
        let (st, v) = gh
            .call(
                Method::POST,
                "pulls",
                Some(json!({
                    "title": format!("optimizer: {} proposal {}", p.category, p.short_hash),
                    "head": p.branch,
                    "base": cfg.base,
                    "body": "Automated proposal from the Farga optimizer. Adds one file for human review; \
                             merging it changes no running behaviour and nothing is applied automatically.",
                    "maintainer_can_modify": false,
                })),
            )
            .await?;
        if st != StatusCode::CREATED {
            bail!("opening pull request returned {st}");
        }
        Ok::<String, anyhow::Error>(v["html_url"].as_str().unwrap_or("").to_string())
    };
    match step.await {
        Ok(url) => Ok(Outcome::Opened(url)),
        Err(e) => {
            // Don't leave an orphan branch behind: it would make every later sweep skip this
            // finding as "already proposed".
            if let Err(ce) = gh.call(Method::DELETE, &format!("git/refs/heads/{}", p.branch), None).await {
                tracing::warn!("optimizer PR: cleanup of branch failed: {ce}");
            }
            Err(e)
        }
    }
}

async fn base_sha(gh: &Gh<'_>, cfg: &PrConfig) -> Result<String> {
    let (st, v) = gh.call(Method::GET, &format!("git/ref/heads/{}", cfg.base), None).await?;
    match (st, v["object"]["sha"].as_str()) {
        (StatusCode::OK, Some(sha)) if !sha.is_empty() => Ok(sha.to_string()),
        _ => bail!("cannot read base branch '{}' (status {st})", cfg.base),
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
        return Ok(report);
    }

    let client = reqwest::Client::builder()
        .timeout(HTTP_TIMEOUT)
        .build()
        .map_err(|_| anyhow!("cannot build http client"))?;

    // Each examined proposal costs one Gardian resolve, so bound how many we look at.
    let max_examined = MAX_EXAMINED.min(cfg.max_prs.saturating_mul(4));
    for p in proposals.iter().take(max_examined) {
        if report.opened.len() >= cfg.max_prs {
            break;
        }
        // A fresh short-lived token for this PR. A Gardian-level failure (401 after retry,
        // 503, degraded, expired) aborts the whole PR phase: the rest would fail the same way.
        let token = resolve_github_token(&client, cfg).await?;
        let gh = Gh { client: &client, api: &cfg.github_api, repo: &cfg.repo, token: &token };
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
        /// (method, path, authorization header, body)
        calls: Vec<(String, String, Option<String>, Value)>,
        branches: HashSet<String>,
        files: HashSet<String>,
        gardian_resolves: bool,
        /// Scripted Gardian answers, consumed in order before the default behaviour.
        gardian_script: std::collections::VecDeque<(AxStatus, Value)>,
        /// Simulates the minter rotating the token file when Gardian answers 401.
        rewrite_on_401: Option<(std::path::PathBuf, String)>,
        resolves: usize,
        fail_put: bool,
        prs: usize,
    }

    type Shared = Arc<Mutex<Mock>>;

    async fn handle(State(m): State<Shared>, req: axum::extract::Request) -> (AxStatus, Json<Value>) {
        let method = req.method().to_string();
        let path = req.uri().path().to_string();
        let auth = req.headers().get("authorization").and_then(|v| v.to_str().ok()).map(str::to_string);
        let bytes = axum::body::to_bytes(req.into_body(), 1 << 20).await.unwrap();
        let body: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        let mut m = m.lock().unwrap();
        m.calls.push((method.clone(), path.clone(), auth, body.clone()));
        let ok = |v: Value| (AxStatus::OK, Json(v));
        let created = |v: Value| (AxStatus::CREATED, Json(v));
        let missing = || (AxStatus::NOT_FOUND, Json(json!({"message": "Not Found"})));
        match (method.as_str(), path.as_str()) {
            ("POST", "/credentials/resolve") => {
                m.resolves += 1;
                if let Some((st, v)) = m.gardian_script.pop_front() {
                    if st == AxStatus::UNAUTHORIZED {
                        if let Some((path, content)) = m.rewrite_on_401.clone() {
                            std::fs::write(path, content).unwrap();
                        }
                    }
                    return (st, Json(v));
                }
                if m.gardian_resolves {
                    let tok = format!("ghs_mock{}", m.resolves);
                    ok(json!({"status":"resolved","credentials":{"github_token":tok},"expires_at":"2099-01-01T00:00:00Z"}))
                } else {
                    ok(json!({"status":"degraded","credentials":{},"motd":"degraded capabilities: farga_docs_pr (scope exceeded)"}))
                }
            }
            ("GET", "/repos/o/r/git/ref/heads/main") => ok(json!({"object":{"sha":"basesha"}})),
            ("GET", p) if p.starts_with("/repos/o/r/git/ref/heads/optimizer/") => {
                if m.branches.contains(p.trim_start_matches("/repos/o/r/git/ref/heads/")) { ok(json!({})) } else { missing() }
            }
            ("GET", p) if p.starts_with("/repos/o/r/contents/") => {
                if m.files.contains(p.trim_start_matches("/repos/o/r/contents/")) { ok(json!({})) } else { missing() }
            }
            ("POST", "/repos/o/r/git/refs") => {
                let r = body["ref"].as_str().unwrap_or("").trim_start_matches("refs/heads/").to_string();
                m.branches.insert(r);
                created(json!({}))
            }
            ("PUT", p) if p.starts_with("/repos/o/r/contents/") => {
                if m.fail_put { (AxStatus::INTERNAL_SERVER_ERROR, Json(json!({"message":"boom"}))) } else { created(json!({})) }
            }
            ("POST", "/repos/o/r/pulls") => {
                m.prs += 1;
                created(json!({"html_url": format!("https://github.com/o/r/pull/{}", m.prs)}))
            }
            ("DELETE", p) if p.starts_with("/repos/o/r/git/refs/heads/") => {
                m.branches.remove(p.trim_start_matches("/repos/o/r/git/refs/heads/"));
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
    fn summary_sanitiser_neutralises_markup_and_links() {
        let s = sanitize_summary("see [click](http://evil.example) <script>x</script> `rm -rf` | a\nb\u{7}");
        assert!(!s.contains(['<', '>', '[', ']', '`', '|', '\n']));
        assert!(!s.contains("://"));
        assert!(!s.contains('\u{7}'));
        assert_eq!(sanitize_summary(&"x".repeat(5000)).chars().count(), MAX_SUMMARY_CHARS);
        assert_eq!(sanitize_summary("  hello   world "), "hello world");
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
        assert_eq!(seq[0], "GET /repos/o/r/git/ref/heads/main");
        assert!(seq[1].starts_with("GET /repos/o/r/contents/docs/optimizer/proposals/stale-content-"));
        assert!(seq[2].starts_with("GET /repos/o/r/git/ref/heads/optimizer/stale-content-"));
        assert_eq!(seq[3], "POST /repos/o/r/git/refs");
        assert!(seq[4].starts_with("PUT /repos/o/r/contents/docs/optimizer/proposals/stale-content-"));
        assert_eq!(seq[5], "POST /repos/o/r/pulls");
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
        assert!(m.calls.iter().filter(|c| c.1 != "/credentials/resolve").all(|c| c.1.starts_with("/repos/o/r/")));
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
        assert_eq!(gh.len(), 12);
        assert!(gh[..6].iter().all(|c| c.2.as_deref() == Some("Bearer ghs_mock1")));
        assert!(gh[6..].iter().all(|c| c.2.as_deref() == Some("Bearer ghs_mock2")), "second PR must use a fresh token");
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

    #[test]
    fn secret_debug_is_redacted() {
        assert!(!format!("{:?}", Secret("ghs_supersecret".into())).contains("ghs_supersecret"));
    }
}
