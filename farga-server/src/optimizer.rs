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

// ── Scheduled sweep (skeleton) ─────────────────────────────────────────────

const DEFAULT_SWEEP_MODEL: &str = "claude-sonnet-4-6";
const DEFAULT_SWEEP_INTERVAL_HOURS: u64 = 24;
const SWEEP_ITEMS_PER_PROJECT: i64 = 20;

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct SweepFinding {
    /// stale_content | conflict | pattern | fondament_candidate
    pub category: String,
    pub node_ids: Vec<String>,
    pub summary: String,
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
            Ok(findings) => tracing::info!("optimizer sweep: {} finding(s)", findings.len()),
            Err(e) => tracing::error!("optimizer sweep failed: {e}"),
        }
    }
}

/// One sweep: summarize recent live signals/artifacts per project, ask the LLM for
/// findings, log and return them. Does not open PRs (follow-up work).
pub async fn run_scheduled_sweep(pool: &SqlitePool) -> Result<Vec<SweepFinding>> {
    let projects: Vec<(String,)> = sqlx::query_as(
        "SELECT DISTINCT project FROM nodes WHERE project IS NOT NULL AND stale = 0 AND kind IN ('Signal','Artifact')",
    )
    .fetch_all(pool)
    .await?;

    let mut summaries = String::new();
    for (project,) in &projects {
        let rows: Vec<(String, String, Option<String>)> = sqlx::query_as(
            "SELECT id, kind, content FROM nodes WHERE project = ? AND stale = 0 AND kind IN ('Signal','Artifact')
             ORDER BY created_at DESC LIMIT ?",
        )
        .bind(project)
        .bind(SWEEP_ITEMS_PER_PROJECT)
        .fetch_all(pool)
        .await?;
        summaries.push_str(&format!("## project: {project}\n"));
        for (id, kind, content) in rows {
            let c: String = content.unwrap_or_default().chars().take(400).collect();
            summaries.push_str(&format!("- [{id}] {kind}: {c}\n"));
        }
    }
    if summaries.is_empty() {
        return Ok(vec![]);
    }

    let findings = request_findings(&summaries).await?;
    for f in &findings {
        tracing::info!(category = %f.category, nodes = ?f.node_ids, "optimizer finding: {}", f.summary);
    }
    Ok(findings)
}

async fn request_findings(summaries: &str) -> Result<Vec<SweepFinding>> {
    let api_key = std::env::var("ANTHROPIC_API_KEY")
        .map_err(|_| anyhow::anyhow!("ANTHROPIC_API_KEY not set"))?;
    let model = std::env::var("OPTIMIZER_MODEL")
        .ok()
        .filter(|m| !m.trim().is_empty())
        .unwrap_or_else(|| DEFAULT_SWEEP_MODEL.to_string());

    let prompt = format!(
        "You review a knowledge graph. Given recent signals and artifacts, report improvement \
         opportunities. Respond with ONLY a JSON array; each item: \
         {{\"category\": \"stale_content|conflict|pattern|fondament_candidate\", \
         \"node_ids\": [ids from the list], \"summary\": \"one sentence\"}}. \
         Return [] if nothing is worth reporting.\n\n{summaries}"
    );
    let body = serde_json::json!({
        "model": model,
        "max_tokens": 1024,
        "messages": [{"role": "user", "content": prompt}]
    });
    let resp = reqwest::Client::new()
        .post("https://api.anthropic.com/v1/messages")
        .header("x-api-key", api_key)
        .header("anthropic-version", "2023-06-01")
        .header("content-type", "application/json")
        .json(&body)
        .send()
        .await?
        .error_for_status()?;
    let json: serde_json::Value = resp.json().await?;
    let text = json["content"][0]["text"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("unexpected Anthropic response shape"))?;
    parse_findings(text)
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
}
