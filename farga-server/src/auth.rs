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
pub const MCP_READ_TOOLS: &[&str] = &[
    "read_context",
    "search_signals",
    "list_projects",
    "read_context_node",
    "list_context_nodes",
    "resolve_reference",
    "get_discipline",
];

/// Max `/mcp` body buffered *before* authentication (unauthenticated clients can
/// force this much memory per request, so keep it small; axum's default is 2 MiB).
const MCP_BODY_LIMIT: usize = 2 * 1024 * 1024;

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
        Self::from_parts(
            std::env::var("FARGA_AUTH_MODE").ok().as_deref(),
            std::env::var("FARGA_WRITE_TOKEN").ok().as_deref(),
            std::env::var("FARGA_WRITE_TOKEN_FILE").ok().as_deref(),
        )
    }

    /// Pure core of [`from_env`]: `mode`, inline `token`, and `token_file` path.
    pub fn from_parts(
        mode: Option<&str>,
        token: Option<&str>,
        token_file: Option<&str>,
    ) -> anyhow::Result<Self> {
        match mode.unwrap_or("off").trim().to_ascii_lowercase().as_str() {
            "" | "off" => Ok(AuthConfig::Off),
            "enforce" => {
                let token = if let Some(path) = token_file {
                    std::fs::read_to_string(path)
                        .map_err(|e| anyhow::anyhow!("cannot read FARGA_WRITE_TOKEN_FILE {}: {}", path, e))?
                } else {
                    token.map(str::to_owned).ok_or_else(|| {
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

pub fn token_matches(expected: &[u8], header_value: Option<&str>) -> bool {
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
            tracing::warn!("rejected unauthenticated write: {} {}", parts.method, parts.uri.path());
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

#[cfg(test)]
mod tests {
    use super::*;

    fn tm(h: &str) -> bool {
        token_matches(b"tok", Some(h))
    }

    #[test]
    fn token_matches_cases() {
        assert!(tm("Bearer tok"));
        assert!(tm("bearer tok"));
        assert!(tm("BEARER tok"));
        assert!(tm("Bearer tok "));
        assert!(!tm("Bearer to"));
        assert!(!tm("Bearer tokk"));
        assert!(!tm("Bearer"));
        assert!(!tm("Basic tok"));
        assert!(!tm("tok"));
        assert!(!token_matches(b"tok", None));
    }

    #[test]
    fn from_parts_modes() {
        assert!(matches!(AuthConfig::from_parts(None, None, None).unwrap(), AuthConfig::Off));
        assert!(matches!(AuthConfig::from_parts(Some(""), None, None).unwrap(), AuthConfig::Off));
        assert!(matches!(AuthConfig::from_parts(Some(" OFF "), Some("x"), None).unwrap(), AuthConfig::Off));
        assert!(AuthConfig::from_parts(Some("enforce"), Some("tok"), None).is_ok());
        assert!(AuthConfig::from_parts(Some("Enforce"), Some("tok"), None).is_ok());
        assert!(AuthConfig::from_parts(Some("on"), Some("tok"), None).is_err());
        assert!(AuthConfig::from_parts(Some("enforced"), Some("tok"), None).is_err());
    }

    #[test]
    fn from_parts_enforce_requires_token() {
        assert!(AuthConfig::from_parts(Some("enforce"), None, None).is_err());
        assert!(AuthConfig::from_parts(Some("enforce"), Some(""), None).is_err());
        assert!(AuthConfig::from_parts(Some("enforce"), Some("  \n"), None).is_err());
        assert!(AuthConfig::from_parts(Some("enforce"), None, Some("/nonexistent/farga-token")).is_err());
    }

    #[test]
    fn from_parts_file_takes_precedence_and_is_trimmed() {
        let dir = std::env::temp_dir().join(format!("farga-auth-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("token");
        std::fs::write(&f, "  from-file\n").unwrap();
        let cfg = AuthConfig::from_parts(Some("enforce"), Some("inline"), f.to_str()).unwrap();
        let AuthConfig::Enforce(t) = cfg else { panic!("expected enforce") };
        assert_eq!(t.as_slice(), b"from-file");
        std::fs::write(&f, "\n").unwrap();
        assert!(AuthConfig::from_parts(Some("enforce"), Some("inline"), f.to_str()).is_err());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn debug_redacts_token() {
        let s = format!("{:?}", AuthConfig::enforce("super-secret"));
        assert!(!s.contains("super-secret"));
    }

    #[test]
    fn mcp_needs_auth_fails_closed() {
        let call = |n: &str| format!(r#"{{"method":"tools/call","params":{{"name":"{n}"}}}}"#);
        assert!(!mcp_needs_auth(call("read_context").as_bytes()));
        assert!(mcp_needs_auth(call("write_signal").as_bytes()));
        assert!(mcp_needs_auth(call("no_such_tool").as_bytes()));
        assert!(mcp_needs_auth(br#"{"method":"tools/call","params":{}}"#));
        assert!(mcp_needs_auth(br#"{"method":"tools/call","params":{"name":5}}"#));
        assert!(mcp_needs_auth(br#"{"method":"tools/call"}"#));
        assert!(mcp_needs_auth(b"not json"));
        assert!(mcp_needs_auth(b""));
        assert!(!mcp_needs_auth(br#"{"method":"tools/list"}"#));
        assert!(!mcp_needs_auth(br#"{"method":"initialize"}"#));
        let batch = format!("[{},{}]", call("read_context"), call("write_signal"));
        assert!(mcp_needs_auth(batch.as_bytes()));
    }
}
