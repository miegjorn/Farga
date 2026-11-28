//! Bearer-token authentication for write routes (issue #19).
//!
//! `FARGA_AUTH_MODE=off` (default) leaves every route open. In `enforce` mode
//! every mutating request (anything other than GET/HEAD/OPTIONS) must carry
//! `Authorization: Bearer <token>`. Read routes and `/health` stay open.
//! `POST /mcp` is JSON-RPC: only `tools/call` of a non-read tool needs the token.
//! The token is never logged.

use axum::{
    body::{to_bytes, Body},
    extract::{Request, State},
    http::{header, Method, StatusCode},
    middleware::Next,
    response::{IntoResponse, Response},
};
use std::sync::Arc;
use subtle::ConstantTimeEq;

/// MCP tools that only read. Any other tool (or an unknown one) needs the token.
const MCP_READ_TOOLS: &[&str] = &[
    "read_context",
    "search_signals",
    "list_projects",
    "read_context_node",
    "list_context_nodes",
    "resolve_reference",
    "get_discipline",
];

const MCP_BODY_LIMIT: usize = 16 * 1024 * 1024;

#[derive(Clone)]
pub enum AuthConfig {
    Off,
    Enforce(Arc<Vec<u8>>),
}

impl std::fmt::Debug for AuthConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            AuthConfig::Off => write!(f, "Off"),
            AuthConfig::Enforce(_) => write!(f, "Enforce(<redacted>)"),
        }
    }
}

impl AuthConfig {
    pub fn enforce(token: &str) -> Self {
        AuthConfig::Enforce(Arc::new(token.as_bytes().to_vec()))
    }

    /// Build from `FARGA_AUTH_MODE`, `FARGA_WRITE_TOKEN` / `FARGA_WRITE_TOKEN_FILE`.
    pub fn from_env() -> anyhow::Result<Self> {
        let mode = std::env::var("FARGA_AUTH_MODE").unwrap_or_else(|_| "off".into());
        match mode.trim().to_ascii_lowercase().as_str() {
            "" | "off" => Ok(AuthConfig::Off),
            "enforce" => {
                let token = if let Ok(path) = std::env::var("FARGA_WRITE_TOKEN_FILE") {
                    std::fs::read_to_string(&path)
                        .map_err(|e| anyhow::anyhow!("cannot read FARGA_WRITE_TOKEN_FILE {}: {}", path, e))?
                } else {
                    std::env::var("FARGA_WRITE_TOKEN").map_err(|_| {
                        anyhow::anyhow!("FARGA_AUTH_MODE=enforce requires FARGA_WRITE_TOKEN or FARGA_WRITE_TOKEN_FILE")
                    })?
                };
                let token = token.trim();
                anyhow::ensure!(!token.is_empty(), "write token must not be empty");
                Ok(AuthConfig::enforce(token))
            }
            other => anyhow::bail!("invalid FARGA_AUTH_MODE '{}': expected off or enforce", other),
        }
    }
}

fn token_matches(expected: &[u8], header_value: Option<&str>) -> bool {
    let Some(v) = header_value else { return false };
    let Some((scheme, token)) = v.split_once(' ') else { return false };
    if !scheme.eq_ignore_ascii_case("bearer") {
        return false;
    }
    // ct_eq on slices of unequal length returns false without leaking content.
    bool::from(token.trim().as_bytes().ct_eq(expected))
}

/// True if this JSON-RPC payload contains anything other than read-only calls.
fn mcp_needs_auth(body: &[u8]) -> bool {
    fn one(v: &serde_json::Value) -> bool {
        if v["method"].as_str() != Some("tools/call") {
            return false;
        }
        match v["params"]["name"].as_str() {
            Some(n) => !MCP_READ_TOOLS.contains(&n),
            None => true,
        }
    }
    match serde_json::from_slice::<serde_json::Value>(body) {
        Ok(serde_json::Value::Array(items)) => items.iter().any(one),
        Ok(v) => one(&v),
        Err(_) => true,
    }
}

fn unauthorized() -> Response {
    (
        StatusCode::UNAUTHORIZED,
        [(header::WWW_AUTHENTICATE, "Bearer")],
        "unauthorized",
    )
        .into_response()
}

pub async fn require_write_auth(
    State(cfg): State<AuthConfig>,
    req: Request,
    next: Next,
) -> Response {
    let AuthConfig::Enforce(expected) = cfg else {
        return next.run(req).await;
    };
    if matches!(*req.method(), Method::GET | Method::HEAD | Method::OPTIONS) {
        return next.run(req).await;
    }
    let provided = req
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    let ok = token_matches(&expected, provided.as_deref());

    if req.uri().path() == "/mcp" {
        if ok {
            return next.run(req).await;
        }
        let (parts, body) = req.into_parts();
        let Ok(bytes) = to_bytes(body, MCP_BODY_LIMIT).await else {
            return StatusCode::PAYLOAD_TOO_LARGE.into_response();
        };
        if mcp_needs_auth(&bytes) {
            return unauthorized();
        }
        return next.run(Request::from_parts(parts, Body::from(bytes))).await;
    }

    if ok {
        next.run(req).await
    } else {
        tracing::warn!("rejected unauthenticated write: {} {}", req.method(), req.uri().path());
        unauthorized()
    }
}
