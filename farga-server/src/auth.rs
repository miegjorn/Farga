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
    /// Accepted tokens: the current one first, then an optional previous one (rotation).
    Enforce(Arc<Vec<Vec<u8>>>),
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
        AuthConfig::Enforce(Arc::new(vec![token.as_bytes().to_vec()]))
    }

    /// Enforce with a current token and an optional previous one (zero-downtime rotation).
    /// A blank or identical previous token is ignored.
    pub fn enforce_with_previous(token: &str, previous: Option<&str>) -> Self {
        let mut tokens = vec![token.as_bytes().to_vec()];
        if let Some(p) = previous.map(str::trim).filter(|p| !p.is_empty() && *p != token) {
            tokens.push(p.as_bytes().to_vec());
        }
        AuthConfig::Enforce(Arc::new(tokens))
    }

    /// True when a previous (rotation) token is configured.
    pub fn has_previous(&self) -> bool {
        matches!(self, AuthConfig::Enforce(t) if t.len() > 1)
    }

    /// Build from `FARGA_AUTH_MODE`, `FARGA_WRITE_TOKEN` / `FARGA_WRITE_TOKEN_FILE`.
    pub fn from_env() -> anyhow::Result<Self> {
        Self::from_parts_rotating(
            std::env::var("FARGA_AUTH_MODE").ok().as_deref(),
            std::env::var("FARGA_WRITE_TOKEN").ok().as_deref(),
            std::env::var("FARGA_WRITE_TOKEN_FILE").ok().as_deref(),
            std::env::var("FARGA_WRITE_TOKEN_PREVIOUS").ok().as_deref(),
            std::env::var("FARGA_WRITE_TOKEN_PREVIOUS_FILE").ok().as_deref(),
        )
    }

    /// `from_parts_rotating` without a previous token.
    pub fn from_parts(
        mode: Option<&str>,
        token: Option<&str>,
        token_file: Option<&str>,
    ) -> anyhow::Result<Self> {
        Self::from_parts_rotating(mode, token, token_file, None, None)
    }

    /// Pure core of [`from_env`]. `previous`/`previous_file` is the optional rotation token
    /// (file wins over inline). A blank previous token means "none" (a secret mount may be
    /// emptied once rotation is done); an unreadable previous file is an error.
    pub fn from_parts_rotating(
        mode: Option<&str>,
        token: Option<&str>,
        token_file: Option<&str>,
        previous: Option<&str>,
        previous_file: Option<&str>,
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
                let previous = if let Some(path) = previous_file {
                    Some(std::fs::read_to_string(path).map_err(|e| {
                        anyhow::anyhow!("cannot read FARGA_WRITE_TOKEN_PREVIOUS_FILE {}: {}", path, e)
                    })?)
                } else {
                    previous.map(str::to_owned)
                };
                Ok(AuthConfig::enforce_with_previous(token, previous.as_deref()))
            }
            other => anyhow::bail!("invalid FARGA_AUTH_MODE '{}': expected off or enforce", other),
        }
    }
}

pub fn token_matches(expected: &[u8], header_value: Option<&str>) -> bool {
    token_matches_any(&[expected.to_vec()], header_value)
}

/// Match against every accepted token. Every token is always compared and the results are
/// combined without short-circuiting, so timing does not reveal which token (if any) matched.
pub fn token_matches_any(expected: &[Vec<u8>], header_value: Option<&str>) -> bool {
    let Some(v) = header_value else { return false };
    let Some((scheme, token)) = v.split_once(' ') else { return false };
    if !scheme.eq_ignore_ascii_case("bearer") {
        return false;
    }
    let provided = token.trim().as_bytes();
    let mut ok = subtle::Choice::from(0u8);
    for e in expected {
        // ct_eq on slices of unequal length returns false without leaking content.
        ok |= provided.ct_eq(e.as_slice());
    }
    bool::from(ok)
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
    let ok = token_matches_any(&expected, provided.as_deref());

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
        assert_eq!(t.as_slice(), &[b"from-file".to_vec()]);
        std::fs::write(&f, "\n").unwrap();
        assert!(AuthConfig::from_parts(Some("enforce"), Some("inline"), f.to_str()).is_err());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn debug_redacts_token() {
        let s = format!("{:?}", AuthConfig::enforce_with_previous("super-secret", Some("old-secret")));
        assert!(!s.contains("super-secret") && !s.contains("old-secret"));
    }

    fn tokens(c: AuthConfig) -> Vec<Vec<u8>> {
        let AuthConfig::Enforce(t) = c else { panic!("expected enforce") };
        (*t).clone()
    }

    #[test]
    fn previous_token_parsing() {
        let r = |tok, prev, pf| AuthConfig::from_parts_rotating(Some("enforce"), tok, None, prev, pf);
        assert_eq!(tokens(r(Some("new"), Some("old"), None).unwrap()), vec![b"new".to_vec(), b"old".to_vec()]);
        // blank / absent / identical previous => none
        assert_eq!(tokens(r(Some("new"), None, None).unwrap()).len(), 1);
        assert_eq!(tokens(r(Some("new"), Some("  \n"), None).unwrap()).len(), 1);
        assert_eq!(tokens(r(Some("new"), Some("new"), None).unwrap()).len(), 1);
        // unreadable previous file is an error, not silently ignored
        assert!(r(Some("new"), None, Some("/nonexistent/farga-prev")).is_err());
        assert!(!r(Some("new"), None, None).unwrap().has_previous());
        assert!(r(Some("new"), Some("old"), None).unwrap().has_previous());
    }

    #[test]
    fn previous_file_wins_and_off_ignores_previous() {
        let dir = std::env::temp_dir().join(format!("farga-prev-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("prev");
        std::fs::write(&f, " old-from-file\n").unwrap();
        let c = AuthConfig::from_parts_rotating(Some("enforce"), Some("new"), None, Some("inline-old"), f.to_str()).unwrap();
        assert_eq!(tokens(c), vec![b"new".to_vec(), b"old-from-file".to_vec()]);
        // emptied mount after rotation completes => no previous
        std::fs::write(&f, "").unwrap();
        let c = AuthConfig::from_parts_rotating(Some("enforce"), Some("new"), None, None, f.to_str()).unwrap();
        assert_eq!(tokens(c).len(), 1);
        std::fs::remove_dir_all(&dir).ok();
        // previous token alone never enables enforcement
        assert!(matches!(
            AuthConfig::from_parts_rotating(Some("off"), None, None, Some("old"), None).unwrap(),
            AuthConfig::Off
        ));
        // ...and enforce still needs a current token
        assert!(AuthConfig::from_parts_rotating(Some("enforce"), None, None, Some("old"), None).is_err());
    }

    #[test]
    fn matches_any_accepts_each_and_rejects_others() {
        let t = vec![b"new".to_vec(), b"old".to_vec()];
        assert!(token_matches_any(&t, Some("Bearer new")));
        assert!(token_matches_any(&t, Some("Bearer old")));
        assert!(!token_matches_any(&t, Some("Bearer older")));
        assert!(!token_matches_any(&t, Some("Bearer ")));
        assert!(!token_matches_any(&t, None));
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
