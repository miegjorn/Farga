use axum::{body::Body, http::{Request, StatusCode}};
use farga_server::{auth::AuthConfig, docs::DocsTree, routes, state::AppState};
use sqlx::SqlitePool;
use std::{path::PathBuf, sync::Arc};
use tower::ServiceExt;

const TOKEN: &str = "s3cret-token";

async fn app(auth: AuthConfig) -> axum::Router {
    let pool = SqlitePool::connect(":memory:").await.unwrap();
    sqlx::migrate!("./migrations").run(&pool).await.unwrap();
    let state = AppState {
        pool,
        docs: Arc::new(DocsTree::new(PathBuf::from("/tmp/farga-auth-test-docs"))),
    };
    routes::router_with_auth(state, auth)
}

fn req(method: &str, uri: &str, body: &str, token: Option<&str>) -> Request<Body> {
    let mut b = Request::builder().method(method).uri(uri).header("content-type", "application/json");
    if let Some(t) = token {
        b = b.header("authorization", t);
    }
    b.body(Body::from(body.to_string())).unwrap()
}

const SIGNAL: &str = r#"{"project":"p","signals":[{"project":"p","content":"c","source":"s"}]}"#;
const AUDIT: &str = r#"{}"#;

async fn status(app: &axum::Router, r: Request<Body>) -> StatusCode {
    app.clone().oneshot(r).await.unwrap().status()
}

#[tokio::test]
async fn enforce_rejects_missing_token() {
    let app = app(AuthConfig::enforce(TOKEN)).await;
    assert_eq!(status(&app, req("POST", "/signals", SIGNAL, None)).await, StatusCode::UNAUTHORIZED);
    assert_eq!(status(&app, req("POST", "/artifacts", "{}", None)).await, StatusCode::UNAUTHORIZED);
    assert_eq!(status(&app, req("POST", "/audit", AUDIT, None)).await, StatusCode::UNAUTHORIZED);
    assert_eq!(status(&app, req("POST", "/governance", "{}", None)).await, StatusCode::UNAUTHORIZED);
    assert_eq!(status(&app, req("PUT", "/kv/ns/k", r#"{"value":1}"#, None)).await, StatusCode::UNAUTHORIZED);
    assert_eq!(status(&app, req("DELETE", "/kv/ns/k", "", None)).await, StatusCode::UNAUTHORIZED);
    assert_eq!(status(&app, req("PATCH", "/kv/ns/k", "{}", None)).await, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn enforce_rejects_wrong_token() {
    let app = app(AuthConfig::enforce(TOKEN)).await;
    for h in ["Bearer nope", "Bearer s3cret-token-extra", "Bearer s3cret", "Basic s3cret-token", "s3cret-token", "Bearer "] {
        assert_eq!(status(&app, req("POST", "/signals", SIGNAL, Some(h))).await, StatusCode::UNAUTHORIZED, "{h}");
    }
}

#[tokio::test]
async fn enforce_accepts_right_token() {
    let app = app(AuthConfig::enforce(TOKEN)).await;
    let h = format!("Bearer {TOKEN}");
    assert_eq!(status(&app, req("POST", "/signals", SIGNAL, Some(&h))).await, StatusCode::CREATED);
    assert_eq!(status(&app, req("PUT", "/kv/ns/k", r#"{"value":{"a":1}}"#, Some(&h))).await, StatusCode::NO_CONTENT);
}

#[tokio::test]
async fn off_mode_unchanged() {
    let app = app(AuthConfig::Off).await;
    assert_eq!(status(&app, req("POST", "/signals", SIGNAL, None)).await, StatusCode::CREATED);
    assert_eq!(status(&app, req("PUT", "/kv/ns/k", r#"{"value":1}"#, None)).await, StatusCode::NO_CONTENT);
    // a token sent in off mode is ignored
    assert_eq!(status(&app, req("POST", "/signals", SIGNAL, Some("Bearer whatever"))).await, StatusCode::CREATED);
}

#[tokio::test]
async fn reads_stay_open_in_enforce_mode() {
    let app = app(AuthConfig::enforce(TOKEN)).await;
    assert_eq!(status(&app, req("GET", "/health", "", None)).await, StatusCode::OK);
    assert_eq!(status(&app, req("GET", "/signals/recent?project=p", "", None)).await, StatusCode::OK);
    assert_eq!(status(&app, req("GET", "/audit", "", None)).await, StatusCode::OK);
    assert_eq!(status(&app, req("GET", "/kv/ns/k", "", None)).await, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn mcp_write_tools_need_token_read_tools_do_not() {
    let app = app(AuthConfig::enforce(TOKEN)).await;
    let write = r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"write_signal","arguments":{"project":"p","content":"c"}}}"#;
    assert_eq!(status(&app, req("POST", "/mcp", write, None)).await, StatusCode::UNAUTHORIZED);
    let h = format!("Bearer {TOKEN}");
    assert_eq!(status(&app, req("POST", "/mcp", write, Some(&h))).await, StatusCode::OK);
    let list = r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#;
    assert_eq!(status(&app, req("POST", "/mcp", list, None)).await, StatusCode::OK);
    let read = r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"list_projects","arguments":{}}}"#;
    assert_eq!(status(&app, req("POST", "/mcp", read, None)).await, StatusCode::OK);
    let batch = format!("[{list},{write}]");
    assert_eq!(status(&app, req("POST", "/mcp", &batch, None)).await, StatusCode::UNAUTHORIZED);
}
