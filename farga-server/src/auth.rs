//! Bearer-token authentication for write routes (issue #19).
//!
//! `FARGA_AUTH_MODE=off` (default) leaves every route open (and, for rollout, counts the
//! requests that `enforce` would reject; see [`AuthStats`] and `GET /auth/status`). In `enforce` mode
//! every mutating request (anything other than GET/HEAD/OPTIONS) must carry
//! `Authorization: Bearer <token>`. Read routes and `/health` stay open.
//! `POST /mcp` is JSON-RPC: only `tools/call` of a non-read tool needs the token.
//! The token is never logged.

use axum::{
    body::{to_bytes, Body},
    extract::{ConnectInfo, MatchedPath, Request, State},
    http::{header, Method, StatusCode},
    middleware::Next,
    response::{IntoResponse, Response},
};
use std::{
    collections::HashMap,
    net::SocketAddr,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant, SystemTime},
};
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
    /// Nothing enforced. Would-reject counting only checks that a bearer header is present.
    Off,
    /// Nothing enforced, but a token is configured so the would-reject count can check validity.
    Observe(Arc<Vec<Vec<u8>>>),
    /// Accepted tokens: the current one first, then an optional previous one (rotation).
    Enforce(Arc<Vec<Vec<u8>>>),
}

impl std::fmt::Debug for AuthConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            AuthConfig::Off => write!(f, "Off"),
            AuthConfig::Observe(_) => write!(f, "Observe(<redacted>)"),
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

    /// `"enforce"` or `"off"` (also for the observing variant).
    pub fn mode_name(&self) -> &'static str {
        match self {
            AuthConfig::Enforce(_) => "enforce",
            _ => "off",
        }
    }

    /// True when a previous (rotation) token is configured.
    pub fn has_previous(&self) -> bool {
        matches!(self, AuthConfig::Enforce(t) | AuthConfig::Observe(t) if t.len() > 1)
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
            "" | "off" => {
                // Best effort and never fatal: off must behave as before. If a usable current
                // token is configured, use it to make the would-reject count precise.
                let read = |path: Option<&str>, inline: Option<&str>| -> Option<String> {
                    let raw = match path {
                        Some(p) => std::fs::read_to_string(p).ok(),
                        None => inline.map(str::to_owned),
                    }?;
                    let t = raw.trim().to_owned();
                    (!t.is_empty()).then_some(t)
                };
                match read(token_file, token) {
                    Some(t) => {
                        let prev = read(previous_file, previous);
                        match AuthConfig::enforce_with_previous(&t, prev.as_deref()) {
                            AuthConfig::Enforce(tokens) => Ok(AuthConfig::Observe(tokens)),
                            other => Ok(other),
                        }
                    }
                    None => Ok(AuthConfig::Off),
                }
            }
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

/// Max distinct `METHOD route` keys tracked; further ones share the `other` bucket.
pub const MAX_TRACKED_ROUTES: usize = 64;
const MAX_KEY_LEN: usize = 96;
/// Max distinct (route, peer, user-agent, source) callers tracked. When full, the entry with
/// the oldest `last_seen` is evicted (counted in `evicted_total`) so recent callers always show.
pub const MAX_TRACKED_CALLERS: usize = 32;
const MAX_UA_LEN: usize = 64;
const MAX_SOURCE_LEN: usize = 48;
/// Optional header a well-behaved client can set to name itself.
const SOURCE_HEADER: &str = "x-farga-source";
/// Minimum gap between would-reject log lines for the same key.
const LOG_INTERVAL: Duration = Duration::from_secs(60);

/// One bounded set of counters: a total, per-route counts (also the rate-limited log key
/// table) and the per-caller table. Memory is bounded: at most `MAX_TRACKED_ROUTES + 1`
/// route keys (each at most `MAX_KEY_LEN` chars) and `MAX_TRACKED_CALLERS` caller entries.
#[derive(Default)]
struct Counters {
    total: AtomicU64,
    routes: Mutex<HashMap<String, (u64, Option<Instant>)>>,
    callers: Mutex<HashMap<CallerKey, (u64, SystemTime)>>,
    evicted_total: AtomicU64,
}

/// Auth accounting. `would_reject` counts what `enforce` would refuse while in `off`
/// (rollout pre-flight); `rejected` counts the 401s actually served in `enforce`.
#[derive(Default)]
pub struct AuthStats {
    would_reject: Counters,
    rejected: Counters,
    mcp_uninspected_total: AtomicU64,
}

/// Who sent a would-reject request. Never contains any token or request body.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct Caller {
    /// Peer IP (no port: ports are ephemeral). `unknown` without connect info.
    pub peer: String,
    /// Sanitised, truncated `User-Agent` (empty if absent).
    pub user_agent: String,
    /// Sanitised, truncated `X-Farga-Source` (empty if absent).
    pub source: String,
}

#[derive(Clone, PartialEq, Eq, Hash)]
struct CallerKey {
    route: String,
    caller: Caller,
}

/// Characters allowed in client-asserted labels. Deliberately excludes markup and quoting
/// characters (`<>"'\` etc.): these values are untrusted and served unauthenticated.
fn label_char_ok(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '/' | ':' | '+' | '(' | ')' | '-' | ' ')
}

/// Allowlist `[A-Za-z0-9._/:+() -]` (anything else becomes `?`), trim, truncate to `max` chars.
fn sanitize(s: &str, max: usize) -> String {
    s.chars()
        .map(|c| if label_char_ok(c) { c } else { '?' })
        .take(max)
        .collect::<String>()
        .trim()
        .to_string()
}

impl Caller {
    fn from_request(req: &Request) -> Self {
        let hdr = |name: &str, max| {
            req.headers()
                .get(name)
                .and_then(|v| v.to_str().ok())
                .map(|v| sanitize(v, max))
                .unwrap_or_default()
        };
        Caller {
            peer: req
                .extensions()
                .get::<ConnectInfo<SocketAddr>>()
                .map(|c| c.0.ip().to_string())
                .unwrap_or_else(|| "unknown".to_string()),
            user_agent: hdr("user-agent", MAX_UA_LEN),
            source: hdr(SOURCE_HEADER, MAX_SOURCE_LEN),
        }
    }
}

/// Snapshot of one [`Counters`] set, ready to serialise.
struct CounterView {
    total: u64,
    by_route: serde_json::Map<String, serde_json::Value>,
    sources: Vec<serde_json::Value>,
    evicted_total: u64,
}

impl Counters {
    /// Count one request under `key` (`METHOD route`). Returns the key to log if it has not
    /// been logged within [`LOG_INTERVAL`] (so a retry loop cannot flood the log).
    fn record_key_at(&self, mut key: String, now: Instant) -> Option<String> {
        self.total.fetch_add(1, Ordering::Relaxed);
        let mut m = self.routes.lock().unwrap_or_else(|e| e.into_inner());
        if !m.contains_key(&key) && m.len() >= MAX_TRACKED_ROUTES {
            key = "other".to_string();
        }
        let e = m.entry(key.clone()).or_insert((0, None));
        e.0 += 1;
        let due = e.1.is_none_or(|t| now.duration_since(t) >= LOG_INTERVAL);
        if due {
            e.1 = Some(now);
            Some(key)
        } else {
            None
        }
    }

    /// Bounded: when the table is full an existing key still increments; a new key evicts the
    /// entry with the oldest `last_seen` (counted in `evicted_total`).
    fn record_caller_at(&self, route_key: &str, caller: &Caller, now: SystemTime) {
        let key = CallerKey { route: route_key.to_string(), caller: caller.clone() };
        let mut m = self.callers.lock().unwrap_or_else(|e| e.into_inner());
        if !m.contains_key(&key) && m.len() >= MAX_TRACKED_CALLERS {
            let oldest = m.iter().min_by_key(|(_, v)| v.1).map(|(k, _)| k.clone());
            if let Some(k) = oldest {
                m.remove(&k);
                self.evicted_total.fetch_add(1, Ordering::Relaxed);
            }
        }
        let e = m.entry(key).or_insert((0, now));
        e.0 += 1;
        e.1 = now;
    }

    fn view(&self) -> CounterView {
        let by_route: serde_json::Map<String, serde_json::Value> = {
            let m = self.routes.lock().unwrap_or_else(|e| e.into_inner());
            m.iter().map(|(k, v)| (k.clone(), serde_json::json!(v.0))).collect()
        };
        let mut callers: Vec<(String, Caller, u64, SystemTime)> = {
            let c = self.callers.lock().unwrap_or_else(|e| e.into_inner());
            c.iter().map(|(k, v)| (k.route.clone(), k.caller.clone(), v.0, v.1)).collect()
        };
        callers.sort_by(|a, b| b.3.cmp(&a.3).then_with(|| a.0.cmp(&b.0)));
        let sources = callers
            .into_iter()
            .map(|(route, c, count, last_seen)| {
                serde_json::json!({
                    "route": route, "peer_ip": c.peer, "user_agent": c.user_agent,
                    "source": c.source, "count": count,
                    "last_seen": chrono::DateTime::<chrono::Utc>::from(last_seen).to_rfc3339(),
                })
            })
            .collect();
        CounterView {
            total: self.total.load(Ordering::Relaxed),
            by_route,
            sources,
            evicted_total: self.evicted_total.load(Ordering::Relaxed),
        }
    }
}

fn route_key(method: &str, route: &str) -> String {
    format!("{method} {route}").chars().take(MAX_KEY_LEN).collect()
}

impl AuthStats {
    /// Record one would-reject request. Returns the key to log (method + route only) if this
    /// key has not been logged within [`LOG_INTERVAL`].
    pub fn record_at(&self, method: &str, route: &str, now: Instant) -> Option<String> {
        self.would_reject.record_key_at(route_key(method, route), now)
    }

    /// Count one would-reject request from `caller` (see [`Counters::record_caller_at`]).
    pub fn record_caller(&self, route_key: &str, caller: &Caller) {
        self.would_reject.record_caller_at(route_key, caller, SystemTime::now());
    }

    pub fn record_caller_at(&self, route_key: &str, caller: &Caller, now: SystemTime) {
        self.would_reject.record_caller_at(route_key, caller, now);
    }

    /// `off` mode: a request `enforce` would refuse.
    fn record(&self, method: &str, route: &str, caller: &Caller) {
        let key = route_key(method, route);
        self.would_reject.record_caller_at(&key, caller, SystemTime::now());
        if let Some(key) = self.would_reject.record_key_at(key, Instant::now()) {
            tracing::warn!(
                "auth off: request would be rejected in enforce mode: {} from {} (ua={:?} source={:?})",
                key, caller.peer, caller.user_agent, caller.source
            );
        }
    }

    /// Count a 401 actually served in `enforce` mode (never records a token or body).
    pub fn reject_caller_at(&self, route_key: &str, caller: &Caller, now: SystemTime) {
        self.rejected.record_caller_at(route_key, caller, now);
    }

    pub fn reject_at(&self, method: &str, route: &str, now: Instant) -> Option<String> {
        self.rejected.record_key_at(route_key(method, route), now)
    }

    /// `enforce` mode: a write answered 401. Rate-limited warn (method + route template,
    /// peer, sanitised ua/source: never a token).
    fn reject(&self, method: &str, route: &str, caller: &Caller) {
        let key = route_key(method, route);
        self.rejected.record_caller_at(&key, caller, SystemTime::now());
        if let Some(key) = self.rejected.record_key_at(key, Instant::now()) {
            tracing::warn!(
                "auth enforce: rejected unauthenticated write: {} from {} (ua={:?} source={:?})",
                key, caller.peer, caller.user_agent, caller.source
            );
        }
    }

    pub fn snapshot(&self, cfg: &AuthConfig) -> serde_json::Value {
        let w = self.would_reject.view();
        let r = self.rejected.view();
        serde_json::json!({
            "mode": cfg.mode_name(),
            // "token": validity is checked against the configured token (enforce, or off with a
            // token configured); "presence": only that a bearer header exists (off, no token).
            "check": match cfg { AuthConfig::Off => "presence", _ => "token" },
            // off mode: what enforce would refuse (stays 0/empty in enforce)
            "would_reject_total": w.total,
            "mcp_uninspected_total": self.mcp_uninspected_total.load(Ordering::Relaxed),
            "by_route": w.by_route,
            "max_tracked_routes": MAX_TRACKED_ROUTES,
            "would_reject_sources": w.sources,
            "max_tracked_callers": MAX_TRACKED_CALLERS,
            "evicted_total": w.evicted_total,
            // enforce mode: 401s actually served (stays 0/empty in off)
            "rejected_total": r.total,
            "rejected_by_route": r.by_route,
            "rejected_sources": r.sources,
            "rejected_evicted_total": r.evicted_total,
        })
    }
}

/// Middleware state: the auth config plus shared would-reject stats.
#[derive(Clone)]
pub struct AuthLayer {
    pub cfg: AuthConfig,
    pub stats: Arc<AuthStats>,
}

impl AuthLayer {
    pub fn new(cfg: AuthConfig) -> Self {
        Self { cfg, stats: Arc::new(AuthStats::default()) }
    }
}

fn has_bearer(header_value: Option<&str>) -> bool {
    let Some(v) = header_value else { return false };
    let Some((scheme, token)) = v.split_once(' ') else { return false };
    scheme.eq_ignore_ascii_case("bearer") && !token.trim().is_empty()
}

fn route_of(req: &Request) -> String {
    req.extensions()
        .get::<MatchedPath>()
        .map(|m| m.as_str().to_owned())
        .unwrap_or_else(|| req.uri().path().to_owned())
}

/// `off` mode: never blocks. Counts (and rate-limit logs) requests `enforce` would reject.
async fn observe(
    stats: &AuthStats,
    tokens: Option<&[Vec<u8>]>,
    req: Request,
    next: Next,
) -> Response {
    if matches!(*req.method(), Method::GET | Method::HEAD | Method::OPTIONS) {
        return next.run(req).await;
    }
    let provided = req
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    let ok = match tokens {
        Some(t) => token_matches_any(t, provided.as_deref()),
        None => has_bearer(provided.as_deref()),
    };
    if ok {
        return next.run(req).await;
    }
    let method = req.method().to_string();
    let route = route_of(&req);
    let caller = Caller::from_request(&req);
    if req.uri().path() != "/mcp" {
        stats.record(&method, &route, &caller);
        return next.run(req).await;
    }
    // /mcp: only write tool calls would be rejected. Inspect the body only when its declared
    // length is small; otherwise leave the request untouched and just note it.
    let len = req
        .headers()
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<usize>().ok());
    match len {
        Some(n) if n <= MCP_BODY_LIMIT => {
            let (parts, body) = req.into_parts();
            let Ok(bytes) = to_bytes(body, MCP_BODY_LIMIT).await else {
                return StatusCode::BAD_REQUEST.into_response();
            };
            if mcp_needs_auth(&bytes) {
                stats.record(&method, &route, &caller);
            }
            next.run(Request::from_parts(parts, Body::from(bytes))).await
        }
        _ => {
            stats.mcp_uninspected_total.fetch_add(1, Ordering::Relaxed);
            next.run(req).await
        }
    }
}

pub async fn require_write_auth(
    State(layer): State<AuthLayer>,
    req: Request,
    next: Next,
) -> Response {
    let expected = match &layer.cfg {
        AuthConfig::Off => return observe(&layer.stats, None, req, next).await,
        AuthConfig::Observe(t) => return observe(&layer.stats, Some(t.as_slice()), req, next).await,
        AuthConfig::Enforce(t) => t.clone(),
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
        // Capture who/where before the request is consumed (only used if we reject).
        let (method, route, caller) = (req.method().to_string(), route_of(&req), Caller::from_request(&req));
        let (parts, body) = req.into_parts();
        let Ok(bytes) = to_bytes(body, MCP_BODY_LIMIT).await else {
            return StatusCode::PAYLOAD_TOO_LARGE.into_response();
        };
        if mcp_needs_auth(&bytes) {
            layer.stats.reject(&method, &route, &caller);
            return unauthorized();
        }
        return next.run(Request::from_parts(parts, Body::from(bytes))).await;
    }

    if ok {
        next.run(req).await
    } else {
        let caller = Caller::from_request(&req);
        layer.stats.reject(req.method().as_str(), &route_of(&req), &caller);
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
        // off + a usable token only makes the would-reject count precise; nothing is enforced
        let c = AuthConfig::from_parts(Some(" OFF "), Some("x"), None).unwrap();
        assert!(matches!(c, AuthConfig::Observe(_)) && c.mode_name() == "off");
        // an unreadable token file must never make off fatal
        assert!(matches!(AuthConfig::from_parts(Some("off"), None, Some("/nonexistent/t")).unwrap(), AuthConfig::Off));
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
    fn stats_are_bounded_and_log_is_rate_limited() {
        let st = AuthStats::default();
        let t0 = Instant::now();
        assert!(st.record_at("POST", "/signals", t0).is_some());
        assert!(st.record_at("POST", "/signals", t0 + Duration::from_secs(5)).is_none());
        assert!(st.record_at("POST", "/signals", t0 + Duration::from_secs(61)).is_some());
        // a flood of distinct routes cannot grow the table past the cap (+ "other")
        for i in 0..1000 {
            st.record_at("POST", &format!("/x/{i}"), t0);
        }
        let snap = st.snapshot(&AuthConfig::Off);
        let by = snap["by_route"].as_object().unwrap();
        assert!(by.len() <= MAX_TRACKED_ROUTES + 1, "len {}", by.len());
        assert!(by.contains_key("other"));
        assert_eq!(snap["would_reject_total"], 1003);
        // very long keys are truncated
        st.record_at("POST", &"y".repeat(10_000), t0);
        assert!(st.would_reject.routes.lock().unwrap().keys().all(|k| k.chars().count() <= MAX_KEY_LEN));
    }

    #[test]
    fn sanitize_cleans_and_truncates() {
        assert_eq!(sanitize("curl/8.0", 64), "curl/8.0");
        assert_eq!(sanitize("a\nb\u{7f}c\u{e9}d", 64), "a?b?c?d");
        // markup / quoting / injection-ish characters never survive
        let dirty = sanitize("<script>\"x\"'y'\\`z`;&={}[]|$#@!%^*~", 64);
        assert!(dirty.chars().all(|c| label_char_ok(c) || c == '?'), "{dirty}");
        assert!(!dirty.contains(['<', '>', '"', '\'', '\\', '`', ';', '&', '=', '{', '}', '$', '%']));
        assert!(dirty.starts_with("?script?"));
        assert_eq!(sanitize("Mozilla/5.0 (X11; Linux) v1.2+3_a-b:c", 64), "Mozilla/5.0 (X11? Linux) v1.2+3_a-b:c");
        assert_eq!(sanitize(&"x".repeat(500), 64).chars().count(), 64);
        assert_eq!(sanitize("  padded  ", 64), "padded");
    }

    #[test]
    fn caller_table_evicts_oldest_and_still_counts_existing() {
        let st = AuthStats::default();
        let t0 = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000);
        let at = |n: u64| t0 + Duration::from_secs(n);
        let c = |i: usize| Caller { peer: format!("10.0.0.{i}"), user_agent: "ua".into(), source: String::new() };
        // fill the table: entry i last seen at t0+i
        for i in 0..MAX_TRACKED_CALLERS {
            st.record_caller_at("POST /signals", &c(i), at(i as u64));
        }
        assert_eq!(st.would_reject.evicted_total.load(Ordering::Relaxed), 0);
        // an existing key still increments when full (no eviction) and refreshes last_seen
        st.record_caller_at("POST /signals", &c(0), at(100));
        assert_eq!(st.would_reject.evicted_total.load(Ordering::Relaxed), 0);
        // a new key evicts the entry with the OLDEST last_seen: entry 1 (entry 0 was refreshed)
        st.record_caller_at("POST /signals", &c(99), at(101));
        assert_eq!(st.would_reject.evicted_total.load(Ordering::Relaxed), 1);
        let snap = st.snapshot(&AuthConfig::Off);
        let list = snap["would_reject_sources"].as_array().unwrap();
        assert_eq!(list.len(), MAX_TRACKED_CALLERS);
        assert!(!list.iter().any(|e| e["peer_ip"] == "10.0.0.1"), "oldest entry must be evicted");
        assert!(list.iter().any(|e| e["peer_ip"] == "10.0.0.99"));
        assert_eq!(list.iter().find(|e| e["peer_ip"] == "10.0.0.0").unwrap()["count"], 2);
        assert!(!list.iter().any(|e| e["peer_ip"] == "other"));
        assert_eq!(snap["evicted_total"], 1);
        // newest first
        assert_eq!(list[0]["peer_ip"], "10.0.0.99");
        // a flood never grows the table past the cap
        for i in 0..1000 {
            st.record_caller_at("POST /x", &c(1000 + i), at(200 + i as u64));
        }
        let snap = st.snapshot(&AuthConfig::Off);
        assert_eq!(snap["would_reject_sources"].as_array().unwrap().len(), MAX_TRACKED_CALLERS);
        assert_eq!(snap["evicted_total"], 1 + 1000);
    }

    #[test]
    fn rejected_counters_are_separate_bounded_and_rate_limited() {
        let st = AuthStats::default();
        let t0 = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000);
        let i0 = Instant::now();
        let c = |i: usize| Caller { peer: format!("10.0.0.{i}"), user_agent: "ua".into(), source: String::new() };
        // log rate limit: first reject of a key logs, the next within the interval does not,
        // and a different key logs independently; a later one (past the interval) logs again
        assert!(st.reject_at("POST", "/signals", i0).is_some());
        assert!(st.reject_at("POST", "/signals", i0 + Duration::from_secs(5)).is_none());
        assert!(st.reject_at("PUT", "/kv/*path", i0 + Duration::from_secs(5)).is_some());
        assert!(st.reject_at("POST", "/signals", i0 + Duration::from_secs(61)).is_some());
        // caller table: bounded with eviction, independent of the would-reject table
        for i in 0..(MAX_TRACKED_CALLERS + 10) {
            st.reject_caller_at("POST /signals", &c(i), t0 + Duration::from_secs(i as u64));
        }
        let snap = st.snapshot(&AuthConfig::enforce("t"));
        assert_eq!(snap["rejected_sources"].as_array().unwrap().len(), MAX_TRACKED_CALLERS);
        assert_eq!(snap["rejected_evicted_total"], 10);
        assert_eq!(snap["rejected_total"], 4);
        assert_eq!(snap["would_reject_total"], 0);
        assert_eq!(snap["would_reject_sources"].as_array().unwrap().len(), 0);
        assert_eq!(snap["evicted_total"], 0);
        assert_eq!(snap["check"], "token");
        // route table is bounded too
        for i in 0..500 {
            st.reject_at("POST", &format!("/r/{i}"), i0);
        }
        let snap = st.snapshot(&AuthConfig::Off);
        assert!(snap["rejected_by_route"].as_object().unwrap().len() <= MAX_TRACKED_ROUTES + 1);
        assert_eq!(snap["check"], "presence");
    }

    #[test]
    fn has_bearer_cases() {
        assert!(has_bearer(Some("Bearer abc")));
        assert!(has_bearer(Some("bearer abc")));
        assert!(!has_bearer(Some("Bearer ")));
        assert!(!has_bearer(Some("Basic abc")));
        assert!(!has_bearer(None));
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
