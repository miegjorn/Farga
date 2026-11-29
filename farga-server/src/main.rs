mod librarian;

use std::{path::PathBuf, sync::Arc};
use sqlx::sqlite::SqlitePoolOptions;
use farga_server::{auth, docs::DocsTree, optimizer, routes, state::AppState};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt::init();

    // Fail fast on a bad auth config, before touching the database or spawning tasks.
    let auth = auth::AuthConfig::from_env()?;
    tracing::info!("write auth: {:?}", auth);
    if auth.has_previous() {
        tracing::info!("write auth: a previous (rotation) token is also accepted");
    }

    let db_path = std::env::var("FARGA_DB").unwrap_or("farga.db".into());
    let docs_path = std::env::var("FARGA_DOCS").unwrap_or("docs".into());
    let port = std::env::var("FARGA_PORT").unwrap_or("7500".into());

    let pool = SqlitePoolOptions::new()
        .connect(&format!("sqlite://{}?mode=rwc", db_path)).await?;

    sqlx::migrate!("./migrations").run(&pool).await?;

    let librarian_pool = pool.clone();
    tokio::spawn(librarian::run_librarian(librarian_pool));

    if optimizer::sweep_enabled() {
        tokio::spawn(optimizer::run_sweep_loop(pool.clone()));
    }

    let state = AppState {
        pool,
        docs: Arc::new(DocsTree::new(PathBuf::from(docs_path))),
    };

    let app = routes::router_with_auth(state, auth);
    let listener = tokio::net::TcpListener::bind(format!("0.0.0.0:{}", port)).await?;
    tracing::info!("farga-server listening on :{}", port);
    // Connect info lets /auth/status attribute would-reject requests to a peer IP.
    axum::serve(listener, app.into_make_service_with_connect_info::<std::net::SocketAddr>()).await?;
    Ok(())
}
