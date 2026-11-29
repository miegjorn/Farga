//! #33: signals keep their `source`, and `GET /signals/recent` returns it plus `created_at`.

use axum::{body::Body, http::{Request, StatusCode}};
use farga_server::{docs::DocsTree, routes, state::AppState};
use sqlx::SqlitePool;
use std::{borrow::Cow, path::PathBuf, sync::Arc};
use tower::ServiceExt;

fn app_for(pool: SqlitePool) -> axum::Router {
    routes::router(AppState {
        pool,
        docs: Arc::new(DocsTree::new(PathBuf::from("/tmp/farga-source-test-docs"))),
    })
}

async fn fresh_pool() -> SqlitePool {
    let pool = SqlitePool::connect(":memory:").await.unwrap();
    sqlx::migrate!("./migrations").run(&pool).await.unwrap();
    pool
}

fn post(uri: &str, body: &str) -> Request<Body> {
    Request::builder()
        .method("POST")
        .uri(uri)
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap()
}

async fn recent(app: &axum::Router, project: &str) -> Vec<serde_json::Value> {
    let r = Request::builder()
        .uri(format!("/signals/recent?project={project}"))
        .body(Body::empty())
        .unwrap();
    let resp = app.clone().oneshot(r).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    serde_json::from_slice(&bytes).unwrap()
}

fn rest_signal(project: &str, content: &str, source: &str) -> String {
    serde_json::json!({
        "project": project,
        "signals": [{"project": project, "content": content, "source": source}]
    })
    .to_string()
}

#[tokio::test]
async fn rest_signal_source_and_created_at_round_trip() {
    let app = app_for(fresh_pool().await);
    let resp = app
        .clone()
        .oneshot(post("/signals", &rest_signal("p", "hello", "charradissa-dm-provisioning")))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);

    let list = recent(&app, "p").await;
    assert_eq!(list.len(), 1);
    assert_eq!(list[0]["content"], "hello");
    assert_eq!(list[0]["project"], "p");
    assert_eq!(list[0]["source"], "charradissa-dm-provisioning");
    let ts = list[0]["created_at"].as_str().unwrap();
    chrono::DateTime::parse_from_rfc3339(ts).expect("created_at must be RFC 3339");
}

#[tokio::test]
async fn mcp_write_signal_persists_source_and_defaults_to_agent() {
    let app = app_for(fresh_pool().await);
    for (args, _) in [
        (serde_json::json!({"project": "m", "content": "with source", "source": "sre-watchdog"}), ()),
        (serde_json::json!({"project": "m", "content": "no source"}), ()),
    ] {
        let body = serde_json::json!({
            "jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": {"name": "write_signal", "arguments": args}
        })
        .to_string();
        let resp = app.clone().oneshot(post("/mcp", &body)).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
    }
    let list = recent(&app, "m").await;
    assert_eq!(list.len(), 2);
    let find = |c: &str| list.iter().find(|e| e["content"] == c).unwrap().clone();
    assert_eq!(find("with source")["source"], "sre-watchdog");
    assert_eq!(find("no source")["source"], "agent");
}

#[tokio::test]
async fn source_is_sanitised_and_truncated() {
    let app = app_for(fresh_pool().await);
    let long = "s".repeat(500);
    for (content, source) in [("ctl", "a\nb\u{7}c"), ("long", long.as_str()), ("blank", "   ")] {
        let resp = app.clone().oneshot(post("/signals", &rest_signal("s", content, source))).await.unwrap();
        assert_eq!(resp.status(), StatusCode::CREATED);
    }
    let list = recent(&app, "s").await;
    let find = |c: &str| list.iter().find(|e| e["content"] == c).unwrap()["source"].as_str().unwrap().to_string();
    assert_eq!(find("ctl"), "a?b?c");
    assert_eq!(find("long").chars().count(), 64);
    // a source that cleans to nothing is not stored and reads back as unknown
    assert_eq!(find("blank"), "unknown");
}

#[tokio::test]
async fn recent_is_still_newest_first() {
    let app = app_for(fresh_pool().await);
    for c in ["first", "second", "third"] {
        app.clone().oneshot(post("/signals", &rest_signal("o", c, "t"))).await.unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    let order: Vec<String> = recent(&app, "o").await.iter().map(|e| e["content"].as_str().unwrap().to_string()).collect();
    assert_eq!(order, ["third", "second", "first"]);
}

/// Migration 006 must be safe on an existing database: data written under the pre-006
/// schema survives, reads back as source "unknown", and new writes then store a source.
#[tokio::test]
async fn migration_006_upgrades_an_existing_database() {
    let pool = SqlitePool::connect(":memory:").await.unwrap();

    // Bring the schema to the previous state (migrations 001..=005 only).
    let mut old = sqlx::migrate!("./migrations");
    old.migrations = Cow::Owned(old.migrations.iter().filter(|m| m.version <= 5).cloned().collect());
    assert!(old.migrations.iter().all(|m| m.version <= 5) && !old.migrations.is_empty());
    old.run(&pool).await.unwrap();
    let cols: Vec<(String,)> = sqlx::query_as("SELECT name FROM pragma_table_info('nodes')").fetch_all(&pool).await.unwrap();
    assert!(!cols.iter().any(|c| c.0 == "source"), "pre-006 schema must not have `source`");

    // A legacy signal written before the upgrade.
    sqlx::query(
        "INSERT INTO nodes (id, kind, project, content, created_at, updated_at, stale)
         VALUES ('legacy-1', 'Signal', 'up', 'old signal', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', 0)",
    )
    .execute(&pool)
    .await
    .unwrap();

    // Apply the rest (006) on top, exactly as server startup does.
    sqlx::migrate!("./migrations").run(&pool).await.unwrap();

    let app = app_for(pool.clone());
    let before = recent(&app, "up").await;
    assert_eq!(before.len(), 1);
    assert_eq!(before[0]["content"], "old signal");
    assert_eq!(before[0]["source"], "unknown");
    assert_eq!(before[0]["created_at"], "2026-01-01T00:00:00+00:00");

    app.clone().oneshot(post("/signals", &rest_signal("up", "new signal", "post-upgrade"))).await.unwrap();
    let after = recent(&app, "up").await;
    assert_eq!(after.len(), 2);
    assert_eq!(after[0]["content"], "new signal");
    assert_eq!(after[0]["source"], "post-upgrade");
}
