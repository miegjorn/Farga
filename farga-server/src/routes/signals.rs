use axum::{extract::{Query, State}, http::StatusCode, Json};
use farga_core::types::{Node, NodeKind, Signal};
use serde::Deserialize;
use crate::{db::{clean_source, insert_node_with_source}, optimizer::spawn_lint, state::AppState};
use serde::Serialize;

#[derive(Deserialize)]
pub struct WriteSignalsReq {
    pub project: String,
    pub signals: Vec<Signal>,
}

pub async fn post_signals(
    State(s): State<AppState>,
    Json(req): Json<WriteSignalsReq>,
) -> StatusCode {
    for sig in &req.signals {
        let node = Node::new(NodeKind::Signal, Some(req.project.clone()), Some(sig.content.clone()));
        let source = clean_source(&sig.source);
        if let Err(e) = insert_node_with_source(&s.pool, &node, source.as_deref()).await {
            tracing::error!("insert signal failed: {}", e);
            return StatusCode::INTERNAL_SERVER_ERROR;
        }
        spawn_lint(&s, &node.id);
    }
    StatusCode::CREATED
}

#[derive(Deserialize)]
pub struct RecentQuery { pub project: String, pub since: Option<String> }

/// Raw row: content, project, source, created_at.
type SignalRow = (Option<String>, Option<String>, Option<String>, String);

/// A `Signal` plus its creation time. Additive: old clients that deserialize into
/// `Signal` ignore the extra `created_at` field.
#[derive(Serialize)]
pub struct RecentSignal {
    pub project: String,
    pub content: String,
    /// Writer-supplied source; `"unknown"` for signals written before it was stored.
    pub source: String,
    /// RFC 3339 creation time.
    pub created_at: String,
}

pub async fn get_recent_signals(
    State(s): State<AppState>,
    Query(q): Query<RecentQuery>,
) -> Json<Vec<RecentSignal>> {
    let rows: Vec<SignalRow> = sqlx::query_as(
        "SELECT content, project, source, created_at FROM nodes WHERE kind = 'Signal' AND project = ? AND stale = 0 ORDER BY created_at DESC LIMIT 100"
    )
    .bind(&q.project)
    .fetch_all(&s.pool)
    .await
    .unwrap_or_default();

    Json(rows.into_iter().map(|(content, project, source, created_at)| RecentSignal {
        project: project.unwrap_or_default(),
        content: content.unwrap_or_default(),
        // Re-clean on read (defence in depth); NULL/legacy rows read as "unknown".
        source: source.as_deref().and_then(clean_source).unwrap_or_else(|| "unknown".into()),
        created_at,
    }).collect())
}
