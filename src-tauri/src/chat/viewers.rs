//! Счётчик зрителей — фоновый опрос Twitch Helix и Kick API.
//!
//! Для каждого подключённого канала запускается отдельная задача,
//! которая раз в 60 секунд запрашивает число зрителей и отправляет
//! во frontend событие `viewer-count` с payload `{ platform, viewers }`.
//!
//! - Twitch: Helix `Get Streams` при входе, публичный GQL без входа или при ошибке Helix.
//! - Kick: публичный API `/api/v2/channels/{slug}` (поле `livestream.viewer_count`).
//! - `viewers: null` — канал оффлайн или данные недоступны.
//! - Если настройка `show_viewer_count` выключена — API не опрашивается.

use log::{info, warn};
use serde_json::Value;
use tauri::{Emitter, Manager};

use super::auth::get_client_id;

/// Интервал опроса (секунды).
const POLL_INTERVAL_SECS: u64 = 60;

/// Payload события `viewer-count`.
#[derive(Debug, Clone, serde::Serialize)]
pub struct ViewerCountPayload {
    pub platform: String,
    /// Число зрителей; None — оффлайн или недоступно.
    pub viewers: Option<u64>,
}

/// Проверить, включён ли счётчик зрителей в настройках.
fn is_enabled(app_handle: &tauri::AppHandle) -> bool {
    app_handle
        .try_state::<crate::config::ConfigState>()
        .and_then(|cs| cs.settings.try_lock().ok().map(|s| s.show_viewer_count))
        .unwrap_or(true)
}

/// Отправить число зрителей во frontend и OBS overlay.
pub(crate) fn emit_viewers(app_handle: &tauri::AppHandle, platform: &str, viewers: Option<u64>) {
    let _ = app_handle.emit(
        "viewer-count",
        ViewerCountPayload {
            platform: platform.to_string(),
            viewers,
        },
    );
    // В overlay через SSE command-канал: viewers:<platform>:<число|null>
    if let Some(overlay) = app_handle.try_state::<crate::overlay::OverlayState>() {
        let value = viewers.map_or("null".to_string(), |v| v.to_string());
        overlay
            .command_tx
            .send(format!("viewers:{}:{}", platform, value));
    }
}

// ──────────────────────────────────────────────────────────
// Twitch
// ──────────────────────────────────────────────────────────

/// Отсутствие поля отличается от явного null (стрим завершён).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Audience {
    Live(u64),
    Offline,
    NoChannel,
}

/// Включаем в диагностику только категорию. Тело ответа и URL не выводим.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ViewerError {
    Network,
    Timeout,
    Http(u16),
    InvalidJson,
    Incomplete,
    GraphQl,
}

type ViewerResult = Result<Audience, ViewerError>;

async fn request_json(request: reqwest::RequestBuilder) -> Result<Value, ViewerError> {
    let response = request.send().await.map_err(classify_error)?;
    if !response.status().is_success() {
        return Err(ViewerError::Http(response.status().as_u16()));
    }
    response.json().await.map_err(classify_error)
}

fn classify_error(error: reqwest::Error) -> ViewerError {
    if error.is_timeout() {
        ViewerError::Timeout
    } else if error.is_decode() {
        ViewerError::InvalidJson
    } else {
        ViewerError::Network
    }
}

#[derive(Default)]
struct PollState {
    previous_failed: bool,
}

impl PollState {
    /// Пережидаем один сбой. При втором снимаем устаревшие цифры в обоих окнах.
    fn update(&mut self, result: ViewerResult, publish: impl FnOnce(Option<u64>)) {
        let failed_before = std::mem::replace(&mut self.previous_failed, result.is_err());
        match result {
            Ok(Audience::Live(count)) => publish(Some(count)),
            Ok(Audience::Offline | Audience::NoChannel) => publish(None),
            Err(_) if failed_before => publish(None),
            Err(_) => {}
        }
    }

    fn report(&mut self, app: &tauri::AppHandle, platform: &str, result: ViewerResult) {
        match result {
            Ok(Audience::Live(_)) => info!("Viewer poller ({platform}): live"),
            Ok(Audience::Offline) => info!("Viewer poller ({platform}): offline"),
            Ok(Audience::NoChannel) => info!("Viewer poller ({platform}): no channel"),
            Err(error) => warn!("Viewer poller ({platform}): {error:?}"),
        }
        self.update(result, |count| emit_viewers(app, platform, count));
    }
}

fn parse_helix(response: &Value) -> ViewerResult {
    let streams = response["data"].as_array().ok_or(ViewerError::Incomplete)?;
    match streams.first() {
        None => Ok(Audience::Offline),
        Some(stream) => stream["viewer_count"]
            .as_u64()
            .map(Audience::Live)
            .ok_or(ViewerError::Incomplete),
    }
}

fn helix_request(token: &str, channel: &str) -> reqwest::RequestBuilder {
    super::twitch_http_client()
        .get("https://api.twitch.tv/helix/streams")
        .query(&[("user_login", channel)])
        .bearer_auth(token)
        .header("Client-Id", get_client_id())
}

/// Офлайн в Helix — окончательный ответ. Только при ошибке пробуем второй источник.
async fn helix_or_guest(
    response: Result<Value, ViewerError>,
    guest: impl std::future::Future<Output = ViewerResult>,
) -> ViewerResult {
    match response.and_then(|data| parse_helix(&data)) {
        Ok(audience) => Ok(audience),
        Err(error) => {
            warn!("Viewer poller (Helix): {error:?}");
            guest.await
        }
    }
}

/// Публичный Client-ID сайта twitch.tv (используется самим сайтом и
/// аналогичными приложениями). Позволяет узнать число зрителей БЕЗ авторизации.
const TWITCH_GQL_CLIENT_ID: &str = "kimne78kx3ncx6brgo4mv6wki5h1ko";

// При проверке на Windows с системным TLS вместо счётчика приходил data: {}.
// rustls согласовал HTTP/2 и получил число. Helix и авторизацию не меняем.
fn gql_client() -> Result<reqwest::Client, ViewerError> {
    reqwest::Client::builder()
        .user_agent(concat!("Omnichat89/", env!("CARGO_PKG_VERSION")))
        .timeout(std::time::Duration::from_secs(15))
        .use_rustls_tls()
        .build()
        .map_err(classify_error)
}

fn parse_gql(response: &Value) -> ViewerResult {
    if let Some(errors) = response.get("errors") {
        if !errors.as_array().is_some_and(Vec::is_empty) {
            return Err(ViewerError::GraphQl);
        }
    }
    let user = response["data"]
        .get("user")
        .ok_or(ViewerError::Incomplete)?;
    if user.is_null() {
        return Ok(Audience::NoChannel);
    }
    match user.get("stream") {
        Some(Value::Null) => Ok(Audience::Offline),
        Some(stream) => stream["viewersCount"]
            .as_u64()
            .map(Audience::Live)
            .ok_or(ViewerError::Incomplete),
        None => Err(ViewerError::Incomplete),
    }
}

async fn fetch_twitch_viewers_gql(client: &reqwest::Client, channel: &str) -> ViewerResult {
    let body = serde_json::json!({
        "query": "query($login: String!) { user(login: $login) { stream { viewersCount } } }",
        "variables": { "login": channel }
    });

    let request = client
        .post("https://gql.twitch.tv/gql")
        .header("Client-Id", TWITCH_GQL_CLIENT_ID)
        .json(&body);
    parse_gql(&request_json(request).await?)
}

/// Запустить фоновый опрос зрителей Twitch.
///
/// С OAuth-токеном — официальный Helix API; без токена (или при ошибке
/// Helix) — внутренний GQL API без авторизации. Токен читается из
/// TwitchAuth на каждом тике — подхватывает login/logout на лету.
pub fn spawn_twitch_poller(
    app_handle: tauri::AppHandle,
    channel: String,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        info!("Viewer poller (Twitch) запущен");
        let mut state = PollState::default();
        let gql = gql_client().unwrap_or_else(|error| {
            warn!("Viewer poller (Twitch): {error:?}");
            super::twitch_http_client().clone()
        });
        loop {
            if is_enabled(&app_handle) {
                let token = {
                    let auth: tauri::State<super::auth::TwitchAuth> = app_handle.state();
                    let t = auth.access_token.lock().await.clone();
                    t
                };

                let guest = fetch_twitch_viewers_gql(&gql, &channel);
                let result = match token {
                    Some(token) => {
                        let response = request_json(helix_request(&token, &channel)).await;
                        helix_or_guest(response, guest).await
                    }
                    None => guest.await,
                };

                state.report(&app_handle, "twitch", result);
            }
            tokio::time::sleep(std::time::Duration::from_secs(POLL_INTERVAL_SECS)).await;
        }
    })
}

// ──────────────────────────────────────────────────────────
// Kick
// ──────────────────────────────────────────────────────────

fn parse_kick(response: &Value) -> ViewerResult {
    match response.get("livestream") {
        Some(Value::Null) => Ok(Audience::Offline),
        Some(stream) => stream["viewer_count"]
            .as_u64()
            .or_else(|| stream["viewers"].as_u64())
            .map(Audience::Live)
            .ok_or(ViewerError::Incomplete),
        None => Err(ViewerError::Incomplete),
    }
}

/// Запросить число зрителей Kick канала.
async fn fetch_kick_viewers(client: &reqwest::Client, slug: &str) -> ViewerResult {
    let url = format!("https://kick.com/api/v2/channels/{}", slug);
    let request = client
        .get(&url)
        .header("Accept", "application/json")
        .header("Referer", "https://kick.com/");
    match request_json(request).await {
        Err(ViewerError::Http(404)) => Ok(Audience::NoChannel),
        other => parse_kick(&other?),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn twitch_gql_distinguishes_zero_offline_missing_channel_and_incomplete_data() {
        let gql = |user: Value| parse_gql(&json!({"data":{"user": user}}));
        assert_eq!(
            gql(json!({"stream":{"viewersCount":0}})),
            Ok(Audience::Live(0))
        );
        assert_eq!(
            gql(json!({"stream":{"viewersCount":42}})),
            Ok(Audience::Live(42))
        );
        assert_eq!(gql(json!({"stream":null})), Ok(Audience::Offline));
        assert_eq!(gql(Value::Null), Ok(Audience::NoChannel));
        for value in [json!({}), json!({"data":{}}), json!({"data":null})] {
            assert_eq!(parse_gql(&value), Err(ViewerError::Incomplete));
        }
        for user in [
            json!({}),
            json!({"stream":{}}),
            json!({"stream":{"viewersCount":-1}}),
        ] {
            assert_eq!(gql(user), Err(ViewerError::Incomplete));
        }
        let partial = json!({"data":{"user":null},"errors":[{"message":"temporary"}]});
        assert_eq!(parse_gql(&partial), Err(ViewerError::GraphQl));
    }

    #[test]
    fn helix_requires_an_array_and_a_valid_viewer_count() {
        for count in [0, 123] {
            let data = json!({"data":[{"viewer_count":count}]});
            assert_eq!(parse_helix(&data), Ok(Audience::Live(count)));
        }
        assert_eq!(parse_helix(&json!({"data":[]})), Ok(Audience::Offline));
        for value in [
            json!({}),
            json!({"data":[{}]}),
            json!({"data":[{"viewer_count":null}]}),
        ] {
            assert_eq!(parse_helix(&value), Err(ViewerError::Incomplete));
        }
    }

    #[test]
    fn kick_accepts_both_counts_and_requires_explicit_offline() {
        assert_eq!(
            parse_kick(&json!({"livestream":{"viewer_count":0}})),
            Ok(Audience::Live(0))
        );
        assert_eq!(
            parse_kick(&json!({"livestream":{"viewers":12}})),
            Ok(Audience::Live(12))
        );
        assert_eq!(
            parse_kick(&json!({"livestream":null})),
            Ok(Audience::Offline)
        );
        for value in [json!({}), json!({"livestream":{}})] {
            assert_eq!(parse_kick(&value), Err(ViewerError::Incomplete));
        }
    }

    #[tokio::test]
    async fn helix_uses_selected_channel_and_falls_back_only_on_failure() {
        let request = helix_request("fixture", "example").build().unwrap();
        assert_eq!(
            request.url().as_str(),
            "https://api.twitch.tv/helix/streams?user_login=example"
        );
        assert_eq!(request.headers()["authorization"], "Bearer fixture");
        assert!(request.headers().contains_key("client-id"));

        for data in [json!({"data":[]}), json!({"data":[{"viewer_count":0}]})] {
            let expected = parse_helix(&data);
            assert_eq!(
                helix_or_guest(Ok(data), async { panic!("unexpected fallback") }).await,
                expected
            );
        }
        for bad in [
            Err(ViewerError::Timeout),
            Err(ViewerError::Http(401)),
            Ok(json!({})),
        ] {
            let result = helix_or_guest(bad, async { Ok(Audience::Live(8)) }).await;
            assert_eq!(result, Ok(Audience::Live(8)));
        }
    }

    #[test]
    fn hide_on_two_consecutive_failures_or_immediate_offline_and_restore() {
        let mut state = PollState::default();
        let mut published = Vec::new();
        for result in [
            Ok(Audience::Live(3)),
            Err(ViewerError::Timeout),
            Ok(Audience::Live(4)),
            Err(ViewerError::Incomplete),
            Err(ViewerError::Http(503)),
            Ok(Audience::Live(0)),
            Ok(Audience::Offline),
            Err(ViewerError::Network),
            Ok(Audience::Live(1)),
            Ok(Audience::NoChannel),
            Ok(Audience::Live(2)),
        ] {
            state.update(result, |value| published.push(value));
        }
        assert_eq!(
            published,
            [
                Some(3),
                Some(4),
                None,
                Some(0),
                None,
                Some(1),
                None,
                Some(2)
            ]
        );
    }

    /// Ручная сетевая проверка Kick API:
    /// `cargo test probe_kick_viewers -- --ignored --nocapture`
    #[tokio::test]
    #[ignore]
    async fn probe_kick_viewers() {
        let client = reqwest::Client::builder()
            .user_agent(crate::chat::kick::BROWSER_USER_AGENT)
            .timeout(std::time::Duration::from_secs(15))
            .cookie_store(true)
            .use_rustls_tls()
            .build()
            .unwrap();
        let _ = client.get("https://kick.com/").send().await;
        let extra = std::env::var("PROBE_KICK").unwrap_or_default();
        let mut slugs = vec!["xqc", "classybeef", "garydavid"];
        if !extra.is_empty() && !slugs.contains(&extra.as_str()) {
            slugs.push(&extra);
        }
        let mut answered = false;
        for slug in slugs {
            let res = fetch_kick_viewers(&client, slug).await;
            println!("{}: {:?}", slug, res);
            answered |= matches!(res, Ok(Audience::Offline | Audience::Live(_)));
        }
        assert!(answered, "Kick: ни один канал не вернул статус трансляции");
    }

    /// Ручная сетевая проверка Twitch GQL (анонимный счётчик):
    /// `cargo test probe_twitch_gql -- --ignored --nocapture`
    #[tokio::test]
    #[ignore]
    async fn probe_twitch_gql() {
        let client = gql_client().unwrap();
        let channel = std::env::var("PROBE_CHANNEL").unwrap_or_else(|_| "eslcs".into());
        let alternatives = ["eslcs", "monstercat", "riotgames", "buster"];
        for login in std::iter::once(channel.as_str())
            .chain(alternatives.into_iter().filter(|&login| login != channel))
        {
            let res = fetch_twitch_viewers_gql(&client, login).await;
            println!("{}: {:?}", login, res);
            if matches!(res, Ok(Audience::Live(_))) {
                return;
            }
        }
        panic!("Twitch: не получено число зрителей активной трансляции");
    }
}

/// Запустить фоновый опрос зрителей Kick.
pub fn spawn_kick_poller(
    app_handle: tauri::AppHandle,
    slug: String,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        info!("Viewer poller (Kick) запущен");

        // Клиент с cookie jar (обход Cloudflare, как в fetch_chatroom_id)
        let client = match reqwest::Client::builder()
            .user_agent(super::kick::BROWSER_USER_AGENT)
            .timeout(std::time::Duration::from_secs(15))
            .cookie_store(true)
            .use_rustls_tls()
            .build()
        {
            Ok(c) => c,
            Err(e) => {
                warn!("Viewer poller (Kick): {:?}", classify_error(e));
                emit_viewers(&app_handle, "kick", None);
                return;
            }
        };

        // Одноразовый визит на kick.com для получения Cloudflare cookies
        let _ = client.get("https://kick.com/").send().await;

        let mut state = PollState::default();
        loop {
            if is_enabled(&app_handle) {
                let result = fetch_kick_viewers(&client, &slug).await;
                state.report(&app_handle, "kick", result);
            }
            tokio::time::sleep(std::time::Duration::from_secs(POLL_INTERVAL_SECS)).await;
        }
    })
}
