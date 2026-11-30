//! Optimizer agent.
//!
//! * [`run_write_triggered`] — deterministic, LLM-free lint of the subgraph around a
//!   freshly written node (dangling edges, stale references, schema violations).
//!   Findings are logged; nothing is mutated.
//! * [`run_scheduled_sweep`] — LLM-assisted sweep over recent signals/artifacts.
//!   Skeleton: produces findings only. PR creation (Gardian + code host) is future work.

use std::collections::HashSet;
use std::time::Duration;

use anyhow::Result;
use farga_core::types::{EdgeKind, Node, NodeKind};
use serde::{Deserialize, Serialize};
use sqlx::SqlitePool;
use std::str::FromStr;

use crate::db::get_subgraph;

/// Depth of the scoped lint around a written node (matches the design spec).
const LINT_DEPTH: u32 = 3;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub enum LintKind {
    /// An edge references a node id that does not exist.
    DanglingEdge,
    /// A live node points (via a reference-like edge) at a stale node.
    StaleReference,
    /// A node's fields violate the expected shape for its kind.
    SchemaViolation,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LintFinding {
    pub kind: LintKind,
    pub node_id: String,
    pub message: String,
}

/// Scoped lint around `node_id`. Pure read; returns findings.
pub async fn lint_node(pool: &SqlitePool, node_id: &str) -> Result<Vec<LintFinding>> {
    let (nodes, _) = get_subgraph(pool, node_id, LINT_DEPTH).await?;
    let mut findings = Vec::new();

    for node in &nodes {
        findings.extend(check_schema(node));
    }

    let mut seen: HashSet<(String, String, String)> = HashSet::new();
    for node in &nodes {
        let rows: Vec<(String, String, String)> = sqlx::query_as(
            "SELECT from_id, to_id, kind FROM edges WHERE from_id = ? OR to_id = ?",
        )
        .bind(&node.id)
        .bind(&node.id)
        .fetch_all(pool)
        .await?;

        for (from, to, kind) in rows {
            if !seen.insert((from.clone(), to.clone(), kind.clone())) {
                continue;
            }
            let from_stale = node_stale(pool, &from).await?;
            let to_stale = node_stale(pool, &to).await?;
            for (id, exists) in [(&from, from_stale.is_some()), (&to, to_stale.is_some())] {
                if !exists {
                    findings.push(LintFinding {
                        kind: LintKind::DanglingEdge,
                        node_id: id.clone(),
                        message: format!("edge {from} -[{kind}]-> {to} references missing node {id}"),
                    });
                }
            }
            if let (Some(false), Some(true)) = (from_stale, to_stale) {
                if is_reference_like(&kind) {
                    findings.push(LintFinding {
                        kind: LintKind::StaleReference,
                        node_id: from.clone(),
                        message: format!("{from} -[{kind}]-> {to}, but {to} is stale"),
                    });
                }
            }
        }
    }
    Ok(findings)
}

/// `Some(stale)` if the node exists, `None` if it does not.
async fn node_stale(pool: &SqlitePool, id: &str) -> Result<Option<bool>> {
    let row: Option<(i64,)> = sqlx::query_as("SELECT stale FROM nodes WHERE id = ?")
        .bind(id)
        .fetch_optional(pool)
        .await?;
    Ok(row.map(|(s,)| s != 0))
}

/// Edge kinds meaning "this node depends on the target", so a stale target is a problem.
/// `supersedes` / `conflicts_with` legitimately involve stale nodes.
fn is_reference_like(kind: &str) -> bool {
    matches!(
        EdgeKind::from_str(kind),
        Ok(EdgeKind::ReferencedBy
            | EdgeKind::DerivedFrom
            | EdgeKind::PromotesTo
            | EdgeKind::ContributesTo
            | EdgeKind::IsPartOf)
    )
}

fn check_schema(node: &Node) -> Vec<LintFinding> {
    let mut out = Vec::new();
    let mut push = |message: String| {
        out.push(LintFinding {
            kind: LintKind::SchemaViolation,
            node_id: node.id.clone(),
            message,
        })
    };
    let content = node.content.as_deref().map(str::trim).unwrap_or("");
    match node.kind {
        NodeKind::Signal | NodeKind::Artifact if content.is_empty() => {
            push(format!("{} node has empty content", node.kind.as_str()));
        }
        NodeKind::Reference => {
            match serde_json::from_str::<serde_json::Value>(content) {
                Ok(v) if v.get("url").and_then(|u| u.as_str()).is_some_and(|u| !u.is_empty()) => {}
                Ok(_) => push("Reference content must be a JSON object with a non-empty `url`".into()),
                Err(e) => push(format!("Reference content is not valid JSON: {e}")),
            }
        }
        _ => {}
    }
    if node.kind == NodeKind::Artifact && node.title.as_deref().map(str::trim).unwrap_or("").is_empty() {
        push("Artifact node has no title".into());
    }
    out
}

/// Write-path hook: lint around `node_id` and log findings. Never fails the write.
pub async fn run_write_triggered(pool: &SqlitePool, node_id: &str) {
    match lint_node(pool, node_id).await {
        Ok(findings) => {
            for f in &findings {
                tracing::warn!(node = %f.node_id, kind = ?f.kind, "optimizer lint: {}", f.message);
            }
        }
        Err(e) => tracing::error!(node = node_id, "optimizer lint failed: {e}"),
    }
}

/// Fire-and-forget lint for the write path; does not delay the HTTP response.
pub fn spawn_lint(state: &crate::state::AppState, node_id: &str) {
    let pool = state.pool.clone();
    let id = node_id.to_string();
    tokio::spawn(async move { run_write_triggered(&pool, &id).await });
}

// ── Scheduled sweep ────────────────────────────────────────────────────────

const DEFAULT_SWEEP_MODEL: &str = "claude-sonnet-4-6";
const DEFAULT_SWEEP_INTERVAL_HOURS: u64 = 24;
const SWEEP_ITEMS_PER_PROJECT: i64 = 20;
/// Cap on the summaries part of the prompt (`OPTIMIZER_MAX_PROMPT_CHARS`).
const DEFAULT_MAX_PROMPT_CHARS: usize = 60_000;
/// Daily token budget (`OPTIMIZER_DAILY_TOKEN_BUDGET`); `0` disables the budget.
const DEFAULT_DAILY_TOKEN_BUDGET: u64 = 200_000;
const MAX_OUTPUT_TOKENS: u64 = 1024;
/// Largest Messages API response the sweep reads (the output is capped at 1024 tokens).
const MAX_API_RESPONSE_BYTES: usize = 1024 * 1024;
const DEFAULT_API_URL: &str = "https://api.anthropic.com/v1/messages";
/// KV key prefix for the per-UTC-day usage counter (`optimizer/budget/<YYYY-MM-DD>`).
const BUDGET_KV_PREFIX: &str = "optimizer/budget/";
/// The counter outlives its day by a margin so a late read never resurrects the budget.
const BUDGET_KV_TTL_SECS: i64 = 48 * 3600;

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct SweepFinding {
    /// stale_content | conflict | pattern | fondament_candidate
    pub category: String,
    pub node_ids: Vec<String>,
    pub summary: String,
}

/// Sweep settings. Built once per sweep from the environment; tests construct it directly
/// (no process-wide env mutation).
#[derive(Debug, Clone)]
pub struct SweepConfig {
    pub api_url: String,
    pub api_key: Option<String>,
    pub model: String,
    pub max_prompt_chars: usize,
    /// Tokens per UTC day; `0` = unlimited.
    pub daily_token_budget: u64,
}

/// The sweep's own key (`OPTIMIZER_API_KEY`) wins; otherwise the shared `ANTHROPIC_API_KEY`.
/// Empty or whitespace-only values count as unset.
fn pick_api_key(own: Option<&str>, shared: Option<&str>) -> Option<String> {
    [own, shared]
        .into_iter()
        .flatten()
        .map(str::trim)
        .find(|k| !k.is_empty())
        .map(str::to_owned)
}

fn env_parse<T: std::str::FromStr>(name: &str) -> Option<T> {
    std::env::var(name).ok().and_then(|v| v.trim().parse::<T>().ok())
}

impl SweepConfig {
    pub fn from_env() -> Self {
        Self {
            api_url: std::env::var("OPTIMIZER_API_URL")
                .ok()
                .filter(|u| !u.trim().is_empty())
                .unwrap_or_else(|| DEFAULT_API_URL.to_string()),
            api_key: pick_api_key(
                std::env::var("OPTIMIZER_API_KEY").ok().as_deref(),
                std::env::var("ANTHROPIC_API_KEY").ok().as_deref(),
            ),
            model: std::env::var("OPTIMIZER_MODEL")
                .ok()
                .filter(|m| !m.trim().is_empty())
                .unwrap_or_else(|| DEFAULT_SWEEP_MODEL.to_string()),
            max_prompt_chars: env_parse::<usize>("OPTIMIZER_MAX_PROMPT_CHARS")
                .filter(|n| *n > 0)
                .unwrap_or(DEFAULT_MAX_PROMPT_CHARS),
            daily_token_budget: env_parse::<u64>("OPTIMIZER_DAILY_TOKEN_BUDGET")
                .unwrap_or(DEFAULT_DAILY_TOKEN_BUDGET),
        }
    }
}

/// Sweep is opt-in (it spends LLM tokens): `OPTIMIZER_SWEEP_ENABLED=true`.
/// Interval: `OPTIMIZER_SWEEP_INTERVAL_HOURS` (default 24). Model: `OPTIMIZER_MODEL`.
pub fn sweep_enabled() -> bool {
    std::env::var("OPTIMIZER_SWEEP_ENABLED").is_ok_and(|v| v.eq_ignore_ascii_case("true") || v == "1")
}

pub async fn run_sweep_loop(pool: SqlitePool) {
    let hours = std::env::var("OPTIMIZER_SWEEP_INTERVAL_HOURS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .filter(|h| *h > 0)
        .unwrap_or(DEFAULT_SWEEP_INTERVAL_HOURS);
    let mut tick = tokio::time::interval(Duration::from_secs(hours * 3600));
    tick.tick().await; // first tick fires immediately; wait a full interval before sweeping
    loop {
        tick.tick().await;
        match run_scheduled_sweep(&pool).await {
            Ok(findings) => {
                tracing::info!("optimizer sweep: {} finding(s)", findings.len());
                // PR creation is off unless OPTIMIZER_PR_MODE says otherwise; never fatal.
                match crate::optimizer_pr::PrConfig::from_env() {
                    Ok(cfg) => match crate::optimizer_pr::propose_prs(&pool, &cfg, &findings).await {
                        Ok(r) if cfg.mode != crate::optimizer_pr::PrMode::Off => tracing::info!(
                            "optimizer PRs: {} opened, {} skipped, {} planned, {} failed{}",
                            r.opened.len(), r.skipped, r.planned, r.failed,
                            if r.throttled { " (stopped early: GitHub throttled)" } else { "" }
                        ),
                        Ok(_) => {}
                        Err(e) => tracing::error!("optimizer PR phase failed: {e}"),
                    },
                    Err(e) => tracing::error!("optimizer PR config invalid, no PRs this sweep: {e}"),
                }
            }
            Err(e) => tracing::error!("optimizer sweep failed: {e}"),
        }
    }
}

/// Result of fitting per-project sections into the prompt cap.
#[derive(Debug, PartialEq, Eq)]
pub struct PromptBuild {
    pub text: String,
    pub included: usize,
    /// Projects left out because the cap was reached.
    pub skipped: usize,
}

/// Concatenate `sections` (already ordered most-relevant first) until `cap` chars is reached.
/// A section that does not fit is not added (and neither is anything after it: order matters).
/// If the very first section alone exceeds the cap it is truncated to the cap rather than
/// dropped, so a single huge project cannot make the sweep a no-op.
pub fn build_prompt(sections: &[String], cap: usize) -> PromptBuild {
    let mut text = String::new();
    let mut included = 0;
    for sec in sections {
        let len = sec.chars().count();
        let used = text.chars().count();
        if used + len <= cap {
            text.push_str(sec);
            included += 1;
        } else if included == 0 {
            text = sec.chars().take(cap).collect();
            included = 1;
            break;
        } else {
            break;
        }
    }
    PromptBuild { text, included, skipped: sections.len() - included }
}

/// Rough token estimate for the pre-call budget check (about 4 chars per token).
fn estimate_tokens(prompt_chars: usize) -> u64 {
    (prompt_chars as u64) / 4 + MAX_OUTPUT_TOKENS
}

/// `budget == 0` means unlimited.
pub fn budget_allows(used: u64, budget: u64, estimate: u64) -> bool {
    budget == 0 || used.saturating_add(estimate) <= budget
}

fn budget_key(now: chrono::DateTime<chrono::Utc>) -> String {
    format!("{BUDGET_KV_PREFIX}{}", now.format("%Y-%m-%d"))
}

async fn budget_used(pool: &SqlitePool, key: &str) -> u64 {
    match crate::db::get_kv(pool, key).await {
        Ok(Some(row)) => row.value["tokens_used"].as_u64().unwrap_or(0),
        _ => 0,
    }
}

/// Read-modify-write; the sweep is a single task so there is no concurrent writer.
async fn budget_add(pool: &SqlitePool, key: &str, tokens: u64) -> Result<()> {
    let total = budget_used(pool, key).await.saturating_add(tokens);
    let value = serde_json::json!({ "tokens_used": total }).to_string();
    crate::db::upsert_kv(pool, key, &value, Some(BUDGET_KV_TTL_SECS)).await
}

/// One sweep with settings from the environment. See [`run_scheduled_sweep_with`].
pub async fn run_scheduled_sweep(pool: &SqlitePool) -> Result<Vec<SweepFinding>> {
    run_scheduled_sweep_with(pool, &SweepConfig::from_env()).await
}

/// One sweep: summarize recent live signals/artifacts per project (most recently active
/// first, capped at `max_prompt_chars`), skip if the daily token budget would be exceeded,
/// ask the LLM for findings, record the tokens actually used, log and return the findings.
/// Does not open PRs (follow-up work).
pub async fn run_scheduled_sweep_with(pool: &SqlitePool, cfg: &SweepConfig) -> Result<Vec<SweepFinding>> {
    let projects: Vec<(String,)> = sqlx::query_as(
        "SELECT project FROM nodes WHERE project IS NOT NULL AND stale = 0 AND kind IN ('Signal','Artifact')
         GROUP BY project ORDER BY MAX(created_at) DESC, project ASC",
    )
    .fetch_all(pool)
    .await?;

    let mut sections: Vec<String> = Vec::with_capacity(projects.len());
    for (project,) in &projects {
        let rows: Vec<(String, String, Option<String>)> = sqlx::query_as(
            "SELECT id, kind, content FROM nodes WHERE project = ? AND stale = 0 AND kind IN ('Signal','Artifact')
             ORDER BY created_at DESC LIMIT ?",
        )
        .bind(project)
        .bind(SWEEP_ITEMS_PER_PROJECT)
        .fetch_all(pool)
        .await?;
        let mut sec = format!("## project: {project}\n");
        for (id, kind, content) in rows {
            let c: String = content.unwrap_or_default().chars().take(400).collect();
            sec.push_str(&format!("- [{id}] {kind}: {c}\n"));
        }
        sections.push(sec);
    }
    if sections.is_empty() {
        return Ok(vec![]);
    }

    let built = build_prompt(&sections, cfg.max_prompt_chars);
    if built.skipped > 0 {
        tracing::warn!(
            "optimizer sweep: prompt capped at {} chars: {} project(s) included, {} skipped (least recently active)",
            cfg.max_prompt_chars, built.included, built.skipped
        );
    }

    let key = budget_key(chrono::Utc::now());
    let used = budget_used(pool, &key).await;
    let estimate = estimate_tokens(built.text.chars().count());
    if !budget_allows(used, cfg.daily_token_budget, estimate) {
        tracing::warn!(
            "optimizer sweep skipped: daily token budget exhausted (used {used}, estimate {estimate}, budget {})",
            cfg.daily_token_budget
        );
        return Ok(vec![]);
    }

    let (findings, tokens) = request_findings(cfg, &built.text).await?;
    // Record what was actually spent (or the estimate if the API reported no usage).
    if let Err(e) = budget_add(pool, &key, tokens.unwrap_or(estimate)).await {
        tracing::error!("optimizer sweep: failed to record token usage: {e}");
    }
    for f in &findings {
        tracing::info!(category = %f.category, nodes = ?f.node_ids, "optimizer finding: {}", f.summary);
    }
    Ok(findings)
}

/// Returns the findings and the tokens the API says it used (input + output), if reported.
async fn request_findings(cfg: &SweepConfig, summaries: &str) -> Result<(Vec<SweepFinding>, Option<u64>)> {
    let api_key = cfg
        .api_key
        .clone()
        .ok_or_else(|| anyhow::anyhow!("no API key: set OPTIMIZER_API_KEY or ANTHROPIC_API_KEY"))?;

    let prompt = format!(
        "You review a knowledge graph. Given recent signals and artifacts, report improvement \
         opportunities. Respond with ONLY a JSON array; each item: \
         {{\"category\": \"stale_content|conflict|pattern|fondament_candidate\", \
         \"node_ids\": [ids from the list], \"summary\": \"one sentence\"}}. \
         Return [] if nothing is worth reporting.\n\n{summaries}"
    );
    let body = serde_json::json!({
        "model": cfg.model,
        "max_tokens": MAX_OUTPUT_TOKENS,
        "messages": [{"role": "user", "content": prompt}]
    });
    // The key travels in `x-api-key`, which reqwest does NOT strip on a cross-host redirect, so
    // never follow one; and never route it through an ambient HTTP(S)_PROXY.
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(180))
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .build()
        .map_err(|_| anyhow::anyhow!("cannot build http client"))?;
    let resp = client
        .post(&cfg.api_url)
        .header("x-api-key", api_key)
        .header("anthropic-version", "2023-06-01")
        .header("content-type", "application/json")
        .json(&body)
        .send()
        .await
        .map_err(|e| anyhow::anyhow!("Anthropic request failed: {}", e.without_url()))?;
    // anything but 2xx (including an unfollowed 3xx) is an error; the body is not read
    if !resp.status().is_success() {
        anyhow::bail!("Anthropic API returned status {}", resp.status());
    }
    let json: serde_json::Value = serde_json::from_slice(&read_capped(resp).await?)
        .map_err(|_| anyhow::anyhow!("unexpected Anthropic response (not JSON)"))?;
    let text = json["content"][0]["text"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("unexpected Anthropic response shape"))?;
    let tokens = match (json["usage"]["input_tokens"].as_u64(), json["usage"]["output_tokens"].as_u64()) {
        (Some(i), Some(o)) => Some(i + o),
        _ => None,
    };
    Ok((parse_findings(text)?, tokens))
}

/// Read a response body, refusing anything over [`MAX_API_RESPONSE_BYTES`] (declared or actual).
async fn read_capped(mut resp: reqwest::Response) -> Result<Vec<u8>> {
    if resp.content_length().is_some_and(|n| n > MAX_API_RESPONSE_BYTES as u64) {
        anyhow::bail!("Anthropic response too large");
    }
    let mut buf: Vec<u8> = Vec::new();
    while let Some(chunk) =
        resp.chunk().await.map_err(|e| anyhow::anyhow!("reading Anthropic response failed: {}", e.without_url()))?
    {
        if buf.len() + chunk.len() > MAX_API_RESPONSE_BYTES {
            anyhow::bail!("Anthropic response too large");
        }
        buf.extend_from_slice(&chunk);
    }
    Ok(buf)
}

fn parse_findings(text: &str) -> Result<Vec<SweepFinding>> {
    let t = text.trim();
    // tolerate a fenced block or surrounding prose: take the outermost [...]
    let slice = match (t.find('['), t.rfind(']')) {
        (Some(a), Some(b)) if b > a => &t[a..=b],
        _ => t,
    };
    Ok(serde_json::from_str(slice)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use farga_core::types::Edge;
    use crate::db::{insert_edge, insert_node, mark_stale};

    async fn pool() -> SqlitePool {
        let pool = SqlitePool::connect(":memory:").await.unwrap();
        sqlx::migrate!("./migrations").run(&pool).await.unwrap();
        pool
    }

    fn edge(from: String, to: String, kind: EdgeKind) -> Edge {
        Edge { from_id: from, to_id: to, kind, weight: 1.0, created_at: chrono::Utc::now() }
    }

    fn node(kind: NodeKind, content: &str) -> Node {
        Node::new(kind, Some("p".into()), Some(content.into()))
    }

    #[tokio::test]
    async fn clean_graph_has_no_findings() {
        let pool = pool().await;
        let a = node(NodeKind::Signal, "x");
        insert_node(&pool, &a).await.unwrap();
        assert!(lint_node(&pool, &a.id).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn flags_empty_signal_and_bad_reference() {
        let pool = pool().await;
        let a = node(NodeKind::Signal, "  ");
        let r = node(NodeKind::Reference, "not json");
        insert_node(&pool, &a).await.unwrap();
        insert_node(&pool, &r).await.unwrap();
        assert_eq!(lint_node(&pool, &a.id).await.unwrap().len(), 1);
        let f = lint_node(&pool, &r.id).await.unwrap();
        assert!(f.iter().all(|f| f.kind == LintKind::SchemaViolation) && !f.is_empty());
    }

    #[tokio::test]
    async fn flags_stale_reference_but_not_supersedes() {
        let pool = pool().await;
        let a = node(NodeKind::Signal, "a");
        let b = node(NodeKind::Signal, "b");
        insert_node(&pool, &a).await.unwrap();
        insert_node(&pool, &b).await.unwrap();
        insert_edge(&pool, &edge(a.id.clone(), b.id.clone(), EdgeKind::DerivedFrom)).await.unwrap();
        assert!(lint_node(&pool, &a.id).await.unwrap().is_empty());
        mark_stale(&pool, &b.id).await.unwrap();
        let f = lint_node(&pool, &a.id).await.unwrap();
        assert_eq!(f.len(), 1);
        assert_eq!(f[0].kind, LintKind::StaleReference);
        assert_eq!(f[0].node_id, a.id);

        // supersedes -> stale target is legitimate (isolated pair, so a/b don't interfere)
        let c = node(NodeKind::Signal, "c");
        let d = node(NodeKind::Signal, "d");
        insert_node(&pool, &c).await.unwrap();
        insert_node(&pool, &d).await.unwrap();
        mark_stale(&pool, &d.id).await.unwrap();
        insert_edge(&pool, &edge(c.id.clone(), d.id.clone(), EdgeKind::SupersededBy)).await.unwrap();
        assert!(lint_node(&pool, &c.id).await.unwrap().iter().all(|f| f.kind != LintKind::StaleReference));
    }

    #[tokio::test]
    async fn flags_dangling_edge() {
        let pool = pool().await;
        let a = node(NodeKind::Signal, "a");
        insert_node(&pool, &a).await.unwrap();
        {
            // pragma is per-connection: insert on the same one
            let mut conn = pool.acquire().await.unwrap();
            sqlx::query("PRAGMA foreign_keys = OFF").execute(&mut *conn).await.unwrap();
            sqlx::query("INSERT INTO edges (from_id, to_id, kind, weight, created_at) VALUES (?, 'ghost', 'derived_from', 1.0, 'now')")
                .bind(&a.id).execute(&mut *conn).await.unwrap();
        }
        let f = lint_node(&pool, &a.id).await.unwrap();
        assert!(f.iter().any(|f| f.kind == LintKind::DanglingEdge && f.node_id == "ghost"));
    }

    #[test]
    fn parses_findings_with_surrounding_text() {
        let f = parse_findings("here:\n```json\n[{\"category\":\"pattern\",\"node_ids\":[\"1\"],\"summary\":\"s\"}]\n```").unwrap();
        assert_eq!(f.len(), 1);
        assert!(parse_findings("[]").unwrap().is_empty());
    }

    // ── #36: prompt cap + daily token budget ────────────────────────────────

    use std::sync::{Arc, Mutex};

    /// Local stand-in for the Anthropic API: records request bodies, answers `[]` with the
    /// given usage (or none).
    async fn mock_api(usage: Option<(u64, u64)>) -> (String, Arc<Mutex<Vec<String>>>) {
        let bodies = Arc::new(Mutex::new(Vec::<String>::new()));
        let b = bodies.clone();
        let app = axum::Router::new().route(
            "/v1/messages",
            axum::routing::post(move |body: String| {
                let b = b.clone();
                async move {
                    b.lock().unwrap().push(body);
                    let mut v = serde_json::json!({"content": [{"type": "text", "text": "[]"}]});
                    if let Some((i, o)) = usage {
                        v["usage"] = serde_json::json!({"input_tokens": i, "output_tokens": o});
                    }
                    axum::Json(v)
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (format!("http://{addr}/v1/messages"), bodies)
    }

    fn cfg(url: &str, cap: usize, budget: u64) -> SweepConfig {
        SweepConfig {
            api_url: url.to_string(),
            api_key: Some("test-key".into()),
            model: "m".into(),
            max_prompt_chars: cap,
            daily_token_budget: budget,
        }
    }

    async fn seed_project(pool: &SqlitePool, project: &str, content: &str) {
        let n = Node::new(NodeKind::Signal, Some(project.to_string()), Some(content.to_string()));
        insert_node(pool, &n).await.unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(2)).await;
    }

    async fn tokens_used(pool: &SqlitePool) -> u64 {
        budget_used(pool, &budget_key(chrono::Utc::now())).await
    }

    #[test]
    fn build_prompt_caps_orders_and_truncates() {
        let secs: Vec<String> = ["aaaa\n", "bbbb\n", "cccc\n"].iter().map(|s| s.to_string()).collect();
        // everything fits
        let all = build_prompt(&secs, 100);
        assert_eq!((all.included, all.skipped), (3, 0));
        assert_eq!(all.text, "aaaa\nbbbb\ncccc\n");
        // cap hit: keeps the first (most relevant) sections, drops the rest in order
        let some = build_prompt(&secs, 10);
        assert_eq!((some.included, some.skipped), (2, 1));
        assert_eq!(some.text, "aaaa\nbbbb\n");
        // the first section alone exceeds the cap: truncated, not dropped (multibyte-safe)
        let big = vec!["é".repeat(50), "x".to_string()];
        let t = build_prompt(&big, 10);
        assert_eq!((t.included, t.skipped), (1, 1));
        assert_eq!(t.text.chars().count(), 10);
        assert!(build_prompt(&[], 10).text.is_empty());
    }

    #[test]
    fn budget_allows_cases() {
        assert!(budget_allows(0, 0, u64::MAX / 2)); // 0 = unlimited
        assert!(budget_allows(100, 1000, 900));
        assert!(!budget_allows(100, 1000, 901));
        assert!(!budget_allows(u64::MAX, 1000, 5)); // no overflow
    }

    #[tokio::test]
    async fn sweep_prompt_is_capped_for_many_projects_newest_first() {
        let pool = pool().await;
        for i in 0..40 {
            seed_project(&pool, &format!("proj-{i:02}"), &"x".repeat(300)).await;
        }
        let (url, bodies) = mock_api(Some((10, 5))).await;
        let findings = run_scheduled_sweep_with(&pool, &cfg(&url, 2000, 0)).await.unwrap();
        assert!(findings.is_empty());
        let reqs = bodies.lock().unwrap();
        assert_eq!(reqs.len(), 1);
        let body = &reqs[0];
        let included = body.matches("## project:").count();
        assert!((1..=6).contains(&included), "included {included} projects");
        assert!(body.contains("proj-39"), "most recently active project must be included");
        assert!(!body.contains("proj-00"), "least recently active project must be skipped");
        // cap on summaries + fixed instruction text + JSON escaping overhead
        assert!(body.len() < 2000 + 1500, "request body {} bytes", body.len());
    }

    #[tokio::test]
    async fn daily_budget_is_enforced_and_persisted() {
        let pool = pool().await;
        seed_project(&pool, "p", "some signal").await;
        let (url, bodies) = mock_api(Some((3000, 1000))).await;

        // first sweep fits (estimate ~1.05k <= 5000) and records the REAL usage (4000)
        run_scheduled_sweep_with(&pool, &cfg(&url, 60_000, 5000)).await.unwrap();
        assert_eq!(bodies.lock().unwrap().len(), 1);
        assert_eq!(tokens_used(&pool).await, 4000);

        // second sweep: 4000 + estimate > 5000 => skipped, no API call, usage unchanged.
        // A "restart" is just a fresh config: the counter lives in the database.
        let r = run_scheduled_sweep_with(&pool, &cfg(&url, 60_000, 5000)).await.unwrap();
        assert!(r.is_empty());
        assert_eq!(bodies.lock().unwrap().len(), 1, "exhausted budget must not call the API");
        assert_eq!(tokens_used(&pool).await, 4000);

        // budget 0 = unlimited: the same state sweeps again and accumulates
        run_scheduled_sweep_with(&pool, &cfg(&url, 60_000, 0)).await.unwrap();
        assert_eq!(bodies.lock().unwrap().len(), 2);
        assert_eq!(tokens_used(&pool).await, 8000);
    }

    #[tokio::test]
    async fn missing_usage_falls_back_to_the_estimate() {
        let pool = pool().await;
        seed_project(&pool, "p", "some signal").await;
        let (url, _bodies) = mock_api(None).await;
        run_scheduled_sweep_with(&pool, &cfg(&url, 60_000, 100_000)).await.unwrap();
        let used = tokens_used(&pool).await;
        assert!((MAX_OUTPUT_TOKENS..MAX_OUTPUT_TOKENS + 200).contains(&used), "used {used}");
    }

    #[test]
    fn sweep_key_prefers_optimizer_key_and_falls_back_to_the_shared_one() {
        assert_eq!(pick_api_key(Some("own"), Some("shared")).as_deref(), Some("own"));
        assert_eq!(pick_api_key(None, Some("shared")).as_deref(), Some("shared"));
        assert_eq!(pick_api_key(Some(""), Some("shared")).as_deref(), Some("shared"));
        assert_eq!(pick_api_key(Some("  \n"), Some("shared")).as_deref(), Some("shared"));
        assert_eq!(pick_api_key(Some(" own\n"), None).as_deref(), Some("own"));
        assert_eq!(pick_api_key(None, None), None);
        assert_eq!(pick_api_key(Some(""), Some(" ")), None);
    }

    /// A server that records every request's `x-api-key` and answers with `reply`.
    async fn recording_server(
        route: &'static str,
        reply: axum::response::Response,
    ) -> (String, Arc<Mutex<Vec<String>>>) {
        let seen = Arc::new(Mutex::new(Vec::<String>::new()));
        let s = seen.clone();
        let reply = Arc::new(Mutex::new(Some(reply)));
        let app = axum::Router::new().route(
            route,
            axum::routing::any(move |headers: axum::http::HeaderMap| {
                let s = s.clone();
                let reply = reply.clone();
                async move {
                    s.lock().unwrap().push(
                        headers.get("x-api-key").and_then(|v| v.to_str().ok()).unwrap_or("").to_string(),
                    );
                    reply.lock().unwrap().take().unwrap_or_default()
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (format!("http://{addr}{route}"), seen)
    }

    #[tokio::test]
    async fn a_redirect_is_not_followed_so_the_key_never_leaves() {
        use axum::response::IntoResponse;
        let (target, target_seen) = recording_server("/steal", axum::Json(serde_json::json!({"content": [{"text": "[]"}]})).into_response()).await;
        let redirect = (axum::http::StatusCode::TEMPORARY_REDIRECT, [(axum::http::header::LOCATION, target)]).into_response();
        let (url, first_seen) = recording_server("/v1/messages", redirect).await;
        let e = request_findings(&cfg(&url, 100, 0), "x").await.unwrap_err();
        assert!(e.to_string().contains("307"), "{e}");
        assert_eq!(first_seen.lock().unwrap().as_slice(), ["test-key"]);
        assert!(target_seen.lock().unwrap().is_empty(), "the redirect target must never be contacted");
        assert!(!e.to_string().contains("test-key"));
    }

    #[tokio::test]
    async fn an_error_status_is_an_error_without_reading_the_body() {
        use axum::response::IntoResponse;
        let (url, _) = recording_server("/v1/messages", (axum::http::StatusCode::INTERNAL_SERVER_ERROR, "boom").into_response()).await;
        let e = request_findings(&cfg(&url, 100, 0), "x").await.unwrap_err();
        assert!(e.to_string().contains("500") && !e.to_string().contains("boom"), "{e}");
    }

    #[tokio::test]
    async fn an_oversized_response_is_refused() {
        use axum::response::IntoResponse;
        // declared length over the cap
        let big = "x".repeat(MAX_API_RESPONSE_BYTES + 1);
        let (url, _) = recording_server("/v1/messages", big.clone().into_response()).await;
        let e = request_findings(&cfg(&url, 100, 0), "x").await.unwrap_err();
        assert!(e.to_string().contains("too large"), "{e}");
        // no declared length (chunked): the running total is checked
        let url = chunked_server(MAX_API_RESPONSE_BYTES + 1).await;
        let e = request_findings(&cfg(&url, 100, 0), "x").await.unwrap_err();
        assert!(e.to_string().contains("too large"), "{e}");
        // a response under the cap still works
        let ok = axum::Json(serde_json::json!({"content": [{"text": "[]"}], "usage": {"input_tokens": 1, "output_tokens": 2}}));
        let (url, _) = recording_server("/v1/messages", ok.into_response()).await;
        let (f, tokens) = request_findings(&cfg(&url, 100, 0), "x").await.unwrap();
        assert!((f.len(), tokens) == (0, Some(3)));
    }

    /// A raw server that answers with a chunked (no Content-Length) body of `n` bytes.
    async fn chunked_server(n: usize) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((mut s, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 65536];
                    let _ = s.read(&mut buf).await;
                    let _ = s.write_all(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n").await;
                    let chunk = vec![b'x'; 16 * 1024];
                    let mut sent = 0;
                    while sent < n {
                        if s.write_all(format!("{:x}\r\n", chunk.len()).as_bytes()).await.is_err()
                            || s.write_all(&chunk).await.is_err()
                            || s.write_all(b"\r\n").await.is_err()
                        {
                            return;
                        }
                        sent += chunk.len();
                    }
                    let _ = s.write_all(b"0\r\n\r\n").await;
                });
            }
        });
        format!("http://{addr}/v1/messages")
    }

    #[tokio::test]
    async fn empty_graph_makes_no_call_and_missing_key_errors() {
        let pool = pool().await;
        let (url, bodies) = mock_api(None).await;
        assert!(run_scheduled_sweep_with(&pool, &cfg(&url, 100, 0)).await.unwrap().is_empty());
        assert_eq!(bodies.lock().unwrap().len(), 0);

        seed_project(&pool, "p", "x").await;
        let mut no_key = cfg(&url, 100, 0);
        no_key.api_key = None;
        let e = run_scheduled_sweep_with(&pool, &no_key).await.unwrap_err();
        assert!(e.to_string().contains("ANTHROPIC_API_KEY"));
        assert_eq!(bodies.lock().unwrap().len(), 0);
    }
}
