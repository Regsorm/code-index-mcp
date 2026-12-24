// HTTP-сервер демона (axum) — health / path-status / reload / stop.
//
// Эндпоинты принимают/возвращают JSON. Транспорт — loopback HTTP по
// фактическому порту, записанному в `runtime_info_file()`.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use axum::{
    extract::{Query, State},
    http::StatusCode,
    response::IntoResponse,
    routing::{get, post},
    Json, Router,
};
use serde::Deserialize;
use tokio::sync::oneshot;

use super::commands::{CommandSender, DaemonCommand};
use super::ipc::{HealthResponse, PathStatus, PathStatusResponse, ReloadResponse, StopResponse};
use super::state::DaemonState;

/// Разделяемое состояние, передаваемое в handler'ы axum.
#[derive(Clone)]
pub struct AppState {
    pub state: DaemonState,
    pub commands: CommandSender,
    pub version: String,
    pub pid: u32,
}

/// Слушатель, у которого на принятых соединениях включён `TCP_NODELAY`.
pub(crate) type NoDelayListener =
    axum::serve::TapIo<tokio::net::TcpListener, fn(&mut tokio::net::TcpStream)>;

/// Включить `TCP_NODELAY` на принятых соединениях. Ответ уходит в сокет двумя
/// частями, заголовки и тело; без этого вторая часть ждёт, пока клиент
/// подтвердит первую, а подтверждение он откладывает на десятки миллисекунд.
pub(crate) fn no_delay(listener: tokio::net::TcpListener) -> NoDelayListener {
    axum::serve::ListenerExt::tap_io(listener, |stream| {
        if let Err(e) = stream.set_nodelay(true) {
            tracing::debug!("TCP_NODELAY не включён: {e}");
        }
    })
}

/// Собрать роутер. Биндинг порта выполняется в `runner.rs` — здесь только маршруты.
pub fn build_router(app_state: AppState) -> Router {
    Router::new()
        .route("/health", get(health))
        .route("/update-status", get(update_status))
        .route("/path-status", get(path_status))
        .route("/reload", post(reload))
        .route("/stop", post(stop))
        .with_state(Arc::new(app_state))
}

async fn health(State(app): State<Arc<AppState>>) -> Json<HealthResponse> {
    let now_unix = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let started_unix = app.state.started_at_unix().await;
    let uptime = now_unix.saturating_sub(started_unix);

    Json(HealthResponse {
        status: "running".into(),
        version: app.version.clone(),
        pid: app.pid,
        uptime_sec: uptime,
        started_at: app.state.started_at_rfc3339().await,
        paths: app.state.to_health_paths().await,
        update: update_status_snapshot(&app.state),
    })
}

fn update_status_snapshot(state: &DaemonState) -> Option<super::ipc::UpdateStatus> {
    state
        .update_settings
        .borrow()
        .is_some()
        .then(|| state.update_status.borrow().clone().unwrap_or_default())
}

async fn update_status(State(app): State<Arc<AppState>>) -> Json<Option<super::ipc::UpdateStatus>> {
    Json(update_status_snapshot(&app.state))
}

/// Параметр `?path=...` для GET /path-status.
#[derive(Debug, Deserialize)]
struct PathQuery {
    path: String,
}

async fn path_status(
    State(app): State<Arc<AppState>>,
    Query(q): Query<PathQuery>,
) -> impl IntoResponse {
    let tracked = app.state.tracked_paths().await;

    match matching_tracked_path(&q.path, &tracked, PathBuf::as_path).cloned() {
        Some(p) => {
            let rt = app.state.get(&p).await.unwrap_or_default();
            let resp = PathStatusResponse {
                path: p,
                status: rt.status,
                progress: rt.progress,
                error: rt.error,
                unread_files: rt.unread_files,
            };
            (StatusCode::OK, Json(resp)).into_response()
        }
        None => {
            let resp = PathStatusResponse {
                path: PathBuf::from(&q.path),
                status: PathStatus::NotStarted,
                progress: None,
                error: Some(
                    "Путь не отслеживается демоном — добавьте его в daemon.toml и вызовите reload"
                        .into(),
                ),
                unread_files: None,
            };
            (StatusCode::OK, Json(resp)).into_response()
        }
    }
}

async fn reload(State(app): State<Arc<AppState>>) -> impl IntoResponse {
    let (tx, rx) = oneshot::channel();
    if app
        .commands
        .send(DaemonCommand::Reload { respond_to: tx })
        .await
        .is_err()
    {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(ReloadResponse {
                reloaded: false,
                added: vec![],
                removed: vec![],
                unchanged: vec![],
                restarted: vec![],
                restart_required: vec![],
                error: Some("Runner демона не принимает команды".into()),
            }),
        )
            .into_response();
    }
    match rx.await {
        Ok(resp) => (StatusCode::OK, Json(resp)).into_response(),
        Err(_) => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(ReloadResponse {
                reloaded: false,
                added: vec![],
                removed: vec![],
                unchanged: vec![],
                restarted: vec![],
                restart_required: vec![],
                error: Some("Runner демона не ответил на reload".into()),
            }),
        )
            .into_response(),
    }
}

async fn stop(State(app): State<Arc<AppState>>) -> impl IntoResponse {
    let (tx, rx) = oneshot::channel();
    if app
        .commands
        .send(DaemonCommand::Stop { respond_to: tx })
        .await
        .is_err()
    {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(StopResponse { stopping: false }),
        )
            .into_response();
    }
    match rx.await {
        Ok(resp) => (StatusCode::OK, Json(resp)).into_response(),
        Err(_) => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(StopResponse { stopping: false }),
        )
            .into_response(),
    }
}

// ── Вспомогательное ──────────────────────────────────────────────────────────

/// Найти отслеживаемый путь или ближайшего отслеживаемого родителя.
pub(crate) fn matching_tracked_path<'a, T>(
    input: &str,
    paths: &'a [T],
    path_of: impl Fn(&T) -> &Path,
) -> Option<&'a T> {
    let target = normalize_path_key(input);
    let mut nearest = None;
    let mut nearest_len = 0;
    for entry in paths {
        let path = path_of(entry).to_string_lossy();
        let key = normalize_path_key(&path);
        if target == key {
            return Some(entry);
        }
        if path.len() >= nearest_len
            && target
                .strip_prefix(&key)
                .is_some_and(|suffix| suffix.starts_with('\\'))
        {
            nearest = Some(entry);
            nearest_len = path.len();
        }
    }
    nearest
}

/// FS-free нормализация пути в ключ сравнения: убрать расширенный префикс
/// `\\?\`, унифицировать разделители в `\`, срезать хвостовой `\`, привести к
/// нижнему регистру (Windows — регистронезависимая ФС). Без обращения к ФС:
/// детерминированно и не зависит от состояния диска. Заменяет прежние
/// `canonical_path`/`paths_equal`, которые звали `std::fs::canonicalize()` на
/// каждый `path-status` и под нагрузкой реиндексации промахивались (ложный
/// «indexing», хотя /health уже показывал ready).
fn normalize_path_key(input: &str) -> String {
    let s = input.strip_prefix(r"\\?\").unwrap_or(input);
    s.replace('/', "\\").trim_end_matches('\\').to_lowercase()
}

// Возвращает фактически используемые клиентом заголовки для удобного разбора
// ответа. Отдельно вынесено, чтобы `path_status` мог вернуть IntoResponse.
#[allow(dead_code)]
pub(crate) const HEADER_CONTENT_TYPE: &str = "application/json; charset=utf-8";

#[cfg(test)]
mod normalize_tests {
    use super::normalize_path_key;
    #[test]
    fn extended_prefix_and_separators_and_case() {
        let a = normalize_path_key(r"\\?\C:\Repo1C-test");
        let b = normalize_path_key("C:/Repo1C-test");
        let c = normalize_path_key(r"c:\repo1c-test\");
        assert_eq!(a, b);
        assert_eq!(a, c);
        assert_eq!(a, r"c:\repo1c-test");
    }
}

// Используются внутри сервера для более точных ответов на OPTIONS/HEAD, но
// сейчас мы не реализуем CORS — demon слушает только loopback.

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn accepted_connections_have_nodelay() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let mut listener = no_delay(listener);
        let _client = tokio::net::TcpStream::connect(addr).await.unwrap();
        let (stream, _) = axum::serve::Listener::accept(&mut listener).await;
        assert!(stream.nodelay().unwrap());
    }
}
