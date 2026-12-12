//! OBS Browser Source overlay — HTTP-сервер на localhost.
//!
//! Поднимает axum HTTP-сервер, который отдаёт:
//! - `GET /overlay` — самодостаточная HTML-страница с чатом
//! - `GET /overlay/events` — SSE поток сообщений чата
//! - `GET /overlay/settings` — текущие настройки отображения (JSON)
//! - `GET /overlay/settings/stream` — SSE поток обновлений настроек
//!
//! Стример вставляет `http://localhost:<port>/overlay` в OBS → Browser Source.

mod control;
use crate::chat::badges::BadgeMap;
use crate::chat::message::ChatMessage;
use crate::config::AppSettings;
use axum::extract::{Query, State};
use axum::http::{header, StatusCode};
use axum::response::sse::{Event, Sse};
use axum::response::{Html, IntoResponse};
use axum::routing::get;
use axum::Router;
use log::{error, info};
use tauri::Emitter;
use serde::Deserialize;
use std::convert::Infallible;
use std::sync::Arc;
use tokio::sync::broadcast;
use tokio::sync::Mutex;
use tokio_stream::wrappers::BroadcastStream;
use tokio_stream::StreamExt;

/// HTML-страница оверлея (встроена при компиляции).
const OVERLAY_HTML: &str = include_str!("page.html");

/// Content-Security-Policy для страницы оверлея — второй рубеж защиты после
/// экранирования. Даже если в разметку что-то просочится, внешний скрипт
/// подгрузить нельзя (`script-src` без `https:`), а увести данные наружу —
/// тоже (`connect-src` только свой origin, он нужен для SSE).
/// `'unsafe-inline'` в script-src требуется самой странице: её скрипт встроенный.
const OVERLAY_CSP: &str = "default-src 'none'; script-src 'unsafe-inline'; style-src 'unsafe-inline'; img-src https://static-cdn.jtvnw.net https://files.kick.com https://*.giphy.com data:; connect-src 'self'; base-uri 'none'; form-action 'none'; object-src 'none'; frame-src 'none'";

/// Query параметры для аутентификации overlay запросов.
#[derive(Deserialize)]
struct OverlayQuery {
    token: Option<String>,
    since: Option<u64>,
    v: Option<u8>,
}

/// Статус overlay-сервера для frontend (событие `overlay-server-status`).
#[derive(Debug, Clone, serde::Serialize)]
pub struct OverlayServerStatus {
    /// Удалось ли занять порт и запустить сервер
    pub running: bool,
    pub port: u16,
    /// Текст ошибки, если запуск не удался
    pub error: Option<String>,
}

/// Последний статус запуска overlay-сервера.
/// Событие `overlay-server-status` может уйти раньше, чем frontend успеет
/// подписаться, поэтому статус ещё и хранится — его забирает `get_overlay_status`.
pub static LAST_OVERLAY_STATUS: std::sync::Mutex<Option<OverlayServerStatus>> =
    std::sync::Mutex::new(None);

/// Запомнить статус и отправить его во frontend.
fn publish_status(app_handle: &tauri::AppHandle, status: OverlayServerStatus) {
    if let Ok(mut last) = LAST_OVERLAY_STATUS.lock() {
        *last = Some(status.clone());
    }
    let _ = app_handle.emit("overlay-server-status", status);
}

/// Shared state для overlay HTTP-сервера.
#[derive(Clone)]
pub struct OverlayState {
    /// Broadcast канал для сообщений чата (Twitch/Kick → SSE).
    pub chat_tx: broadcast::Sender<(u64, ChatMessage)>,
    /// Broadcast канал для обновлений настроек.
    pub settings_tx: broadcast::Sender<AppSettings>,
    /// Broadcast канал для управляющих команд (clear и т.д.).
    pub command_tx: control::Control,
    /// Ссылка на текущие настройки (для GET /overlay/settings).
    pub config_state: Arc<Mutex<AppSettings>>,
    /// Badge map для resolving Twitch badge URLs.
    pub badge_map: Arc<Mutex<BadgeMap>>,
    /// Oneshot sender для graceful shutdown текущего сервера.
    pub shutdown_tx: Arc<Mutex<Option<tokio::sync::oneshot::Sender<()>>>>,
    /// Секретный токен для аутентификации запросов.
    pub overlay_secret: String,
}

impl OverlayState {
    /// Метка берётся при отправке, пока строка ещё не попала в буфер SSE.
    pub(crate) fn send_chat(&self, msg: ChatMessage) {
        let _ = self.chat_tx.send((self.command_tx.cursor(), msg));
    }

    /// Снимок и отправка обновления всегда идут в одном порядке.
    pub(crate) async fn update_settings(&self, settings: AppSettings) {
        let mut current = self.config_state.lock().await;
        *current = settings.clone();
        let _ = self.settings_tx.send(settings);
    }

    /// Подписываемся под тем же замком, что используется при обновлении настроек.
    /// При отставании EventSource подключится снова и получит актуальный снимок.
    async fn settings_updates(&self) -> impl tokio_stream::Stream<Item = AppSettings> + 'static {
        let current = self.config_state.lock().await;
        let updates = BroadcastStream::new(self.settings_tx.subscribe())
            .take_while(Result::is_ok)
            .filter_map(Result::ok);
        tokio_stream::iter([current.clone()]).chain(updates)
    }
}

/// Проверить аутентификацию overlay запроса.
fn check_auth(query: &OverlayQuery, secret: &str) -> bool {
    query.token.as_deref() == Some(secret)
}

/// Создать axum Router с маршрутами оверлея.
fn build_router(state: OverlayState) -> Router {
    Router::new()
        .route("/overlay", get(serve_overlay_page))
        .route("/overlay/events", get(serve_chat_sse))
        .route("/overlay/settings", get(serve_settings))
        .route("/overlay/settings/stream", get(serve_settings_sse))
        .route("/overlay/control", get(serve_control_sse))
        .with_state(state)
}

/// Запустить HTTP-сервер оверлея на указанном порту.
/// Использует `tauri::async_runtime::spawn` — безопасно вызывать из setup().
pub fn start_overlay_server(overlay_state: OverlayState, port: u16, app_handle: tauri::AppHandle) {
    let (tx, rx) = tokio::sync::oneshot::channel::<()>();
    *overlay_state.shutdown_tx.blocking_lock() = Some(tx);

    let app = build_router(overlay_state);

    tauri::async_runtime::spawn(async move {
        let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));

        let listener = match tokio::net::TcpListener::bind(addr).await {
            Ok(l) => {
                info!("OBS Overlay сервер запущен на http://{}/overlay", addr);
                publish_status(&app_handle, OverlayServerStatus {
                    running: true,
                    port,
                    error: None,
                });
                l
            }
            Err(e) => {
                error!("Не удалось запустить overlay сервер на порту {}: {}", port, e);
                // Молча работать без оверлея нельзя: в OBS чат просто не появится,
                // и пользователю неоткуда узнать причину. Сообщаем во frontend.
                publish_status(&app_handle, OverlayServerStatus {
                    running: false,
                    port,
                    error: Some(e.to_string()),
                });
                return;
            }
        };

        axum::serve(listener, app)
            .with_graceful_shutdown(async { rx.await.ok(); })
            .await
            .ok();
    });
}

/// Перезапустить overlay сервер на новом порту.
/// Вызывается из save_settings при изменении overlay_port.
pub async fn restart_overlay_server(
    overlay_state: OverlayState,
    new_port: u16,
    app_handle: tauri::AppHandle,
) {
    // 1. Остановить старый сервер
    if let Some(tx) = overlay_state.shutdown_tx.lock().await.take() {
        let _ = tx.send(());
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    }

    // 2. Запустить новый сервер
    let (tx, rx) = tokio::sync::oneshot::channel::<()>();
    *overlay_state.shutdown_tx.lock().await = Some(tx);

    let app = build_router(overlay_state);

    tauri::async_runtime::spawn(async move {
        let addr = std::net::SocketAddr::from(([127, 0, 0, 1], new_port));

        let listener = match tokio::net::TcpListener::bind(addr).await {
            Ok(l) => {
                info!("OBS Overlay сервер перезапущен на http://{}/overlay", addr);
                publish_status(&app_handle, OverlayServerStatus {
                    running: true,
                    port: new_port,
                    error: None,
                });
                l
            }
            Err(e) => {
                error!("Не удалось запустить overlay на порту {}: {}", new_port, e);
                publish_status(&app_handle, OverlayServerStatus {
                    running: false,
                    port: new_port,
                    error: Some(e.to_string()),
                });
                return;
            }
        };

        axum::serve(listener, app)
            .with_graceful_shutdown(async { rx.await.ok(); })
            .await
            .ok();
    });
}

/// GET /overlay — HTML-страница оверлея (требует ?token=secret).
async fn serve_overlay_page(
    State(state): State<OverlayState>,
    Query(query): Query<OverlayQuery>,
) -> impl IntoResponse {
    if !check_auth(&query, &state.overlay_secret) {
        return (StatusCode::FORBIDDEN, Html("403 Forbidden")).into_response();
    }
    ([(header::CONTENT_SECURITY_POLICY, OVERLAY_CSP)], Html(OVERLAY_HTML)).into_response()
}

/// GET /overlay/events — SSE поток сообщений чата (требует ?token=secret).
async fn serve_chat_sse(
    State(state): State<OverlayState>,
    Query(query): Query<OverlayQuery>,
) -> impl IntoResponse {
    if !check_auth(&query, &state.overlay_secret) {
        return (StatusCode::FORBIDDEN, "403 Forbidden").into_response();
    }
    let rx = state.chat_tx.subscribe();
    let stream = BroadcastStream::new(rx).filter_map(|result| match result {
        Ok((cursor, msg)) => {
            let json = serde_json::to_string(&msg).ok()?;
            Some(Ok::<_, Infallible>(
                Event::default().id(cursor.to_string()).data(json),
            ))
        }
        Err(_) => None,
    });

    Sse::new(stream).keep_alive(
        axum::response::sse::KeepAlive::new()
            .interval(std::time::Duration::from_secs(15))
            .text("ping"),
    ).into_response()
}

/// GET /overlay/settings — текущие настройки (JSON, требует ?token=secret).
async fn serve_settings(
    State(state): State<OverlayState>,
    Query(query): Query<OverlayQuery>,
) -> impl IntoResponse {
    if !check_auth(&query, &state.overlay_secret) {
        return (StatusCode::FORBIDDEN, "403 Forbidden").into_response();
    }
    let settings = state.config_state.lock().await;
    let json = serde_json::to_string(&*settings).unwrap_or_default();
    ([(header::CONTENT_TYPE, "application/json")], json).into_response()
}

/// GET /overlay/settings/stream — SSE поток обновлений настроек (требует ?token=secret).
async fn serve_settings_sse(
    State(state): State<OverlayState>,
    Query(query): Query<OverlayQuery>,
) -> impl IntoResponse {
    if !check_auth(&query, &state.overlay_secret) {
        return (StatusCode::FORBIDDEN, "403 Forbidden").into_response();
    }
    let stream = state.settings_updates().await.filter_map(|settings| {
        let json = serde_json::to_string(&settings).ok()?;
        Some(Ok::<_, Infallible>(Event::default().data(json)))
    });

    Sse::new(stream).keep_alive(
        axum::response::sse::KeepAlive::new()
            .interval(std::time::Duration::from_secs(15))
            .text("ping"),
    ).into_response()
}

/// GET /overlay/control — SSE поток управляющих команд (требует ?token=secret).
async fn serve_control_sse(
    State(state): State<OverlayState>,
    Query(query): Query<OverlayQuery>,
) -> impl IntoResponse {
    if !check_auth(&query, &state.overlay_secret) {
        return (StatusCode::FORBIDDEN, "403 Forbidden").into_response();
    }
    let stream = state.command_tx.subscribe(query.since).map(move |(id, cmd)| {
        let data = control::for_client(cmd, query.v);
        Ok::<_, Infallible>(Event::default().id(id.to_string()).data(data))
    });

    Sse::new(stream).keep_alive(
        axum::response::sse::KeepAlive::new()
            .interval(std::time::Duration::from_secs(15))
            .text("ping"),
    ).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn overlay() -> OverlayState {
        OverlayState {
            chat_tx: broadcast::channel(8).0,
            settings_tx: broadcast::channel(1).0,
            command_tx: Default::default(),
            config_state: Default::default(),
            badge_map: Default::default(),
            shutdown_tx: Default::default(),
            overlay_secret: String::new(),
        }
    }

    #[tokio::test]
    async fn queued_messages_keep_their_position_relative_to_clear() {
        let overlay = overlay();
        let mut rx = overlay.chat_tx.subscribe();
        let message = |id| {
            serde_json::from_value(serde_json::json!({
                "id": id, "platform": "kick", "username": "alice", "display_name": "Alice",
                "message": "hi", "badges": [], "emotes": [], "timestamp": 1, "channel": "room"
            }))
            .unwrap()
        };
        overlay.send_chat(message("old"));
        overlay.command_tx.send("clear".into());
        let clear = overlay.command_tx.cursor();
        overlay.send_chat(message("new"));
        assert!(rx.try_recv().unwrap().0 < clear);
        assert_eq!(rx.try_recv().unwrap().0, clear);
    }

    #[tokio::test]
    async fn settings_stream_starts_with_snapshot_and_refreshes_after_a_gap() {
        let overlay = overlay();
        let mut stream = overlay.settings_updates().await;
        let mut settings = AppSettings::default();
        assert_eq!(stream.next().await.unwrap().font_size, settings.font_size);
        settings.font_size = 27;
        overlay.update_settings(settings.clone()).await;
        assert_eq!(stream.next().await.unwrap().font_size, 27);
        drop(stream);

        settings.font_size = 31;
        overlay.update_settings(settings.clone()).await;
        let mut resumed = overlay.settings_updates().await;
        assert_eq!(resumed.next().await.unwrap().font_size, 31);
        overlay.update_settings(settings.clone()).await;
        overlay.update_settings(settings).await;
        assert!(resumed.next().await.is_none());
    }
}
