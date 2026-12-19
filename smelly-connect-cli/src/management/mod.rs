use axum::extract::State;
use axum::http::HeaderValue;
use axum::http::header::CONTENT_TYPE;
use axum::response::IntoResponse;
use axum::routing::get;
use axum::{Json, Router};
use serde::Serialize;
use tokio::net::TcpListener;
use tokio::sync::watch;

use crate::pool::{PoolHealthStatus, PoolSummary, SessionPool};
use crate::runtime::RuntimeStats;

#[cfg(target_os = "linux")]
mod fd;
mod metrics;

#[derive(Clone)]
struct ManagementState {
    pool: SessionPool,
    stats: RuntimeStats,
}

#[derive(Debug, Clone, Serialize)]
struct HealthResponse {
    status: PoolHealthStatus,
    pool: PoolSummary,
}

#[derive(Debug, Clone, Serialize)]
struct NodesResponse {
    total_nodes: usize,
    nodes: Vec<crate::pool::AccountNodeSnapshot>,
}

/// 启动管理 API。Unix socket 的父目录必须由受信任的用户控制，且组及其他用户无访问权限。
/// 建议目录权限为 0700，并在启动进程前设置 umask 077。
pub async fn serve_management(
    listen: String,
    pool: SessionPool,
    runtime_stats: RuntimeStats,
    shutdown: watch::Receiver<bool>,
) -> Result<(), String> {
    if let Some(path) = listen.strip_prefix("unix:") {
        #[cfg(unix)]
        {
            return serve_unix_management(path, pool, runtime_stats, shutdown).await;
        }
        #[cfg(not(unix))]
        {
            let _ = path;
            return Err("management Unix sockets are not supported on this platform".to_string());
        }
    }

    let listener = TcpListener::bind(listen)
        .await
        .map_err(|err| err.to_string())?;
    let local_addr = listener.local_addr().map_err(|err| err.to_string())?;
    tracing::info!(listen = %local_addr, "management api listening");
    axum::serve(listener, router(pool, runtime_stats))
        .with_graceful_shutdown(wait_for_shutdown(shutdown))
        .await
        .map_err(|err| err.to_string())
}

async fn wait_for_shutdown(mut shutdown: watch::Receiver<bool>) {
    if *shutdown.borrow() {
        return;
    }
    let _ = shutdown.changed().await;
}

#[cfg(unix)]
async fn serve_unix_management(
    path: &str,
    pool: SessionPool,
    runtime_stats: RuntimeStats,
    shutdown: watch::Receiver<bool>,
) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;
    use tokio::net::UnixListener;

    if !path.starts_with('/') {
        return Err("management Unix socket path must be absolute".to_string());
    }
    let path = Path::new(path);
    let parent = path
        .parent()
        .ok_or_else(|| "management Unix socket must have a parent directory".to_string())?;
    let metadata = std::fs::metadata(parent)
        .map_err(|err| format!("management Unix socket parent directory failed: {err}"))?;
    if !metadata.is_dir() || metadata.permissions().mode() & 0o077 != 0 {
        return Err(
            "management Unix socket parent must be a directory with no group or other permissions"
                .to_string(),
        );
    }
    let listener = UnixListener::bind(path)
        .map_err(|err| format!("management Unix socket bind failed: {err}"))?;
    let _socket = OwnedSocketPath::new(path)?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
        .map_err(|err| format!("management Unix socket permissions failed: {err}"))?;
    tracing::info!(listen = %path.display(), "management api listening on Unix socket");
    axum::serve(listener, router(pool, runtime_stats))
        .with_graceful_shutdown(wait_for_shutdown(shutdown))
        .await
        .map_err(|err| err.to_string())
}

#[cfg(unix)]
struct OwnedSocketPath {
    path: std::path::PathBuf,
    device: u64,
    inode: u64,
}

#[cfg(unix)]
impl OwnedSocketPath {
    fn new(path: &std::path::Path) -> Result<Self, String> {
        use std::os::unix::fs::{FileTypeExt, MetadataExt};

        let metadata = std::fs::symlink_metadata(path)
            .map_err(|err| format!("management Unix socket metadata failed: {err}"))?;
        if !metadata.file_type().is_socket() {
            return Err("management Unix socket path changed after bind".to_string());
        }
        Ok(Self {
            path: path.to_owned(),
            device: metadata.dev(),
            inode: metadata.ino(),
        })
    }
}

#[cfg(unix)]
impl Drop for OwnedSocketPath {
    fn drop(&mut self) {
        use std::os::unix::fs::{FileTypeExt, MetadataExt};

        let Ok(metadata) = std::fs::symlink_metadata(&self.path) else {
            return;
        };
        if !metadata.file_type().is_socket()
            || metadata.dev() != self.device
            || metadata.ino() != self.inode
        {
            return;
        }
        if let Err(err) = std::fs::remove_file(&self.path) {
            tracing::warn!(path = %self.path.display(), error = %err, "management Unix socket cleanup failed");
        }
    }
}

fn router(pool: SessionPool, runtime_stats: RuntimeStats) -> Router {
    let state = ManagementState {
        pool,
        stats: runtime_stats,
    };
    Router::new()
        .route("/healthz", get(health))
        .route("/stats", get(stats_snapshot))
        .route("/nodes", get(nodes))
        .route("/routes", get(routes))
        .route("/metrics", get(metrics))
        .with_state(state)
}

async fn health(State(state): State<ManagementState>) -> Json<HealthResponse> {
    let mut pool = state.pool.summary().await;
    let status = state.stats.effective_status(pool.status);
    pool.status = status;
    Json(HealthResponse { status, pool })
}

async fn stats_snapshot(
    State(state): State<ManagementState>,
) -> Json<crate::runtime::RuntimeSnapshot> {
    let pool = state.pool.summary().await;
    Json(state.stats.snapshot(pool))
}

async fn nodes(State(state): State<ManagementState>) -> Json<NodesResponse> {
    let snapshot = state.pool.snapshot().await;
    Json(NodesResponse {
        total_nodes: snapshot.summary.total_nodes,
        nodes: snapshot.nodes,
    })
}

async fn routes(State(state): State<ManagementState>) -> Json<crate::pool::RoutesSnapshot> {
    Json(state.pool.routes_snapshot().await)
}

async fn metrics(State(state): State<ManagementState>) -> impl IntoResponse {
    let pool = state.pool.summary().await;
    let snapshot = state.stats.snapshot(pool);
    (
        [(
            CONTENT_TYPE,
            HeaderValue::from_static(metrics::CONTENT_TYPE),
        )],
        metrics::render(&snapshot),
    )
}
