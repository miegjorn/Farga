pub mod artifacts;
pub mod audit;
pub mod context;
pub mod governance;
pub mod kv;
pub mod mcp;
pub mod signals;

use axum::{routing::{get, post}, Router};
use crate::{auth::{require_write_auth, AuthConfig, AuthLayer}, state::AppState};

/// Router with authentication off (all routes open).
pub fn router(state: AppState) -> Router {
    router_with_auth(state, AuthConfig::Off)
}

/// Router with write-route auth per `auth` (see `crate::auth`).
pub fn router_with_auth(state: AppState, auth: AuthConfig) -> Router {
    let layer = AuthLayer::new(auth);
    let status = {
        let layer = layer.clone();
        move || {
            let layer = layer.clone();
            async move { axum::Json(layer.stats.snapshot(&layer.cfg)) }
        }
    };
    Router::new()
        // Unauthenticated by design; exposes only mode and counters, never token material.
        .route("/auth/status", get(status))
        .route("/health", axum::routing::get(|| async { "ok" }))
        // MCP server — agents call this
        .route("/mcp", post(mcp::handle))
        // REST — existing routes unchanged
        .route("/context/org/:org", get(context::get_org))
        .route("/context/initiatives/:org", get(context::get_initiatives))
        .route("/context/project/:project", get(context::get_project))
        .route("/context/components/:project", get(context::get_components))
        .route("/context/component/:project/*path", get(context::get_component))
        .route("/signals", post(signals::post_signals))
        .route("/signals/recent", get(signals::get_recent_signals))
        .route("/artifacts", post(artifacts::post_artifact))
        .route("/artifacts/:project", get(artifacts::get_artifacts))
        .route("/audit", post(audit::post_audit))
        .route("/audit", get(audit::get_audit))
        .route("/governance", post(governance::post_governance))
        .route("/governance/precedent", get(governance::get_precedent))
        .route("/governance/config", get(governance::get_governance_config))
        .route("/governance/decisions", post(governance::post_governance_decision))
        .route("/governance/assessments/:node_id", get(governance::get_assessment))
        // KV store — mutable, TTL-aware, used for inter-instance coordination
        .route("/kv/*path",
            get(kv::get_kv_or_list)
            .put(kv::put_kv)
            .delete(kv::delete_kv_handler)
            .patch(kv::patch_kv_handler))
        .layer(axum::middleware::from_fn_with_state(layer, require_write_auth))
        .with_state(state)
}
