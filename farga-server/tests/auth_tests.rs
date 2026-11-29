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
    // Real clients (and hyper) send Content-Length; oneshot does not add it.
    let mut b = Request::builder()
        .method(method)
        .uri(uri)
        .header("content-type", "application/json")
        .header("content-length", body.len());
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

const ADMIN: &str = "Bearer s3cret-token";

fn call(name: &str) -> String {
    format!(r#"{{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{{"name":"{name}","arguments":{{}}}}}}"#)
}

/// Pin MCP_READ_TOOLS to the real tool list: every entry must exist, and every
/// tool not in the allowlist must demand the token.
#[tokio::test]
async fn mcp_read_allowlist_matches_real_tool_list() {
    use farga_server::auth::MCP_READ_TOOLS;
    let app = app(AuthConfig::enforce(TOKEN)).await;
    let list = r#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#;
    let resp = app.clone().oneshot(req("POST", "/mcp", list, None)).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    let v: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    let names: Vec<String> = v["result"]["tools"]
        .as_array()
        .expect("tools/list result")
        .iter()
        .map(|t| t["name"].as_str().unwrap().to_string())
        .collect();
    assert!(!names.is_empty());
    for r in MCP_READ_TOOLS {
        assert!(names.iter().any(|n| n == r), "MCP_READ_TOOLS entry '{r}' is not a real tool");
    }
    for n in &names {
        let st = status(&app, req("POST", "/mcp", &call(n), None)).await;
        if MCP_READ_TOOLS.contains(&n.as_str()) {
            assert_ne!(st, StatusCode::UNAUTHORIZED, "read tool {n} should be open");
        } else {
            assert_eq!(st, StatusCode::UNAUTHORIZED, "write tool {n} must need the token");
        }
    }
}

#[tokio::test]
async fn mcp_fails_closed_on_odd_bodies() {
    let app = app(AuthConfig::enforce(TOKEN)).await;
    for body in [
        "not json",
        "",
        "[]garbage",
        r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"no_such_tool"}}"#,
        r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{}}"#,
        r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":5}}"#,
        r#"{"jsonrpc":"2.0","id":1,"method":"tools/call"}"#,
    ] {
        assert_eq!(status(&app, req("POST", "/mcp", body, None)).await, StatusCode::UNAUTHORIZED, "{body}");
    }
}

#[tokio::test]
async fn mcp_batch_with_write_and_valid_token_passes_auth() {
    let app = app(AuthConfig::enforce(TOKEN)).await;
    let batch = format!("[{},{}]", call("list_projects"), call("write_signal"));
    assert_eq!(status(&app, req("POST", "/mcp", &batch, None)).await, StatusCode::UNAUTHORIZED);
    // With the token the middleware lets it through (the handler may still reject a batch; just not with 401).
    assert_ne!(status(&app, req("POST", "/mcp", &batch, Some(ADMIN))).await, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn mcp_oversized_unauthenticated_body_is_rejected() {
    let app = app(AuthConfig::enforce(TOKEN)).await;
    let big = format!(r#"{{"method":"tools/list","pad":"{}"}}"#, "a".repeat(3 * 1024 * 1024));
    assert_eq!(status(&app, req("POST", "/mcp", &big, None)).await, StatusCode::PAYLOAD_TOO_LARGE);
}

#[tokio::test]
async fn kv_patch_and_delete_with_valid_token() {
    let app = app(AuthConfig::enforce(TOKEN)).await;
    assert_eq!(status(&app, req("PUT", "/kv/ns/k", r#"{"value":{"a":1}}"#, Some(ADMIN))).await, StatusCode::NO_CONTENT);
    for (m, body) in [("PATCH", r#"{"value":{"a":2}}"#), ("DELETE", "")] {
        assert_eq!(status(&app, req(m, "/kv/ns/k", body, None)).await, StatusCode::UNAUTHORIZED, "{m} no token");
        let st = status(&app, req(m, "/kv/ns/k", body, Some(ADMIN))).await;
        assert!(st.is_success(), "{m} with token gave {st}");
    }
}

// ── token rotation (#24) ──────────────────────────────────────────────────────

#[tokio::test]
async fn rotation_accepts_current_and_previous_but_nothing_else() {
    let app = app(AuthConfig::enforce_with_previous("new-token", Some("old-token"))).await;
    for t in ["new-token", "old-token"] {
        let h = format!("Bearer {t}");
        assert_eq!(status(&app, req("POST", "/signals", SIGNAL, Some(&h))).await, StatusCode::CREATED, "{t}");
        let write = call("write_signal");
        assert_ne!(status(&app, req("POST", "/mcp", &write, Some(&h))).await, StatusCode::UNAUTHORIZED, "mcp {t}");
    }
    for bad in ["Bearer older-token", "Bearer new-tokenx", "Bearer ", "Basic new-token"] {
        assert_eq!(status(&app, req("POST", "/signals", SIGNAL, Some(bad))).await, StatusCode::UNAUTHORIZED, "{bad}");
    }
}

#[tokio::test]
async fn dropping_previous_token_revokes_it() {
    let app = app(AuthConfig::enforce_with_previous("new-token", None)).await;
    assert_eq!(status(&app, req("POST", "/signals", SIGNAL, Some("Bearer old-token"))).await, StatusCode::UNAUTHORIZED);
    assert_eq!(status(&app, req("POST", "/signals", SIGNAL, Some("Bearer new-token"))).await, StatusCode::CREATED);
}

/// The 401 must not reveal whether a token was close, current, or previous.
#[tokio::test]
async fn rejection_response_is_identical_for_all_failures() {
    let app = app(AuthConfig::enforce_with_previous("new-token", Some("old-token"))).await;
    let mut seen = Vec::new();
    for h in [None, Some("Bearer nope"), Some("Bearer new-tokenx"), Some("Bearer old-tokenx")] {
        let resp = app.clone().oneshot(req("POST", "/signals", SIGNAL, h)).await.unwrap();
        let st = resp.status();
        let www = resp.headers().get("www-authenticate").cloned();
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        seen.push((st, www, body));
    }
    assert!(seen.windows(2).all(|w| w[0] == w[1]), "responses differ: {seen:?}");
    assert_eq!(seen[0].0, StatusCode::UNAUTHORIZED);
}

// ── off-mode would-reject accounting + GET /auth/status (#27) ─────────────────

async fn get_json(app: &axum::Router, uri: &str) -> serde_json::Value {
    let resp = app.clone().oneshot(req("GET", uri, "", None)).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    serde_json::from_slice(&bytes).unwrap()
}

#[tokio::test]
async fn off_mode_counts_would_reject_without_blocking() {
    let app = app(AuthConfig::Off).await;
    // no header -> counted, still served exactly as before
    assert_eq!(status(&app, req("POST", "/signals", SIGNAL, None)).await, StatusCode::CREATED);
    assert_eq!(status(&app, req("PUT", "/kv/ns/k", r#"{"value":1}"#, None)).await, StatusCode::NO_CONTENT);
    // any bearer present -> not counted (presence-only check without a configured token)
    assert_eq!(status(&app, req("POST", "/signals", SIGNAL, Some("Bearer whatever"))).await, StatusCode::CREATED);
    // reads are never counted
    assert_eq!(status(&app, req("GET", "/health", "", None)).await, StatusCode::OK);
    // MCP: a read tool is fine, a write tool without a header is counted
    assert_ne!(status(&app, req("POST", "/mcp", &call("list_projects"), None)).await, StatusCode::UNAUTHORIZED);
    assert_ne!(status(&app, req("POST", "/mcp", &call("write_signal"), None)).await, StatusCode::UNAUTHORIZED);

    let st = get_json(&app, "/auth/status").await;
    assert_eq!(st["mode"], "off");
    assert_eq!(st["check"], "presence");
    assert_eq!(st["would_reject_total"], 3);
    assert_eq!(st["by_route"]["POST /signals"], 1);
    assert_eq!(st["by_route"]["PUT /kv/*path"], 1);
    assert_eq!(st["by_route"]["POST /mcp"], 1);
}

#[tokio::test]
async fn off_mode_with_configured_token_checks_validity() {
    let cfg = AuthConfig::from_parts(Some("off"), Some(TOKEN), None).unwrap();
    let app = app(cfg).await;
    assert_eq!(status(&app, req("POST", "/signals", SIGNAL, Some("Bearer wrong"))).await, StatusCode::CREATED);
    assert_eq!(status(&app, req("POST", "/signals", SIGNAL, Some(ADMIN))).await, StatusCode::CREATED);
    let st = get_json(&app, "/auth/status").await;
    assert_eq!(st["check"], "token");
    assert_eq!(st["would_reject_total"], 1);
    // the token itself is never exposed
    assert!(!st.to_string().contains(TOKEN));
}

#[tokio::test]
async fn auth_status_in_enforce_mode_reports_zero_and_no_token() {
    let app = app(AuthConfig::enforce_with_previous(TOKEN, Some("old-secret"))).await;
    assert_eq!(status(&app, req("POST", "/signals", SIGNAL, None)).await, StatusCode::UNAUTHORIZED);
    let st = get_json(&app, "/auth/status").await;
    assert_eq!(st["mode"], "enforce");
    assert_eq!(st["would_reject_total"], 0);
    let s = st.to_string();
    assert!(!s.contains(TOKEN) && !s.contains("old-secret"));
}

#[tokio::test]
async fn off_mode_route_table_is_bounded() {
    let app = app(AuthConfig::Off).await;
    for i in 0..200 {
        let _ = status(&app, req("POST", &format!("/nope/{i}"), "{}", None)).await;
    }
    let st = get_json(&app, "/auth/status").await;
    // (the exact bound is unit-tested in auth.rs; here: whatever the router does with
    // unmatched paths, the table stays capped)
    assert!(st["by_route"].as_object().unwrap().len() <= 65);
}

#[tokio::test]
async fn off_mode_oversized_mcp_body_is_left_untouched() {
    let app = app(AuthConfig::Off).await;
    let big = format!(r#"{{"jsonrpc":"2.0","id":1,"method":"tools/list","pad":"{}"}}"#, "a".repeat(3 * 1024 * 1024));
    // Not inspected: the middleware passes it through untouched (the handler's own Json
    // limit may still answer 413, as before this change) and only notes it.
    let _ = status(&app, req("POST", "/mcp", &big, None)).await;
    let st = get_json(&app, "/auth/status").await;
    assert_eq!(st["would_reject_total"], 0);
    assert_eq!(st["mcp_uninspected_total"], 1);
}

// ── would-reject caller attribution (#32) ─────────────────────────────────────

fn from_peer(mut r: Request<Body>, ip: &str, ua: Option<&str>, source: Option<&str>) -> Request<Body> {
    use axum::extract::ConnectInfo;
    let addr: std::net::SocketAddr = format!("{ip}:40000").parse().unwrap();
    r.extensions_mut().insert(ConnectInfo(addr));
    if let Some(ua) = ua {
        r.headers_mut().insert("user-agent", ua.parse().unwrap());
    }
    if let Some(s) = source {
        r.headers_mut().insert("x-farga-source", s.parse().unwrap());
    }
    r
}

#[tokio::test]
async fn auth_status_attributes_would_reject_callers() {
    let app = app(AuthConfig::Off).await;
    for _ in 0..2 {
        let r = from_peer(req("POST", "/signals", SIGNAL, None), "10.0.0.7", Some("curl/8.0"), Some("charradissa-dm"));
        assert_eq!(status(&app, r).await, StatusCode::CREATED);
    }
    let r = from_peer(req("POST", "/signals", SIGNAL, None), "10.0.0.8", None, None);
    assert_eq!(status(&app, r).await, StatusCode::CREATED);
    // a caller that does send a bearer is never listed
    let r = from_peer(req("POST", "/signals", SIGNAL, Some("Bearer ok")), "10.0.0.9", Some("good/1"), None);
    assert_eq!(status(&app, r).await, StatusCode::CREATED);

    let st = get_json(&app, "/auth/status").await;
    let list = st["would_reject_sources"].as_array().unwrap();
    assert_eq!(list.len(), 2, "{list:?}");
    let a = list.iter().find(|e| e["peer_ip"] == "10.0.0.7").unwrap();
    assert_eq!(a["count"], 2);
    assert_eq!(a["route"], "POST /signals");
    assert_eq!(a["user_agent"], "curl/8.0");
    assert_eq!(a["source"], "charradissa-dm");
    assert!(a["last_seen"].as_str().unwrap().contains('T'));
    let b = list.iter().find(|e| e["peer_ip"] == "10.0.0.8").unwrap();
    assert_eq!(b["user_agent"], "");
    assert!(list.iter().all(|e| e["peer_ip"] != "10.0.0.9"));
    assert_eq!(st["would_reject_total"], 3);
}

#[tokio::test]
async fn auth_status_callers_are_bounded_and_sanitised_and_never_leak_tokens() {
    let cfg = AuthConfig::from_parts(Some("off"), Some(TOKEN), None).unwrap();
    let app = app(cfg).await;
    for i in 0..100 {
        let ua = format!("agent-{i}-{}", "z".repeat(300));
        let r = from_peer(req("POST", "/signals", SIGNAL, Some("Bearer wrong-secret-abc")), &format!("10.9.0.{i}"), Some(&ua), None);
        let _ = status(&app, r).await;
    }
    let st = get_json(&app, "/auth/status").await;
    let list = st["would_reject_sources"].as_array().unwrap();
    assert!(list.len() <= 32, "len {}", list.len());
    assert_eq!(st["evicted_total"], 100 - 32);
    assert!(list.iter().all(|e| e["user_agent"].as_str().unwrap().chars().count() <= 64));
    let s = st.to_string();
    assert!(!s.contains("wrong-secret-abc") && !s.contains(TOKEN));
}

#[tokio::test]
async fn enforce_mode_status_has_no_sources() {
    let app = app(AuthConfig::enforce(TOKEN)).await;
    let r = from_peer(req("POST", "/signals", SIGNAL, None), "10.0.0.7", Some("x"), None);
    assert_eq!(status(&app, r).await, StatusCode::UNAUTHORIZED);
    let st = get_json(&app, "/auth/status").await;
    assert_eq!(st["would_reject_sources"].as_array().unwrap().len(), 0);
}

#[tokio::test]
async fn x_forwarded_for_is_ignored_peer_is_the_socket_ip() {
    let app = app(AuthConfig::Off).await;
    let mut r = from_peer(req("POST", "/signals", SIGNAL, None), "10.0.0.7", None, None);
    r.headers_mut().insert("x-forwarded-for", "6.6.6.6".parse().unwrap());
    r.headers_mut().insert("forwarded", "for=7.7.7.7".parse().unwrap());
    r.headers_mut().insert("x-real-ip", "8.8.8.8".parse().unwrap());
    assert_eq!(status(&app, r).await, StatusCode::CREATED);
    let st = get_json(&app, "/auth/status").await;
    let list = st["would_reject_sources"].as_array().unwrap();
    assert_eq!(list.len(), 1);
    assert_eq!(list[0]["peer_ip"], "10.0.0.7");
    let s = st.to_string();
    assert!(!s.contains("6.6.6.6") && !s.contains("7.7.7.7") && !s.contains("8.8.8.8"));
}

#[tokio::test]
async fn missing_connect_info_reports_unknown_peer() {
    let app = app(AuthConfig::Off).await;
    // no ConnectInfo extension (oneshot has no socket)
    assert_eq!(status(&app, req("POST", "/signals", SIGNAL, None)).await, StatusCode::CREATED);
    let st = get_json(&app, "/auth/status").await;
    assert_eq!(st["would_reject_sources"][0]["peer_ip"], "unknown");
}

#[tokio::test]
async fn source_header_is_capped_at_48_chars_and_labels_are_allowlisted() {
    let app = app(AuthConfig::Off).await;
    let src = format!("{}<b>\"x\"", "s".repeat(200));
    let r = from_peer(req("POST", "/signals", SIGNAL, None), "10.0.0.7", Some("evil<script>alert(1)</script>/1.0"), Some(&src));
    assert_eq!(status(&app, r).await, StatusCode::CREATED);
    let st = get_json(&app, "/auth/status").await;
    let e = &st["would_reject_sources"][0];
    assert_eq!(e["source"].as_str().unwrap().chars().count(), 48);
    let ua = e["user_agent"].as_str().unwrap();
    assert_eq!(ua, "evil?script?alert(1)?/script?/1.0");
    let all = st.to_string();
    assert!(!all.contains('<') && !all.contains('>'));
}

#[tokio::test]
async fn secrets_in_query_string_or_body_never_reach_auth_status() {
    let app = app(AuthConfig::Off).await;
    let body = r#"{"project":"p","signals":[{"project":"p","content":"BODYSECRET-123","source":"s"}]}"#;
    let r = from_peer(req("POST", "/signals?api_key=QUERYSECRET-456", body, None), "10.0.0.7", None, None);
    assert_eq!(status(&app, r).await, StatusCode::CREATED);
    let r = from_peer(req("POST", "/mcp", &call("write_signal").replace("write_signal", "write_signal\",\"x\":\"MCPSECRET-789"), None), "10.0.0.7", None, None);
    let _ = status(&app, r).await;
    let st = get_json(&app, "/auth/status").await;
    let all = st.to_string();
    assert!(!all.contains("QUERYSECRET") && !all.contains("BODYSECRET") && !all.contains("MCPSECRET"), "{all}");
    let routes: Vec<&str> = st["would_reject_sources"].as_array().unwrap().iter().map(|e| e["route"].as_str().unwrap()).collect();
    assert!(routes.contains(&"POST /signals") && routes.contains(&"POST /mcp"), "{routes:?}");
}

// ── enforce-mode 401 accounting + attribution (#37) ───────────────────────────

#[tokio::test]
async fn enforce_counts_and_attributes_401s() {
    let app = app(AuthConfig::enforce(TOKEN)).await;
    // 3 unsigned writes from peer A, 1 from peer B, 1 with a wrong token from B
    for _ in 0..3 {
        let r = from_peer(req("POST", "/signals", SIGNAL, None), "10.0.0.7", Some("svc/1.0"), Some("charradissa-dm"));
        assert_eq!(status(&app, r).await, StatusCode::UNAUTHORIZED);
    }
    let r = from_peer(req("POST", "/signals", SIGNAL, None), "10.0.0.8", None, None);
    assert_eq!(status(&app, r).await, StatusCode::UNAUTHORIZED);
    let r = from_peer(req("POST", "/signals", SIGNAL, Some("Bearer wrong-secret-xyz")), "10.0.0.8", None, None);
    assert_eq!(status(&app, r).await, StatusCode::UNAUTHORIZED);
    // an unsigned MCP write tool call is rejected and counted under POST /mcp
    let r = from_peer(req("POST", "/mcp", &call("write_signal"), None), "10.0.0.9", Some("agent/2"), None);
    assert_eq!(status(&app, r).await, StatusCode::UNAUTHORIZED);
    // never counted: valid token, reads, MCP read tool, MCP tools/list
    let r = from_peer(req("POST", "/signals", SIGNAL, Some(ADMIN)), "10.0.0.1", None, None);
    assert_eq!(status(&app, r).await, StatusCode::CREATED);
    assert_eq!(status(&app, from_peer(req("GET", "/health", "", None), "10.0.0.1", None, None)).await, StatusCode::OK);
    assert_ne!(status(&app, from_peer(req("POST", "/mcp", &call("list_projects"), None), "10.0.0.1", None, None)).await, StatusCode::UNAUTHORIZED);

    let st = get_json(&app, "/auth/status").await;
    assert_eq!(st["mode"], "enforce");
    assert_eq!(st["check"], "token");
    assert_eq!(st["rejected_total"], 6);
    assert_eq!(st["rejected_by_route"]["POST /signals"], 5);
    assert_eq!(st["rejected_by_route"]["POST /mcp"], 1);
    // off-mode fields stay empty in enforce mode
    assert_eq!(st["would_reject_total"], 0);
    assert_eq!(st["would_reject_sources"].as_array().unwrap().len(), 0);

    let list = st["rejected_sources"].as_array().unwrap();
    let a = list.iter().find(|e| e["peer_ip"] == "10.0.0.7").unwrap();
    assert_eq!((a["count"].as_u64(), a["route"].as_str(), a["user_agent"].as_str(), a["source"].as_str()),
               (Some(3), Some("POST /signals"), Some("svc/1.0"), Some("charradissa-dm")));
    // peer B: the unsigned and the wrong-token request share (route, peer, ua, source) => one entry
    let b = list.iter().find(|e| e["peer_ip"] == "10.0.0.8").unwrap();
    assert_eq!(b["count"], 2);
    assert_eq!(list.iter().find(|e| e["peer_ip"] == "10.0.0.9").unwrap()["route"], "POST /mcp");
    assert!(list.iter().all(|e| e["peer_ip"] != "10.0.0.1"));
    // no token material anywhere, including the wrong token that was presented
    let all = st.to_string();
    assert!(!all.contains(TOKEN) && !all.contains("wrong-secret-xyz"), "{all}");
}

#[tokio::test]
async fn enforce_rejection_tables_are_bounded() {
    let app = app(AuthConfig::enforce(TOKEN)).await;
    for i in 0..100 {
        let ua = format!("agent-{i}");
        let r = from_peer(req("POST", "/signals", SIGNAL, None), &format!("10.9.0.{i}"), Some(&ua), None);
        assert_eq!(status(&app, r).await, StatusCode::UNAUTHORIZED);
    }
    let st = get_json(&app, "/auth/status").await;
    assert_eq!(st["rejected_total"], 100);
    assert_eq!(st["rejected_sources"].as_array().unwrap().len(), 32);
    assert_eq!(st["rejected_evicted_total"], 100 - 32);
    assert!(st["rejected_by_route"].as_object().unwrap().len() <= 129);
}

#[tokio::test]
async fn off_mode_leaves_rejected_fields_empty() {
    let app = app(AuthConfig::Off).await;
    let r = from_peer(req("POST", "/signals", SIGNAL, None), "10.0.0.7", None, None);
    assert_eq!(status(&app, r).await, StatusCode::CREATED);
    let st = get_json(&app, "/auth/status").await;
    assert_eq!(st["would_reject_total"], 1);
    assert_eq!(st["rejected_total"], 0);
    assert_eq!(st["rejected_sources"].as_array().unwrap().len(), 0);
}

// ── review hardening: bucketing, per-peer cap, 413, sanitisation (#37) ────────

#[tokio::test]
async fn enforce_buckets_unmatched_paths_and_odd_methods() {
    let app = app(AuthConfig::enforce(TOKEN)).await;
    // 200 unsigned writes to distinct, crafted, unmatched paths
    for i in 0..200 {
        let r = from_peer(req("POST", &format!("/nope/%3Cscript%3E{i}"), "{}", None), "10.0.0.7", None, None);
        assert_eq!(status(&app, r).await, StatusCode::UNAUTHORIZED);
    }
    // and with attacker-chosen method tokens, on an unmatched and on a matched path
    for (i, m) in ["BREW", "X-ATTACKER-1", "PROPFIND", "WEIRD"].iter().enumerate() {
        let r = from_peer(req(m, &format!("/also-nope/{i}"), "{}", None), "10.0.0.7", None, None);
        assert_eq!(status(&app, r).await, StatusCode::UNAUTHORIZED);
        let r = from_peer(req(m, "/signals", "{}", None), "10.0.0.7", None, None);
        assert_eq!(status(&app, r).await, StatusCode::UNAUTHORIZED);
    }
    // a legitimate rejection afterwards is still attributed on its own key
    let r = from_peer(req("PUT", "/kv/ns/k", "{}", None), "10.0.0.8", None, None);
    assert_eq!(status(&app, r).await, StatusCode::UNAUTHORIZED);

    let st = get_json(&app, "/auth/status").await;
    let by = st["rejected_by_route"].as_object().unwrap();
    let keys: Vec<&String> = by.keys().collect();
    assert!(by.len() <= 5, "keys: {keys:?}");
    assert_eq!(by["POST <unmatched>"], 200);
    assert_eq!(by["OTHER <unmatched>"], 4);
    assert_eq!(by["OTHER /signals"], 4);
    assert_eq!(by["PUT /kv/*path"], 1, "legitimate route keeps its own attribution");
    let all = st.to_string();
    assert!(!all.contains("nope") && !all.contains("script") && !all.contains("BREW") && !all.contains("PROPFIND"), "{all}");
    assert!(st["rejected_sources"].as_array().unwrap().iter().all(|e| {
        let r = e["route"].as_str().unwrap();
        r.starts_with("POST <unmatched>") || r.starts_with("OTHER ") || r.starts_with("PUT /kv")
    }));
}

#[tokio::test]
async fn off_mode_buckets_unmatched_paths_too() {
    let app = app(AuthConfig::Off).await;
    for i in 0..100 {
        let r = from_peer(req("POST", &format!("/nope/{i}"), "{}", None), "10.0.0.7", None, None);
        let _ = status(&app, r).await;
    }
    let r = from_peer(req("BREW", "/signals", "{}", None), "10.0.0.7", None, None);
    let _ = status(&app, r).await;
    let st = get_json(&app, "/auth/status").await;
    let by = st["by_route"].as_object().unwrap();
    assert!(by.len() <= 3, "{by:?}");
    assert!(!st.to_string().contains("nope"));
}

#[tokio::test]
async fn one_hostile_peer_cannot_evict_legitimate_callers() {
    let app = app(AuthConfig::enforce(TOKEN)).await;
    for ip in ["10.0.0.1", "10.0.0.2", "10.0.0.3"] {
        let r = from_peer(req("POST", "/signals", SIGNAL, None), ip, Some("legit/1"), None);
        assert_eq!(status(&app, r).await, StatusCode::UNAUTHORIZED);
    }
    for i in 0..120 {
        let ua = format!("evil-{i}");
        let r = from_peer(req("POST", "/signals", SIGNAL, None), "10.6.6.6", Some(&ua), None);
        assert_eq!(status(&app, r).await, StatusCode::UNAUTHORIZED);
    }
    let st = get_json(&app, "/auth/status").await;
    let list = st["rejected_sources"].as_array().unwrap();
    assert_eq!(list.iter().filter(|e| e["peer_ip"] == "10.6.6.6").count(), 4);
    for ip in ["10.0.0.1", "10.0.0.2", "10.0.0.3"] {
        assert!(list.iter().any(|e| e["peer_ip"] == ip), "{ip} must survive");
    }
    assert_eq!(st["rejected_total"], 123);
}

#[tokio::test]
async fn enforce_oversize_unsigned_mcp_body_is_413_counted_and_logged() {
    let app = app(AuthConfig::enforce(TOKEN)).await;
    let big = format!(r#"{{"method":"tools/list","pad":"{}"}}"#, "a".repeat(3 * 1024 * 1024));
    let r = from_peer(req("POST", "/mcp", &big, None), "10.0.0.7", Some("agent/2"), None);
    assert_eq!(status(&app, r).await, StatusCode::PAYLOAD_TOO_LARGE);
    let st = get_json(&app, "/auth/status").await;
    assert_eq!(st["rejected_oversize_total"], 1);
    assert_eq!(st["rejected_total"], 1);
    assert_eq!(st["rejected_by_route"]["POST /mcp"], 1);
    assert_eq!(st["rejected_sources"][0]["peer_ip"], "10.0.0.7");
    // a signed oversize body is not an unauthenticated rejection
    let r = from_peer(req("POST", "/mcp", &big, Some(ADMIN)), "10.0.0.7", None, None);
    assert_ne!(status(&app, r).await, StatusCode::UNAUTHORIZED);
    assert_eq!(get_json(&app, "/auth/status").await["rejected_oversize_total"], 1);
}

#[tokio::test]
async fn enforce_sources_are_sanitised() {
    let app = app(AuthConfig::enforce(TOKEN)).await;
    let r = from_peer(req("POST", "/signals", SIGNAL, None), "10.0.0.7", Some("evil<b>/1 [x](http://e)"), Some("src\"x\\y"));
    assert_eq!(status(&app, r).await, StatusCode::UNAUTHORIZED);
    let st = get_json(&app, "/auth/status").await;
    let e = &st["rejected_sources"][0];
    let (ua, src) = (e["user_agent"].as_str().unwrap(), e["source"].as_str().unwrap());
    assert!(!ua.contains(['<', '>', '[', ']']) && !src.contains(['"', '\\']), "{ua:?} {src:?}");
    assert_eq!(src, "src?x?y");
}
