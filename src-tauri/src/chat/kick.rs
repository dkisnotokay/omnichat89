//! Kick Pusher WebSocket клиент.
//!
//! Подключается к чату Kick через Pusher WebSocket протокол.
//! Не требует авторизации — чат Kick публичный.
//!
//! Протокол: Pusher WebSocket (wss://ws-us2.pusher.com)
//! Для получения chatroom_id используется Kick REST API.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use futures_util::StreamExt;
use log::{error, info, warn};
use serde::Deserialize;
use tauri::Emitter;
use tokio::sync::Mutex;
use tokio_tungstenite::connect_async;
use tokio_tungstenite::tungstenite::Message;

use super::message::{Badge, ChatMessage, EmoteRef, Moderation, Platform};
use super::{send_frame, Heartbeat};
use tauri::Manager;

/// Запасной Pusher app key Kick — если `/v1/realtime/...` недоступен.
/// Kick меняет ключ без предупреждения (старый `32cbd69e…` умер в октябре 2026),
/// поэтому основной путь — `resolve_pusher_url`, а это только страховка.
const KICK_PUSHER_FALLBACK_KEY: &str = "34bf7a0ff419a2a775b9";
const KICK_PUSHER_FALLBACK_CLUSTER: &str = "us2";

/// Эндпоинт, через который фронтенд kick.com узнаёт, куда подключаться за чатом.
/// Помимо Pusher Kick умеет отдавать Centrifugo — просим только Pusher.
const KICK_REALTIME_API: &str = "https://web.kick.com/api/v1/realtime";

/// User-Agent для HTTP запросов к Kick API (обход Cloudflare).
pub const BROWSER_USER_AGENT: &str =
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";

/// Состояние подключения к Kick чату.
/// Хранится в Tauri State для управления из команд.
pub struct KickState {
    /// Флаг для остановки цикла чтения сообщений (AtomicBool — без lock contention)
    pub should_stop: Arc<AtomicBool>,
    /// Текущий канал (None если не подключен)
    pub current_channel: Arc<Mutex<Option<String>>>,
    /// Handle фоновой задачи для принудительной остановки
    pub task_handle: Arc<Mutex<Option<tokio::task::JoinHandle<()>>>>,
    /// Handle задачи опроса числа зрителей
    pub viewer_task: Arc<Mutex<Option<tokio::task::JoinHandle<()>>>>,
}

impl Default for KickState {
    fn default() -> Self {
        Self {
            should_stop: Arc::new(AtomicBool::new(false)),
            current_channel: Arc::new(Mutex::new(None)),
            task_handle: Arc::new(Mutex::new(None)),
            viewer_task: Arc::new(Mutex::new(None)),
        }
    }
}

// ──────────────────────────────────────────────────────────
// Структуры для парсинга ответов Kick API
// ──────────────────────────────────────────────────────────

/// Ответ GET /api/v2/channels/{slug}
#[derive(Debug, Deserialize)]
struct KickChannelResponse {
    /// ID канала вещателя — нужен для подписки на channel_{id},
    /// куда приходят Kicks-подарки и прогресс целей
    #[serde(default)]
    id: Option<u64>,
    chatroom: KickChatroom,
}

/// Chatroom внутри ответа канала
#[derive(Debug, Deserialize)]
struct KickChatroom {
    id: u64,
}

/// Ответ POST /v1/realtime/...: `{"data":{"connections":[...]}}`
#[derive(Debug, Deserialize)]
struct KickRealtimeResponse {
    data: KickRealtimeData,
}

#[derive(Debug, Deserialize)]
struct KickRealtimeData {
    #[serde(default)]
    connections: Vec<KickRealtimeConnection>,
}

/// Один вариант подключения. Для Pusher в `credentials` лежат `app_key` и `cluster`.
#[derive(Debug, Deserialize)]
struct KickRealtimeConnection {
    provider: String,
    #[serde(default)]
    credentials: serde_json::Value,
}

// ──────────────────────────────────────────────────────────
// Структуры для парсинга Pusher сообщений
// ──────────────────────────────────────────────────────────

/// Конверт Pusher протокола (каждое WebSocket сообщение).
#[derive(Debug, Deserialize)]
struct PusherMessage {
    event: String,
    #[serde(default)]
    data: serde_json::Value,
    #[serde(default)]
    channel: Option<String>,
}

/// Данные чат-сообщения Kick (внутри data поля PusherMessage).
#[derive(Debug, Deserialize)]
struct KickChatMessageData {
    id: String,
    content: String,
    #[serde(rename = "type")]
    msg_type: Option<String>,
    created_at: Option<String>,
    sender: KickSender,
    /// Метаданные ответа (reply) — содержит original_sender и original_message
    metadata: Option<KickReplyMetadata>,
}

/// Метаданные ответа (reply) на сообщение Kick.
#[derive(Debug, Deserialize)]
struct KickReplyMetadata {
    original_sender: Option<KickOriginalSender>,
    original_message: Option<KickOriginalMessage>,
}

/// Автор оригинального сообщения (на которое отвечают).
#[derive(Debug, Deserialize)]
struct KickOriginalSender {
    slug: Option<String>,
    username: Option<String>,
}

/// Оригинальное сообщение (на которое отвечают).
#[derive(Debug, Deserialize)]
struct KickOriginalMessage {
    id: Option<serde_json::Value>,
    content: Option<String>,
}

/// Отправитель сообщения Kick.
#[derive(Debug, Deserialize)]
struct KickSender {
    username: String,
    slug: String,
    identity: Option<KickIdentity>,
}

/// Идентичность (визуальные атрибуты) отправителя.
#[derive(Debug, Deserialize)]
struct KickIdentity {
    color: Option<String>,
    badges: Option<Vec<KickBadge>>,
}

/// Бейдж пользователя Kick.
#[derive(Debug, Deserialize)]
struct KickBadge {
    #[serde(rename = "type")]
    badge_type: String,
    text: String,
}

/// Событие удаления сообщения Kick.
#[derive(Debug, Deserialize)]
struct KickMessageDeletedData {
    id: Option<String>,
    message: Option<KickDeletedMessageInner>,
}

/// Внутренний объект удалённого сообщения.
#[derive(Debug, Deserialize)]
struct KickDeletedMessageInner {
    id: Option<String>,
}

/// Событие бана пользователя Kick.
#[derive(Debug, Deserialize)]
struct KickUserBannedData {
    user: Option<KickBannedUser>,
}

/// Данные забаненного пользователя.
#[derive(Debug, Deserialize)]
struct KickBannedUser {
    slug: Option<String>,
    username: Option<String>,
}

/// Событие подписки Kick.
#[derive(Debug, Deserialize)]
struct KickSubscriptionData {
    username: Option<String>,
    months: Option<u32>,
}

/// Событие подарочных подписок Kick.
#[derive(Debug, Deserialize)]
struct KickGiftedSubscriptionsData {
    gifter_username: Option<String>,
    gifted_usernames: Option<Vec<String>>,
}

/// Событие Kicks-подарка (монетизация Kick, аналог битов Twitch).
/// Событие `KicksGifted` — без префикса `App\Events\`.
#[derive(Debug, Deserialize)]
struct KicksGiftedData {
    /// Необязательное сообщение от зрителя к подарку
    #[serde(default)]
    message: Option<String>,
    sender: Option<KicksSender>,
    gift: Option<KicksGift>,
}

/// Отправитель Kicks-подарка.
#[derive(Debug, Deserialize)]
struct KicksSender {
    username: Option<String>,
    username_color: Option<String>,
}

/// Сам подарок.
#[derive(Debug, Deserialize)]
struct KicksGift {
    /// Отображаемое название ("Hell Yeah")
    name: Option<String>,
    /// Количество (для одного подарка — 1)
    #[serde(default)]
    amount: Option<u32>,
}

// ──────────────────────────────────────────────────────────
// Публичные функции
// ──────────────────────────────────────────────────────────

/// Получает chatroom_id для канала Kick.
///
/// Стратегия (с fallback):
/// 1. API v2 с cookie jar (обход Cloudflare)
/// 2. API v1 (альтернативный эндпоинт)
/// 3. Парсинг HTML страницы канала
///
/// # Аргументы
/// * `slug` — имя канала Kick (slug, например "xqc")
///
/// # Возвращает
/// `(chatroom_id, channel_id)` — второй нужен для подписки на события
/// канала (Kicks-подарки); `None` если получен только из HTML-фолбэка.
pub async fn fetch_chatroom_id(slug: &str) -> Result<(u64, Option<u64>), String> {
    // Валидация slug: только a-z, 0-9, _, - (до 50 символов)
    let slug_lower = slug.to_lowercase();
    if slug_lower.is_empty()
        || slug_lower.len() > 50
        || !slug_lower
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
    {
        return Err(format!("Невалидное имя канала Kick: '{}'", slug));
    }

    info!("Kick: запрос идентификатора чата");

    // Клиент с cookie jar + rustls (другой TLS fingerprint для обхода Cloudflare)
    let client = reqwest::Client::builder()
        .user_agent(BROWSER_USER_AGENT)
        .timeout(std::time::Duration::from_secs(15))
        .cookie_store(true)
        .use_rustls_tls()
        .build()
        .map_err(|e| format!("Ошибка создания HTTP клиента: {}", e))?;

    // Шаг 1: Получаем Cloudflare cookies, посетив kick.com
    info!("Kick: получение cookies от kick.com...");
    let _ = client
        .get("https://kick.com/")
        .header(
            "Accept",
            "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8",
        )
        .header("Accept-Language", "en-US,en;q=0.9")
        .header("Sec-Fetch-Dest", "document")
        .header("Sec-Fetch-Mode", "navigate")
        .header("Sec-Fetch-Site", "none")
        .send()
        .await;

    // Шаг 2: Пробуем API v2 с cookies
    let api_url = format!("https://kick.com/api/v2/channels/{}", slug);
    info!("Kick: запрос API v2");

    match try_kick_api(&client, &api_url, slug).await {
        Ok(id) => return Ok(id),
        Err(_) => warn!("Kick: ошибка запроса API v2"),
    }

    // Шаг 3: Пробуем API v1
    let api_v1_url = format!("https://kick.com/api/v1/channels/{}", slug);
    info!("Kick: запрос API v1");

    match try_kick_api(&client, &api_v1_url, slug).await {
        Ok(id) => return Ok(id),
        Err(_) => warn!("Kick: ошибка запроса API v1"),
    }

    // Шаг 4: Fallback — парсим HTML страницы канала
    info!("Kick: получение идентификатора из HTML");
    match try_kick_html(&client, slug).await {
        Ok(id) => Ok(id),
        Err(e) => {
            warn!("Kick: не удалось получить идентификатор чата");
            Err(e)
        }
    }
}

/// Пробует получить (chatroom_id, channel_id) через Kick API.
async fn try_kick_api(
    client: &reqwest::Client,
    url: &str,
    slug: &str,
) -> Result<(u64, Option<u64>), String> {
    let response = client
        .get(url)
        .header("Accept", "application/json")
        .header("Accept-Language", "en-US,en;q=0.9")
        .header("Referer", "https://kick.com/")
        .header("Sec-Fetch-Dest", "empty")
        .header("Sec-Fetch-Mode", "cors")
        .header("Sec-Fetch-Site", "same-origin")
        .send()
        .await
        .map_err(|e| {
            if e.is_timeout() {
                format!("Таймаут (канал '{}')", slug)
            } else {
                format!("Ошибка запроса: {}", e)
            }
        })?;

    let status = response.status();
    info!("Kick API: HTTP {}", status);

    if status.as_u16() == 404 {
        return Err(format!("Канал '{}' не найден на Kick", slug));
    }

    if !status.is_success() {
        return Err(format!("Kick API ошибка: HTTP {}", status));
    }

    let body_text = response
        .text()
        .await
        .map_err(|e| format!("Ошибка чтения: {}", e))?;

    let channel: KickChannelResponse =
        serde_json::from_str(&body_text).map_err(|e| format!("Ошибка парсинга: {}", e))?;

    info!("Kick: идентификатор чата получен из API");
    Ok((channel.chatroom.id, channel.id))
}

/// Fallback: извлекает chatroom_id из HTML страницы канала.
/// Ищет паттерн "chatroom":{"id":NNN в HTML/JS коде страницы.
async fn try_kick_html(client: &reqwest::Client, slug: &str) -> Result<(u64, Option<u64>), String> {
    let page_url = format!("https://kick.com/{}", slug);

    let response = client
        .get(&page_url)
        .header("Accept", "text/html,application/xhtml+xml")
        .header("Accept-Language", "en-US,en;q=0.9")
        .header("Sec-Fetch-Dest", "document")
        .header("Sec-Fetch-Mode", "navigate")
        .header("Sec-Fetch-Site", "none")
        .send()
        .await
        .map_err(|e| format!("Ошибка загрузки страницы: {}", e))?;

    if response.status().as_u16() == 404 {
        return Err(format!("Канал '{}' не найден на Kick", slug));
    }
    if !response.status().is_success() {
        return Err(format!("HTTP {} для страницы канала", response.status()));
    }

    // Ограничение размера ответа (5MB max, defense-in-depth)
    let content_length = response.content_length().unwrap_or(0);
    if content_length > 5 * 1024 * 1024 {
        return Err(format!("Ответ слишком большой: {} байт", content_length));
    }

    let html = response
        .text()
        .await
        .map_err(|e| format!("Ошибка чтения HTML: {}", e))?;

    if html.len() > 5 * 1024 * 1024 {
        return Err("HTML страница слишком большая".to_string());
    }

    // Ищем паттерн "chatroom":{"id":NNN
    // Может быть в __NEXT_DATA__ или inline скриптах
    let patterns = [
        "\"chatroom\":{\"id\":",
        "\"chatroom_id\":",
        "chatroom\":{\"id\":",
    ];

    for pattern in &patterns {
        if let Some(start) = html.find(pattern) {
            let after = &html[start + pattern.len()..];
            // Извлекаем число
            let num_str: String = after.chars().take_while(|c| c.is_ascii_digit()).collect();
            if let Ok(id) = num_str.parse::<u64>() {
                if id > 0 {
                    info!("Kick: идентификатор чата получен из HTML");
                    return Ok((id, None));
                }
            }
        }
    }

    Err("Kick не вернул идентификатор чата".to_string())
}

/// Собирает URL Pusher WebSocket из app key и кластера.
fn pusher_ws_url(app_key: &str, cluster: &str) -> String {
    format!(
        "wss://ws-{}.pusher.com/app/{}?protocol=7&client=js&version=8.4.0-rc2&flash=false",
        cluster, app_key
    )
}

/// Достаёт (app_key, cluster) из ответа realtime API.
/// Значения подставляются в URL, поэтому пропускаем только [a-z0-9-].
fn parse_pusher_credentials(body: &str) -> Option<(String, String)> {
    let resp: KickRealtimeResponse = serde_json::from_str(body).ok()?;
    let conn = resp
        .data
        .connections
        .into_iter()
        .find(|c| c.provider == "pusher")?;
    let key = conn.credentials.get("app_key")?.as_str()?;
    let cluster = conn.credentials.get("cluster")?.as_str()?;
    let safe = |s: &str, max: usize| {
        !s.is_empty() && s.len() <= max && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
    };
    if !safe(key, 64) || !safe(cluster, 32) {
        return None;
    }
    Some((key.to_string(), cluster.to_string()))
}

/// Узнаёт у Kick актуальный Pusher app key и кластер.
///
/// Kick ротирует ключ, а со старым Pusher отвечает ошибкой 4001
/// («App key not in this cluster») — чат просто не подключается.
/// При любой ошибке возвращает URL с запасным ключом.
///
/// # Аргументы
/// * `channel_id` — ID канала вещателя; без него спрашиваем общий эндпоинт
pub async fn resolve_pusher_url(channel_id: Option<u64>) -> String {
    let fallback = pusher_ws_url(KICK_PUSHER_FALLBACK_KEY, KICK_PUSHER_FALLBACK_CLUSTER);

    let url = match channel_id {
        Some(cid) => format!("{}/channels/{}/chat/connection", KICK_REALTIME_API, cid),
        None => format!("{}/connection", KICK_REALTIME_API),
    };
    let body = serde_json::json!({
        "client": { "id": uuid::Uuid::new_v4().to_string(), "type": "web" },
        "capabilities": { "accepted_providers": [{ "provider": "pusher" }] }
    });

    let client = match reqwest::Client::builder()
        .user_agent(BROWSER_USER_AGENT)
        .timeout(std::time::Duration::from_secs(10))
        .use_rustls_tls()
        .build()
    {
        Ok(c) => c,
        Err(_) => {
            warn!("Kick realtime: ошибка создания HTTP клиента");
            return fallback;
        }
    };

    let response = match client
        .post(&url)
        .header("Accept", "application/json")
        .header("Origin", "https://kick.com")
        .header("Referer", "https://kick.com/")
        .json(&body)
        .send()
        .await
    {
        Ok(r) => r,
        Err(_) => {
            warn!("Kick realtime: запрос не удался, используется запасной ключ");
            return fallback;
        }
    };

    let status = response.status();
    let text = response.text().await.unwrap_or_default();
    if !status.is_success() {
        warn!("Kick realtime: HTTP {} — запасной ключ", status);
        return fallback;
    }

    match parse_pusher_credentials(&text) {
        Some((key, cluster)) => {
            info!("Kick realtime: получены параметры Pusher");
            pusher_ws_url(&key, &cluster)
        }
        None => {
            warn!("Kick realtime: в ответе нет Pusher, используется запасной ключ");
            fallback
        }
    }
}

/// Подключается к чату Kick через Pusher WebSocket и слушает сообщения.
///
/// Отправляет каждое сообщение чата во frontend через Tauri event `chat-message`.
/// Использует Pusher протокол: subscribe, ping/pong.
///
/// # Аргументы
/// * `channel` — имя канала Kick (slug)
/// * `chatroom_id` — ID chatroom из API
/// * `app_handle` — хэндл Tauri для отправки событий
/// * `should_stop` — флаг для остановки
pub async fn connect_and_listen(
    channel: String,
    chatroom_id: u64,
    channel_id: Option<u64>,
    app_handle: tauri::AppHandle,
    should_stop: Arc<AtomicBool>,
) {
    // Сбрасываем флаг остановки
    should_stop.store(false, Ordering::Relaxed);

    let channel_lower = channel.to_lowercase();
    info!("Подключение к Kick Pusher");
    let pusher_url = resolve_pusher_url(channel_id).await;
    let ws_stream =
        match tokio::time::timeout(Duration::from_secs(15), connect_async(pusher_url.as_str()))
            .await
        {
            Ok(Ok((stream, _))) => stream,
            Ok(Err(_)) => {
                error!("Ошибка подключения к Kick Pusher");
                let _ = app_handle.emit("kick-chat-error", "Ошибка подключения к Kick Pusher");
                return;
            }
            Err(_) => {
                warn!("Таймаут подключения к Kick Pusher");
                let _ = app_handle.emit("kick-chat-error", "Таймаут подключения к Kick");
                return;
            }
        };
    let (mut write, mut read) = ws_stream.split();

    let room = format!("chatrooms.{chatroom_id}.v2");
    let mut stage = PusherStage::Connecting;
    let handshake = tokio::time::sleep(Duration::from_secs(10));
    tokio::pin!(handshake);
    let mut heartbeat = Heartbeat::new(Duration::from_secs(90));

    'listen: loop {
        if should_stop.load(Ordering::Relaxed) {
            break;
        }
        tokio::select! {
            _ = &mut handshake, if stage != PusherStage::Connected => {
                warn!("Kick Pusher: таймаут ожидания подтверждения {:?}", stage);
                let reason = if stage == PusherStage::Subscribing {
                    "Kick не подтвердил подписку на чат"
                } else {
                    "Таймаут подключения к Kick"
                };
                let _ = app_handle.emit("kick-chat-error", reason);
                return;
            }
            msg = read.next() => {
                heartbeat.received();
                let text = match msg {
                    Some(Ok(Message::Text(text))) => text,
                    Some(Ok(Message::Close(_))) | Some(Err(_)) | None => {
                        warn!("Обрыв соединения с Kick Pusher");
                        break;
                    }
                    _ => continue,
                };
                let Ok(msg) = serde_json::from_str::<PusherMessage>(&text) else { continue };
                match msg.event.as_str() {
                    "pusher:ping" => {
                        let pong = serde_json::json!({"event": "pusher:pong", "data": {}});
                        if !send_frame(&mut write, Message::Text(pong.to_string().into())).await {
                            warn!("Kick Pusher: обрыв при отправке pong");
                            break;
                        }
                    }
                    "pusher:error" | "pusher:subscription_error" | "pusher_internal:subscription_error" => {
                        if msg.channel.as_deref().is_some_and(|c| c != room) {
                            warn!("Kick: ошибка подписки на дополнительный канал");
                            continue;
                        }
                        warn!("Kick Pusher отклонил подключение к чату");
                        if stage == PusherStage::Connected {
                            break;
                        }
                        let reason = msg.data.get("message").and_then(|v| v.as_str())
                            .unwrap_or("не удалось подключиться к чату");
                        let _ = app_handle.emit("kick-chat-error", format!("Kick Pusher: {reason}"));
                        return;
                    }
                    "pusher:connection_established" if stage == PusherStage::Connecting => {
                        // Отдельные каналы модерации и подарков не подтверждают вход в основной чат.
                        let mut topics = vec![room.clone(), format!("chatrooms.{chatroom_id}")];
                        if let Some(cid) = channel_id {
                            topics.push(format!("channel_{cid}"));
                        }
                        for topic in topics {
                            let sub = serde_json::json!({
                                "event": "pusher:subscribe", "data": { "channel": topic }
                            });
                            if !send_frame(&mut write, Message::Text(sub.to_string().into())).await {
                                warn!("Kick Pusher: обрыв при отправке подписки");
                                break 'listen;
                            }
                        }
                        stage = PusherStage::Subscribing;
                        handshake.as_mut().reset(tokio::time::Instant::now() + Duration::from_secs(10));
                    }
                    _ if stage == PusherStage::Subscribing && confirms_subscription(&msg, &room) => {
                        stage = PusherStage::Connected;
                        let _ = app_handle.emit("kick-chat-connected", &channel_lower);
                    }
                    _ if stage == PusherStage::Connected => {
                        handle_pusher_message(msg, &channel_lower, &app_handle);
                    }
                    _ => {}
                }
            }
            _ = tokio::time::sleep(Duration::from_secs(1)) => {
                if !heartbeat.alive(&mut write).await {
                    warn!("Kick Pusher: таймаут ответа на WebSocket Ping");
                    break;
                }
            }
        }
    }

    if stage == PusherStage::Connected || should_stop.load(Ordering::Relaxed) {
        let _ = app_handle.emit("kick-chat-disconnected", &channel_lower);
    } else {
        let _ = app_handle.emit("kick-chat-error", "Соединение с Kick прервано");
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PusherStage {
    Connecting,
    Subscribing,
    Connected,
}

fn confirms_subscription(message: &PusherMessage, room: &str) -> bool {
    message.event == "pusher_internal:subscription_succeeded"
        && message.channel.as_deref() == Some(room)
}

// ──────────────────────────────────────────────────────────
// Внутренние функции
// ──────────────────────────────────────────────────────────

/// Получает текущий язык из настроек приложения.
fn get_language(app_handle: &tauri::AppHandle) -> String {
    app_handle
        .try_state::<crate::config::ConfigState>()
        .and_then(|config_state| {
            config_state
                .settings
                .try_lock()
                .ok()
                .map(|s| s.language.clone())
        })
        .unwrap_or_else(|| "ru".to_string())
}

/// У Kick данные события приходят как вложенный объект или как JSON-строка.
fn event_data<T: serde::de::DeserializeOwned>(data: &serde_json::Value) -> Option<T> {
    match data {
        serde_json::Value::String(raw) => serde_json::from_str(raw).ok(),
        value => serde_json::from_value(value.clone()).ok(),
    }
}

fn parse_moderation(msg: &PusherMessage) -> Option<Moderation> {
    match msg.event.as_str() {
        "App\\Events\\MessageDeletedEvent" => {
            let deleted: KickMessageDeletedData = event_data(&msg.data)?;
            // Вложенный id относится к сообщению, внешний может быть ID события.
            let id = match deleted.message {
                Some(message) => message.id,
                None => deleted.id,
            }?;
            (!id.is_empty()).then_some(Moderation::Message(id))
        }
        "App\\Events\\UserBannedEvent" => {
            let banned: KickUserBannedData = event_data(&msg.data)?;
            let user = banned.user?;
            let name = user.slug.filter(|s| !s.is_empty()).or(user.username)?;
            (!name.trim().is_empty()).then(|| Moderation::User(name.trim().to_lowercase()))
        }
        "App\\Events\\ChatroomClearEvent" => Some(Moderation::Channel),
        _ => None,
    }
}

/// Регистрируем запись до показа в интерфейсе, чтобы её можно было сразу отменить.
fn dispatch_chat_message(app: &tauri::AppHandle, msg: ChatMessage) {
    crate::tts::try_enqueue(app, &msg);
    let _ = app.emit("chat-message", &msg);
    if let Some(overlay) = app.try_state::<crate::overlay::OverlayState>() {
        overlay.send_chat(msg);
    }
}

/// Обрабатывает одно Pusher сообщение после подтверждения подписки.
fn handle_pusher_message(pusher_msg: PusherMessage, channel: &str, app_handle: &tauri::AppHandle) {
    if let Some(action) = parse_moderation(&pusher_msg) {
        action.apply(app_handle, "kick", channel);
        return;
    }
    match pusher_msg.event.as_str() {
        // Новое сообщение в чате
        "App\\Events\\ChatMessageEvent" | "App\\Events\\ChatMessageSentEvent" => {
            // data — JSON строка внутри JSON (Pusher протокол)
            let data_str = match pusher_msg.data.as_str() {
                Some(s) => s.to_string(),
                None => match serde_json::to_string(&pusher_msg.data) {
                    Ok(s) => s,
                    Err(_) => return,
                },
            };

            if let Some(chat_msg) = parse_kick_message(&data_str, channel) {
                dispatch_chat_message(app_handle, chat_msg);
            }
        }

        // Подписка на канал
        "App\\Events\\SubscriptionEvent" => {
            let data_str = match pusher_msg.data.as_str() {
                Some(s) => s.to_string(),
                None => match serde_json::to_string(&pusher_msg.data) {
                    Ok(s) => s,
                    Err(_) => return,
                },
            };

            if let Ok(sub) = serde_json::from_str::<KickSubscriptionData>(&data_str) {
                let username = sub.username.unwrap_or_else(|| "???".to_string());
                let months = sub.months.unwrap_or(1);
                let lang = get_language(app_handle);
                let is_ru = lang == "ru";
                let (event_type, system_message) = if months > 1 {
                    (
                        "resub",
                        if is_ru {
                            format!(
                                "{} переподписался на {} {}!",
                                username,
                                months,
                                super::plural_ru(months, "месяц", "месяца", "месяцев")
                            )
                        } else {
                            format!("{} resubscribed for {} months!", username, months)
                        },
                    )
                } else {
                    (
                        "sub",
                        if is_ru {
                            format!("{} подписался на канал!", username)
                        } else {
                            format!("{} subscribed!", username)
                        },
                    )
                };
                info!("Kick: {}", event_type);

                let chat_msg = ChatMessage {
                    id: uuid::Uuid::new_v4().to_string(),
                    platform: Platform::Kick,
                    username: username.to_lowercase(),
                    display_name: username,
                    color: None,
                    badges: Vec::new(),
                    message: String::new(),
                    emotes: Vec::new(),
                    timestamp: SystemTime::now()
                        .duration_since(SystemTime::UNIX_EPOCH)
                        .unwrap_or_default()
                        .as_millis() as i64,
                    channel: channel.to_string(),
                    reply_to: None,
                    reply_text: None,
                    reply_id: None,
                    reply_username: None,
                    event_type: Some(event_type.to_string()),
                    system_message: Some(system_message),
                };
                dispatch_chat_message(app_handle, chat_msg);
            }
        }

        // Подарочные подписки
        "App\\Events\\GiftedSubscriptionsEvent" => {
            let data_str = match pusher_msg.data.as_str() {
                Some(s) => s.to_string(),
                None => match serde_json::to_string(&pusher_msg.data) {
                    Ok(s) => s,
                    Err(_) => return,
                },
            };

            if let Ok(gift) = serde_json::from_str::<KickGiftedSubscriptionsData>(&data_str) {
                let gifter = gift.gifter_username.unwrap_or_else(|| "???".to_string());
                let count = gift.gifted_usernames.map(|v| v.len()).unwrap_or(1);
                let lang = get_language(app_handle);
                let system_message = if lang == "ru" {
                    format!(
                        "{} подарил {} {}!",
                        gifter,
                        count,
                        super::plural_ru(count as u32, "подписку", "подписки", "подписок")
                    )
                } else {
                    format!("{} gifted {} subs!", gifter, count)
                };
                info!("Kick: submysterygift");

                let chat_msg = ChatMessage {
                    id: uuid::Uuid::new_v4().to_string(),
                    platform: Platform::Kick,
                    username: gifter.to_lowercase(),
                    display_name: gifter,
                    color: None,
                    badges: Vec::new(),
                    message: String::new(),
                    emotes: Vec::new(),
                    timestamp: SystemTime::now()
                        .duration_since(SystemTime::UNIX_EPOCH)
                        .unwrap_or_default()
                        .as_millis() as i64,
                    channel: channel.to_string(),
                    reply_to: None,
                    reply_text: None,
                    reply_id: None,
                    reply_username: None,
                    event_type: Some("submysterygift".to_string()),
                    system_message: Some(system_message),
                };
                dispatch_chat_message(app_handle, chat_msg);
            }
        }

        // Kicks-подарок (монетизация Kick, аналог битов Twitch).
        // Событие без префикса App\Events\ — так его шлёт Kick.
        "KicksGifted" => {
            let data_str = match pusher_msg.data.as_str() {
                Some(s) => s.to_string(),
                None => match serde_json::to_string(&pusher_msg.data) {
                    Ok(s) => s,
                    Err(_) => return,
                },
            };

            let lang = get_language(app_handle);
            if let Some(chat_msg) = parse_kicks_gift(&data_str, channel, &lang) {
                info!("Kick: KicksGifted");
                dispatch_chat_message(app_handle, chat_msg);
            }
        }

        // Служебные события Kick — в чат не выводим:
        // GoalProgressUpdateEvent (прогресс целей канала),
        // KicksLeaderboardUpdated (таблица лидеров по подаркам).
        "GoalProgressUpdateEvent" | "KicksLeaderboardUpdated" => {}

        // Подтверждение подписки
        "pusher_internal:subscription_succeeded" => {
            info!("Kick: подписка на канал подтверждена");
        }

        // Остальные события игнорируем
        _ => {}
    }
}

/// Парсит событие `KicksGifted` (подарок Kicks) в `ChatMessage`.
///
/// Kicks — монетизация Kick (аналог битов Twitch): зритель отправляет
/// подарок, опционально с текстом. Показываем системным событием.
fn parse_kicks_gift(data_str: &str, channel: &str, lang: &str) -> Option<ChatMessage> {
    let kicks: KicksGiftedData = serde_json::from_str(data_str).ok()?;

    let username = kicks
        .sender
        .as_ref()
        .and_then(|s| s.username.clone())
        .unwrap_or_else(|| "???".to_string());
    let color = kicks
        .sender
        .as_ref()
        .and_then(|s| s.username_color.clone())
        .filter(|c| !c.is_empty());
    let gift_name = kicks
        .gift
        .as_ref()
        .and_then(|g| g.name.clone())
        .filter(|n| !n.is_empty())
        .unwrap_or_else(|| "Kicks".to_string());
    let amount = kicks.gift.as_ref().and_then(|g| g.amount).unwrap_or(1);

    let count_suffix = if amount > 1 {
        format!(" x{}", amount)
    } else {
        String::new()
    };
    let system_message = if lang == "en" {
        format!("{} sent {}{}", username, gift_name, count_suffix)
    } else {
        format!("{} отправил {}{}", username, gift_name, count_suffix)
    };

    // Сообщение от зрителя, приложенное к подарку (если есть)
    let user_text = kicks.message.unwrap_or_default();
    let (clean_message, emotes) = extract_kick_emotes(&user_text);

    Some(ChatMessage {
        id: uuid::Uuid::new_v4().to_string(),
        platform: Platform::Kick,
        username: username.to_lowercase(),
        display_name: username,
        color,
        badges: Vec::new(),
        message: clean_message,
        emotes,
        timestamp: SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as i64,
        channel: channel.to_string(),
        reply_to: None,
        reply_text: None,
        reply_id: None,
        reply_username: None,
        event_type: Some("kicks_gift".to_string()),
        system_message: Some(system_message),
    })
}

/// Парсит данные сообщения Kick в единый формат `ChatMessage`.
///
/// # Аргументы
/// * `data_str` — JSON строка с данными сообщения
/// * `channel` — имя канала Kick
fn parse_kick_message(data_str: &str, channel: &str) -> Option<ChatMessage> {
    let data: KickChatMessageData = serde_json::from_str(data_str).ok()?;

    // Пропускаем системные сообщения
    if let Some(ref t) = data.msg_type {
        if t != "message" && t != "reply" {
            return None;
        }
    }

    let username = data.sender.slug.to_lowercase();
    let display_name = data.sender.username.clone();

    // Цвет ника
    let color = data
        .sender
        .identity
        .as_ref()
        .and_then(|i| i.color.clone())
        .filter(|c| !c.is_empty());

    // Бейджи
    let badges = data
        .sender
        .identity
        .as_ref()
        .and_then(|i| i.badges.as_ref())
        .map(|badges| {
            badges
                .iter()
                .map(|b| Badge {
                    id: b.badge_type.clone(),
                    version: "1".to_string(),
                    image_url: String::new(),
                    title: b.text.clone(),
                })
                .collect::<Vec<Badge>>()
        })
        .unwrap_or_default();

    // Извлекаем эмоуты из Kick сообщения
    // Kick использует формат [emote:ID:code] в тексте — нужно извлечь
    let (clean_message, emotes) = extract_kick_emotes(&data.content);

    // Временная метка
    let timestamp = data
        .created_at
        .as_ref()
        .and_then(|ts| {
            // Формат: "2024-01-01T00:00:00.000000Z"
            chrono_parse_timestamp(ts)
        })
        .unwrap_or_else(|| {
            SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis() as i64
        });

    // Сохраняем идентификатор оригинала и логин отдельно от отображаемого имени.
    let metadata = data
        .metadata
        .filter(|_| data.msg_type.as_deref() == Some("reply"));
    let sender = metadata
        .as_ref()
        .and_then(|meta| meta.original_sender.as_ref());
    let original = metadata
        .as_ref()
        .and_then(|meta| meta.original_message.as_ref());
    let reply_to = sender.and_then(|s| s.username.clone());
    let reply_username = sender
        .and_then(|s| s.slug.as_deref().filter(|s| !s.is_empty()))
        .or(reply_to.as_deref())
        .map(str::to_lowercase);
    let reply_text = original.and_then(|m| m.content.clone());
    let reply_id = original.and_then(|m| match m.id.as_ref()? {
        serde_json::Value::String(id) if !id.is_empty() => Some(id.clone()),
        serde_json::Value::Number(id) => Some(id.to_string()),
        _ => None,
    });

    Some(ChatMessage {
        id: data.id,
        platform: Platform::Kick,
        username,
        display_name,
        color,
        badges,
        message: clean_message,
        emotes,
        timestamp,
        channel: channel.to_string(),
        reply_to,
        reply_text,
        reply_id,
        reply_username,
        event_type: None,
        system_message: None,
    })
}

/// Извлекает эмоуты из текста Kick сообщения.
///
/// Kick использует формат `[emote:123456:EmoteName]` в тексте.
/// Функция возвращает очищенный текст и список эмоутов с позициями.
fn extract_kick_emotes(content: &str) -> (String, Vec<EmoteRef>) {
    let mut clean = String::new();
    let mut emotes = Vec::new();
    let mut chars = content.char_indices().peekable();

    while let Some((byte_pos, ch)) = chars.next() {
        if ch == '[' {
            // Попробуем найти [emote:ID:code]
            if let Some(end_rel) = content[byte_pos..].find(']') {
                let bracket_content = &content[byte_pos + 1..byte_pos + end_rel];
                let parts: Vec<&str> = bracket_content.splitn(3, ':').collect();

                if parts.len() == 3 && parts[0] == "emote" {
                    let emote_id = parts[1];
                    let emote_code = parts[2];

                    // Валидация emote ID: только цифры (defense-in-depth)
                    if !emote_id.chars().all(|c| c.is_ascii_digit()) {
                        clean.push('[');
                        continue;
                    }

                    // Позиция в chars (Unicode-корректная)
                    let char_start = clean.chars().count();
                    clean.push_str(emote_code);
                    let char_end = clean.chars().count().saturating_sub(1);

                    // URL эмоута Kick
                    let url = format!("https://files.kick.com/emotes/{}/fullsize", emote_id);

                    emotes.push(EmoteRef {
                        id: emote_id.to_string(),
                        code: emote_code.to_string(),
                        url,
                        start: char_start,
                        end: char_end,
                        is_gif: false,
                    });

                    // Пропускаем до ']' включительно
                    let skip_to = byte_pos + end_rel + 1;
                    while let Some(&(next_pos, _)) = chars.peek() {
                        if next_pos >= skip_to {
                            break;
                        }
                        chars.next();
                    }
                    continue;
                }
            }
            // Не эмоут — копируем как есть
            clean.push('[');
        } else {
            clean.push(ch);
        }
    }

    (clean, emotes)
}

/// Парсит ISO 8601 timestamp в Unix миллисекунды.
/// Простой парсер без внешних зависимостей.
fn chrono_parse_timestamp(ts: &str) -> Option<i64> {
    // Формат: "2024-01-15T12:30:45.123456Z" или "2024-01-15T12:30:45Z"
    let ts = ts.trim_end_matches('Z');
    let parts: Vec<&str> = ts.split('T').collect();
    if parts.len() != 2 {
        return None;
    }

    let date_parts: Vec<&str> = parts[0].split('-').collect();
    if date_parts.len() != 3 {
        return None;
    }

    let year: i64 = date_parts[0].parse().ok()?;
    let month: i64 = date_parts[1].parse().ok()?;
    let day: i64 = date_parts[2].parse().ok()?;

    let time_and_frac: Vec<&str> = parts[1].splitn(2, '.').collect();
    let time_parts: Vec<&str> = time_and_frac[0].split(':').collect();
    if time_parts.len() != 3 {
        return None;
    }

    let hour: i64 = time_parts[0].parse().ok()?;
    let min: i64 = time_parts[1].parse().ok()?;
    let sec: i64 = time_parts[2].parse().ok()?;

    // Упрощённый расчёт Unix timestamp (не учитывает високосные секунды)
    let days = days_from_civil(year, month, day);
    let timestamp_secs = days * 86400 + hour * 3600 + min * 60 + sec;

    Some(timestamp_secs * 1000) // в миллисекундах
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::{SinkExt, StreamExt};

    /// Реальные данные события KicksGifted, снятые с живого канала.
    const KICKS_GIFT_JSON: &str = r##"{"gift_transaction_id":"5e464b2d-50bf-40c0-9368-480905588816","message":"","sender":{"id":126107007,"username":"ramij700","username_color":"#FFFFFF","profile_picture":"https://kick.com/img/default-profile-pictures/default-avatar-2.webp"},"gift":{"gift_id":"hell_yeah","name":"Hell Yeah","amount":1,"type":"BASIC","tier":"BASIC","character_limit":0,"pinned_time":0},"created_at":"2026-09-06T12:55:59.907762783Z"}"##;

    #[test]
    fn parses_pusher_credentials() {
        let pusher = r#"{"data":{"connections":[{"credentials":{"app_key":"34bf7a0ff419a2a775b9","cluster":"us2"},"provider":"pusher"}],"mode":"websocket"},"message":"success"}"#;
        assert_eq!(
            parse_pusher_credentials(pusher),
            Some(("34bf7a0ff419a2a775b9".to_string(), "us2".to_string()))
        );

        // Kick может вернуть только Centrifugo — тогда нужен запасной ключ
        let centrifugo = r#"{"data":{"connections":[{"credentials":{"url":"wss://realtime.us-east-1.platform.kick.com/connection/websocket"},"provider":"centrifugo"}]}}"#;
        assert_eq!(parse_pusher_credentials(centrifugo), None);

        // Значения уходят в URL — посторонние символы не пропускаем
        let evil = r#"{"data":{"connections":[{"credentials":{"app_key":"abc/../x?y","cluster":"us2"},"provider":"pusher"}]}}"#;
        assert_eq!(parse_pusher_credentials(evil), None);
    }

    #[test]
    fn parses_kicks_gift() {
        let msg =
            parse_kicks_gift(KICKS_GIFT_JSON, "nodwingaming", "ru").expect("подарок распарсен");
        assert_eq!(msg.display_name, "ramij700");
        assert_eq!(msg.username, "ramij700");
        assert_eq!(msg.event_type.as_deref(), Some("kicks_gift"));
        assert_eq!(
            msg.system_message.as_deref(),
            Some("ramij700 отправил Hell Yeah")
        );
        assert_eq!(msg.color.as_deref(), Some("#FFFFFF"));
        assert!(msg.message.is_empty(), "текста от зрителя не было");

        // Английская локализация
        let en = parse_kicks_gift(KICKS_GIFT_JSON, "c", "en").unwrap();
        assert_eq!(
            en.system_message.as_deref(),
            Some("ramij700 sent Hell Yeah")
        );
    }

    #[test]
    fn parses_kicks_gift_with_message_and_amount() {
        let json = r##"{"message":"Привет всем!","sender":{"username":"viewer1","username_color":"#00FF00"},"gift":{"gift_id":"boom","name":"Boom","amount":5,"tier":"PREMIUM"}}"##;
        let msg = parse_kicks_gift(json, "c", "ru").expect("распарсен");
        assert_eq!(
            msg.system_message.as_deref(),
            Some("viewer1 отправил Boom x5")
        );
        assert_eq!(msg.message, "Привет всем!");
    }

    #[test]
    fn kicks_gift_survives_missing_fields() {
        // Неполные данные не должны ронять приложение
        let msg = parse_kicks_gift("{}", "c", "ru").expect("парсится с дефолтами");
        assert_eq!(msg.system_message.as_deref(), Some("??? отправил Kicks"));
        // Совсем не JSON — просто None, без паники
        assert!(parse_kicks_gift("not json", "c", "ru").is_none());
    }

    #[test]
    fn only_confirmation_for_main_chatroom_unlocks_chat() {
        let room = "chatrooms.123.v2";
        let mut msg = PusherMessage {
            event: "pusher_internal:subscription_succeeded".into(),
            channel: None,
            data: serde_json::Value::Null,
        };
        assert!(!confirms_subscription(&msg, room));
        for other in ["channel_123", "chatrooms.123", "chatrooms.456.v2"] {
            msg.channel = Some(other.to_string());
            assert!(!confirms_subscription(&msg, room));
        }
        msg.channel = Some(room.to_string());
        assert!(confirms_subscription(&msg, room));
        msg.event = "pusher:error".into();
        assert!(!confirms_subscription(&msg, room));
    }

    #[test]
    fn moderation_targets_message_or_user_not_event() {
        let mut msg = PusherMessage {
            event: "App\\Events\\MessageDeletedEvent".into(),
            data: serde_json::json!({"id":"event","message":{"id":"original"}}),
            channel: None,
        };
        assert_eq!(
            parse_moderation(&msg),
            Some(Moderation::Message("original".into()))
        );
        msg.data = serde_json::json!({"id":"event","message":{}});
        assert_eq!(parse_moderation(&msg), None);
        msg.data = serde_json::json!({"id":"legacy"});
        assert_eq!(
            parse_moderation(&msg),
            Some(Moderation::Message("legacy".into()))
        );
        msg.event = "App\\Events\\UserBannedEvent".into();
        msg.data = serde_json::json!(r#"{"user":{"slug":"User_1","username":"Display"}}"#);
        assert_eq!(
            parse_moderation(&msg),
            Some(Moderation::User("user_1".into()))
        );
        msg.data = serde_json::json!({"user":{}});
        assert_eq!(parse_moderation(&msg), None);
        msg.event = "App\\Events\\ChatroomClearEvent".into();
        assert_eq!(parse_moderation(&msg), Some(Moderation::Channel));
    }

    #[test]
    fn reads_original_message_and_sender_without_changing_visible_names() {
        let mut data = serde_json::json!({
            "id":"reply", "type":"reply", "content":"ответ",
            "sender":{"username":"User","slug":"USER"},
            "metadata":{
                "original_message":{"id":"original","content":"цитата"},
                "original_sender":{"slug":"Login","username":"Автор"}
            }
        });
        let parse =
            |value: &serde_json::Value| parse_kick_message(&value.to_string(), "room").unwrap();
        let reply = parse(&data);
        assert_eq!(reply.id, "reply");
        assert_eq!(reply.username, "user");
        assert_eq!(reply.reply_id.as_deref(), Some("original"));
        assert_eq!(reply.reply_username.as_deref(), Some("login"));
        assert_eq!(reply.reply_to.as_deref(), Some("Автор"));
        assert_eq!(reply.reply_text.as_deref(), Some("цитата"));
        data["metadata"]["original_sender"] = serde_json::json!({"username":"User2"});
        data["metadata"]["original_message"] = serde_json::json!({"content":"цитата"});
        let reply = parse(&data);
        assert!(reply.reply_id.is_none());
        assert_eq!(reply.reply_username.as_deref(), Some("user2"));
    }

    /// Инвентаризация ВСЕХ событий, которые Kick шлёт в chatroom-канал.
    /// `cargo test probe_kick_events -- --ignored --nocapture`
    ///
    /// Печатает только типы событий и счётчики без имён, текста и ID каналов.
    #[tokio::test]
    #[ignore]
    async fn probe_kick_events() {
        let slug = std::env::var("PROBE_KICK").unwrap_or_else(|_| "suspendas".to_string());
        let secs: u64 = std::env::var("PROBE_SECS")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(90);

        // События, которые приложение сейчас понимает
        let handled = [
            "App\\Events\\ChatMessageEvent",
            "App\\Events\\ChatMessageSentEvent",
            "App\\Events\\MessageDeletedEvent",
            "App\\Events\\UserBannedEvent",
            "App\\Events\\ChatroomClearEvent",
            "App\\Events\\SubscriptionEvent",
            "App\\Events\\GiftedSubscriptionsEvent",
        ];

        // Достаём и chatroom_id, и channel_id — уведомления (закрепы, опросы,
        // награды) Kick шлёт в канал вещателя channel.{channel_id}, а не в чат
        let client = reqwest::Client::builder()
            .user_agent(BROWSER_USER_AGENT)
            .timeout(std::time::Duration::from_secs(15))
            .cookie_store(true)
            .use_rustls_tls()
            .build()
            .unwrap();
        let _ = client.get("https://kick.com/").send().await;
        let body = client
            .get(format!("https://kick.com/api/v2/channels/{}", slug))
            .header("Accept", "application/json")
            .send()
            .await
            .expect("kick api")
            .text()
            .await
            .expect("body");
        let v: serde_json::Value = serde_json::from_str(&body).expect("json");
        let chatroom_id = v["chatroom"]["id"].as_u64().expect("chatroom id");
        let channel_id = v["id"].as_u64().expect("channel id");

        let (ws, _) = tokio_tungstenite::connect_async(resolve_pusher_url(Some(channel_id)).await)
            .await
            .expect("Pusher connect");
        let (mut write, mut read) = ws.split();

        let mut seen: std::collections::BTreeMap<String, usize> = Default::default();
        let deadline = tokio::time::sleep(std::time::Duration::from_secs(secs));
        tokio::pin!(deadline);

        loop {
            tokio::select! {
                _ = &mut deadline => break,
                msg = read.next() => match msg {
                    Some(Ok(Message::Text(text))) => {
                        if let Ok(pm) = serde_json::from_str::<PusherMessage>(&text) {
                            if pm.event == "pusher:connection_established" {
                                for ch in [
                                    format!("chatrooms.{}.v2", chatroom_id),
                                    format!("chatrooms.{}", chatroom_id),
                                    format!("chatroom_{}", chatroom_id),
                                    format!("channel.{}", channel_id),
                                    format!("channel_{}", channel_id),
                                    format!("predictions-channel-{}", channel_id),
                                ] {
                                    let sub = serde_json::json!({
                                        "event": "pusher:subscribe", "data": { "channel": ch }
                                    });
                                    let _ = write.send(Message::Text(sub.to_string().into())).await;
                                }
                                continue;
                            }
                            if pm.event.starts_with("pusher") { continue; }

                            let source = match pm.channel.as_deref() {
                                Some(ch) if ch.starts_with("chatrooms.") && ch.ends_with(".v2") => "chatrooms.v2",
                                Some(ch) if ch.starts_with("chatrooms.") => "chatrooms",
                                Some(ch) if ch.starts_with("channel_") => "channel_",
                                Some(ch) if ch.starts_with("channel.") => "channel.",
                                _ => "other",
                            };
                            let key = format!("{}   @{}", pm.event, source);
                            *seen.entry(key).or_default() += 1;
                        }
                    }
                    Some(Err(_)) | None => break,
                    _ => {}
                }
            }
        }

        println!("\n=== События Kick за {}с ===", secs);
        for (event, count) in &seen {
            let name = event.split("   @").next().unwrap_or(event);
            let known = handled.contains(&name);
            println!(
                "{} {:<70} x{}",
                if known {
                    "  [есть]"
                } else {
                    "* [НОВОЕ]"
                },
                event,
                count
            );
        }
        println!("Всего типов: {}", seen.len());
    }

    /// Ручная сетевая проверка Kick: chatroom_id + Pusher WebSocket.
    /// `cargo test probe_kick_pusher -- --ignored --nocapture`
    ///
    /// Проверяет, что Pusher app key жив, подписка подтверждается
    /// и события чата приходят в ожидаемом формате.
    #[tokio::test]
    #[ignore]
    async fn probe_kick_pusher() {
        let slug = std::env::var("PROBE_KICK").unwrap_or_else(|_| "suspendas".to_string());

        let (chatroom_id, channel_id) = match fetch_chatroom_id(&slug).await {
            Ok(ids) => ids,
            Err(_) => panic!("fetch_chatroom_id сломан"),
        };
        let pusher_url = resolve_pusher_url(channel_id).await;
        let room = format!("chatrooms.{chatroom_id}.v2");

        let (ws, _) = tokio_tungstenite::connect_async(pusher_url)
            .await
            .expect("Pusher connect");
        let (mut write, mut read) = ws.split();

        let mut established = false;
        let mut subscribed = false;
        let mut received = 0;
        let mut chat_events = 0;
        let deadline = tokio::time::sleep(std::time::Duration::from_secs(25));
        tokio::pin!(deadline);

        loop {
            tokio::select! {
                _ = &mut deadline => break,
                msg = read.next() => match msg {
                    Some(Ok(Message::Text(text))) => {
                        if let Ok(pm) = serde_json::from_str::<PusherMessage>(&text) {
                            match pm.event.as_str() {
                                "pusher:connection_established" => {
                                    established = true;
                                    let sub = serde_json::json!({
                                        "event": "pusher:subscribe",
                                        "data": { "channel": format!("chatrooms.{}.v2", chatroom_id) }
                                    });
                                    write.send(Message::Text(sub.to_string().into())).await.unwrap();
                                }
                                _ if confirms_subscription(&pm, &room) => subscribed = true,
                                "pusher:error" => println!("  pusher error"),
                                e if e.contains("ChatMessage") => {
                                    received += 1;
                                    let data_str = pm.data.as_str().map(|s| s.to_string())
                                        .unwrap_or_else(|| pm.data.to_string());
                                    if parse_kick_message(&data_str, &slug).is_some() {
                                        chat_events += 1;
                                    } else {
                                        println!("  ПАРСИНГ СЛОМАН");
                                    }
                                }
                                _ => {}
                            }
                        }
                    }
                    Some(Err(e)) => { println!("  ws error: {}", e); break; }
                    None => break,
                    _ => {}
                }
            }
        }

        println!(
            "kick pusher: established={established} subscribed={subscribed} received_msgs={received} parsed_msgs={chat_events}"
        );
        assert!(
            established,
            "Pusher connection_established не получен — app key протух?"
        );
        assert!(subscribed, "Подписка на chatroom не подтверждена");
        if received == 0 {
            println!("kick pusher: за время проверки сообщений не было, разбор не проверен");
        }
        assert_eq!(
            chat_events, received,
            "Kick: не все сообщения удалось разобрать"
        );
    }
}

/// Конвертирует дату (year, month, day) в количество дней с Unix epoch.
/// Алгоритм из Howard Hinnant's date algorithms.
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = (y - era * 400) as u64;
    let m = m as u64;
    let d = d as u64;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe as i64 - 719468
}
