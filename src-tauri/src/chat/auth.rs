//! Twitch OAuth авторизация через Implicit Grant.
//!
//! Поток:
//! 1. Запускаем локальный HTTP-сервер на localhost:9284
//! 2. Открываем браузер для авторизации Twitch
//! 3. Twitch редиректит на localhost с токеном в URL fragment
//! 4. Callback HTML извлекает токен и отправляет POST обратно
//! 5. Валидируем токен через Twitch API
//! 6. Emit'им событие `twitch-auth-success` во frontend

use log::{error, info, warn};
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::Mutex;

/// Client ID приложения Omnichat (зарегистрировано на dev.twitch.tv).
/// Это публичный идентификатор — безопасно хранить в коде.
/// Пользователь может переопределить через переменную окружения OMNICHAT_CLIENT_ID.
pub const TWITCH_CLIENT_ID: &str = "8zf4k66b2d9ruarkxgzc28itka20xo";

const OAUTH_PORT: u16 = 9284;
const REDIRECT_URI: &str = "http://localhost:9284/callback";

/// Информация о пользователе после авторизации.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TwitchUserInfo {
    pub login: String,
    pub display_name: String,
    pub user_id: String,
}

/// Результаты проверки входа. На клиент уходят только категории.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ValidationError {
    Unauthorized,
    Unavailable,
    Cancelled,
}

/// Состояние авторизации Twitch (хранится в Tauri State).
pub struct TwitchAuth {
    pub access_token: Arc<Mutex<Option<String>>>,
    pub user_info: Arc<Mutex<Option<TwitchUserInfo>>>,
    /// Вход и выход меняют номер попытки. Сетевой ответ от старой попытки
    /// не должен восстанавливать пользователя или удалять новый вход.
    pub revision: Mutex<u64>,
    /// Путь к файлу токена (инициализируется в setup).
    pub token_path: Arc<Mutex<Option<std::path::PathBuf>>>,
}

impl Default for TwitchAuth {
    fn default() -> Self {
        Self {
            access_token: Arc::new(Mutex::new(None)),
            user_info: Arc::new(Mutex::new(None)),
            revision: Mutex::new(0),
            token_path: Arc::new(Mutex::new(None)),
        }
    }
}

impl TwitchAuth {
    /// Сериализуем только запись результата и смену входа. На время HTTP
    /// запроса блокировки нет, поэтому выход не ждёт ответа Twitch.
    pub async fn current_attempt(
        &self,
        revision: u64,
    ) -> Result<tokio::sync::MutexGuard<'_, u64>, ValidationError> {
        let current = self.revision.lock().await;
        if *current == revision {
            Ok(current)
        } else {
            Err(ValidationError::Cancelled)
        }
    }

    pub async fn clear_login(&self) -> Option<String> {
        let token = self.access_token.lock().await.take();
        *self.user_info.lock().await = None;
        if let Some(path) = self.token_path.lock().await.as_ref() {
            delete_token_file(path);
        }
        token
    }
}

const KEYRING_SERVICE: &str = "omnichat89";
const KEYRING_USER: &str = "twitch_token";

/// Сохранить токен в системное хранилище (Windows Credential Manager).
/// Также удаляет старый plaintext файл auth.dat если он существует (миграция).
pub fn save_token_to_file(path: &std::path::Path, token: &str) -> Result<(), String> {
    // Сохраняем в keyring (основное хранилище)
    match keyring::Entry::new(KEYRING_SERVICE, KEYRING_USER) {
        Ok(entry) => {
            entry.set_password(token)
                .map_err(|e| format!("Ошибка сохранения токена в keyring: {}", e))?;
        }
        Err(e) => {
            warn!("Keyring недоступен ({}), fallback на файл", e);
            // Fallback: сохраняем в файл если keyring недоступен
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent)
                    .map_err(|e| format!("Ошибка создания директории: {}", e))?;
            }
            std::fs::write(path, token)
                .map_err(|e| format!("Ошибка сохранения токена: {}", e))?;
            return Ok(());
        }
    }

    // Удаляем старый plaintext файл если существует (миграция)
    if path.exists() {
        let _ = std::fs::remove_file(path);
        info!("Старый auth.dat удалён после миграции в keyring");
    }

    Ok(())
}

/// Загрузить токен: сначала из keyring, затем fallback на файл (миграция).
/// При загрузке из файла автоматически мигрирует в keyring.
pub fn load_token_from_file(path: &std::path::Path) -> Result<Option<String>, ValidationError> {
    // 1. Пробуем keyring
    let unavailable = match keyring::Entry::new(KEYRING_SERVICE, KEYRING_USER)
        .and_then(|entry| entry.get_password())
    {
        Ok(token) if !token.is_empty() => return Ok(Some(token)),
        Ok(_) | Err(keyring::Error::NoEntry) => false,
        Err(_) => true,
    };

    // 2. Fallback: читаем из файла (старая версия или keyring недоступен)
    let token = match std::fs::read_to_string(path) {
        Ok(token) if !token.is_empty() => token,
        Ok(_) if !unavailable => return Ok(None),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound && !unavailable => return Ok(None),
        _ => return Err(ValidationError::Unavailable),
    };

    // 3. Мигрируем в keyring и удаляем файл
    if let Ok(entry) = keyring::Entry::new(KEYRING_SERVICE, KEYRING_USER) {
        if entry.set_password(&token).is_ok() {
            let _ = std::fs::remove_file(path);
            info!("Токен мигрирован из auth.dat в keyring");
        }
    }

    Ok(Some(token))
}

/// Удалить токен из keyring и файла.
pub fn delete_token_file(path: &std::path::Path) {
    // Удаляем из keyring
    if let Ok(entry) = keyring::Entry::new(KEYRING_SERVICE, KEYRING_USER) {
        let _ = entry.delete_credential();
    }
    // Удаляем файл (на случай если остался)
    let _ = std::fs::remove_file(path);
}

/// HTML страница для callback — извлекает токен и state из URL fragment.
const CALLBACK_HTML: &str = r#"<!DOCTYPE html>
<html>
<head><title>Omnichat89 — Авторизация</title></head>
<body style="background:#1a1a2e;color:#e0e0e0;font-family:sans-serif;display:flex;justify-content:center;align-items:center;height:100vh;margin:0;">
<div style="text-align:center;">
<h2>Авторизация...</h2>
<p id="status">Обработка токена...</p>
</div>
<script>
const hash = window.location.hash.substring(1);
const params = new URLSearchParams(hash);
const token = params.get('access_token');
const state = params.get('state') || '';
if (token) {
  fetch('/token?access_token=' + encodeURIComponent(token) + '&state=' + encodeURIComponent(state), { method: 'POST' })
    .then(() => {
      document.getElementById('status').textContent = 'Готово! Можете закрыть эту вкладку.';
    })
    .catch(() => {
      document.getElementById('status').textContent = 'Ошибка при отправке токена.';
    });
} else {
  document.getElementById('status').textContent = 'Токен не найден. Попробуйте снова.';
}
</script>
</body>
</html>"#;

/// Получить Client ID (из env или встроенный).
pub fn get_client_id() -> String {
    std::env::var("OMNICHAT_CLIENT_ID").unwrap_or_else(|_| TWITCH_CLIENT_ID.to_string())
}

/// Запускает OAuth flow: открывает браузер и ждёт callback с токеном.
/// Возвращает access_token при успехе.
/// `expected_state` — CSRF state для проверки callback.
pub async fn start_oauth_flow(expected_state: &str) -> Result<String, String> {
    let client_id = get_client_id();

    if client_id == "YOUR_CLIENT_ID_HERE" {
        return Err(
            "Client ID не настроен. Установите OMNICHAT_CLIENT_ID или замените TWITCH_CLIENT_ID в auth.rs"
                .to_string(),
        );
    }

    // Запускаем TCP listener
    let listener = TcpListener::bind(format!("127.0.0.1:{}", OAUTH_PORT))
        .await
        .map_err(|e| format!("Не удалось запустить OAuth сервер: {}", e))?;

    info!("OAuth сервер запущен на порту {}", OAUTH_PORT);

    // Формируем URL авторизации с state параметром (CSRF защита)
    let auth_url = format!(
        "https://id.twitch.tv/oauth2/authorize?client_id={}&redirect_uri={}&response_type=token&scope=chat:read&state={}",
        client_id,
        urlencoding::encode(REDIRECT_URI),
        urlencoding::encode(expected_state),
    );

    // Открываем браузер
    info!("Открываем браузер для авторизации Twitch");
    if let Err(e) = tauri_plugin_opener::open_url(&auth_url, None::<&str>) {
        error!("Не удалось открыть браузер: {}", e);
        return Err(format!("Не удалось открыть браузер: {}", e));
    }

    // Ждём callback (макс. 120 секунд)
    let token = tokio::time::timeout(
        std::time::Duration::from_secs(120),
        wait_for_token(&listener, expected_state),
    )
    .await
    .map_err(|_| "Таймаут авторизации (120 секунд)".to_string())?
    .map_err(|e| format!("Ошибка OAuth callback: {}", e))?;

    info!("OAuth токен получен");
    Ok(token)
}

/// Ожидает запросы на localhost и извлекает токен из POST /token.
/// Проверяет `state` параметр для защиты от CSRF.
async fn wait_for_token(listener: &TcpListener, expected_state: &str) -> Result<String, String> {
    loop {
        let (mut stream, _) = listener
            .accept()
            .await
            .map_err(|e| format!("Accept error: {}", e))?;

        // Увеличенный буфер для длинных заголовков браузера
        let mut buf = vec![0u8; 16384];
        let mut total = 0;

        // Читаем до получения полного HTTP-запроса (ищем \r\n\r\n)
        loop {
            let n = stream
                .read(&mut buf[total..])
                .await
                .map_err(|e| format!("Read error: {}", e))?;
            if n == 0 {
                break;
            }
            total += n;
            if buf[..total].windows(4).any(|w| w == b"\r\n\r\n") || total >= buf.len() {
                break;
            }
        }

        let request = String::from_utf8_lossy(&buf[..total]);

        // Определяем тип запроса
        if request.starts_with("GET /callback") {
            // Callback от Twitch — отдаём HTML который прочитает fragment
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                CALLBACK_HTML.len(),
                CALLBACK_HTML
            );
            let _ = stream.write_all(response.as_bytes()).await;
            let _ = stream.flush().await;
        } else if request.starts_with("POST /token") {
            // Callback JS отправляет токен и state как query parameters
            let token = extract_query_param(&request, "access_token");
            let state = extract_query_param(&request, "state").unwrap_or_default();

            // Проверяем CSRF state
            let state_valid = state == expected_state;

            let response_body = if token.is_some() && state_valid { "OK" } else { "ERROR" };
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                response_body.len(),
                response_body
            );
            let _ = stream.write_all(response.as_bytes()).await;
            let _ = stream.flush().await;

            if !state_valid {
                warn!("OAuth state mismatch (CSRF проверка не пройдена)");
                continue;
            }

            if let Some(token) = token {
                return Ok(token);
            }
        } else {
            // Любой другой запрос — 404
            let response = "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
            let _ = stream.write_all(response.as_bytes()).await;
            let _ = stream.flush().await;
        }
    }
}

/// Извлекает параметр из query string HTTP запроса.
fn extract_query_param(request: &str, param: &str) -> Option<String> {
    // Формат: "POST /token?access_token=xxx HTTP/1.1\r\n..."
    let first_line = request.lines().next()?;
    let path = first_line.split_whitespace().nth(1)?;
    let query = path.split('?').nth(1)?;

    for pair in query.split('&') {
        let mut kv = pair.splitn(2, '=');
        if kv.next()? == param {
            return kv.next().map(|v| urldecoded(v));
        }
    }
    None
}

#[derive(Debug, Deserialize)]
struct ValidateResponse {
    login: String,
    user_id: String,
}

fn parse_validation(
    status: reqwest::StatusCode,
    body: &[u8],
) -> Result<ValidateResponse, ValidationError> {
    // Удалять вход можно только по явному отказу /validate. Ответы прокси,
    // ограничения частоты запросов и неисправности сервиса считаем временными.
    if status == reqwest::StatusCode::UNAUTHORIZED {
        if let Ok(error) = serde_json::from_slice::<serde_json::Value>(body) {
            if error["status"] == 401 && error["message"].is_string() {
                return Err(ValidationError::Unauthorized);
            }
        }
    }
    if !status.is_success() {
        return Err(ValidationError::Unavailable);
    }
    let data: ValidateResponse =
        serde_json::from_slice(body).map_err(|_| ValidationError::Unavailable)?;
    if data.login.trim().is_empty() || data.user_id.trim().is_empty() {
        return Err(ValidationError::Unavailable);
    }
    Ok(data)
}

/// Валидирует токен через Twitch API и возвращает информацию о пользователе.
pub async fn validate_token(token: &str) -> Result<TwitchUserInfo, ValidationError> {
    let client = super::twitch_http_client();
    let resp = client
        .get("https://id.twitch.tv/oauth2/validate")
        .header("Authorization", format!("OAuth {}", token))
        .send()
        .await
        .map_err(|_| ValidationError::Unavailable)?;
    let status = resp.status();
    let body = resp
        .bytes()
        .await
        .map_err(|_| ValidationError::Unavailable)?;
    let data = parse_validation(status, &body)?;

    // Получаем display_name через Users API
    let display_name = get_display_name(&client, token, &data.login)
        .await
        .unwrap_or_else(|_| data.login.clone());

    Ok(TwitchUserInfo {
        login: data.login,
        display_name,
        user_id: data.user_id,
    })
}

/// Получает display_name пользователя через Twitch Helix API.
async fn get_display_name(
    client: &reqwest::Client,
    token: &str,
    login: &str,
) -> Result<String, String> {
    #[derive(Deserialize)]
    struct UserData {
        display_name: String,
    }
    #[derive(Deserialize)]
    struct UsersResponse {
        data: Vec<UserData>,
    }

    let resp = client
        .get("https://api.twitch.tv/helix/users")
        .query(&[("login", login)])
        .header("Authorization", format!("Bearer {}", token))
        .header("Client-Id", get_client_id())
        .send()
        .await
        .map_err(|e| format!("Ошибка получения пользователя: {}", e))?;

    let users: UsersResponse = resp
        .json()
        .await
        .map_err(|e| format!("Ошибка парсинга: {}", e))?;

    users
        .data
        .first()
        .map(|u| u.display_name.clone())
        .ok_or_else(|| "Пользователь не найден".to_string())
}

/// Отзывает (revoke) OAuth токен.
pub async fn revoke_token(token: &str) -> Result<(), String> {
    let client_id = get_client_id();
    let client = super::twitch_http_client();

    client
        .post("https://id.twitch.tv/oauth2/revoke")
        .form(&[("client_id", &client_id), ("token", &token.to_string())])
        .send()
        .await
        .map_err(|e| format!("Ошибка отзыва токена: {}", e))?;

    Ok(())
}

/// URL decode через urlencoding crate.
fn urldecoded(s: &str) -> String {
    urlencoding::decode(s).unwrap_or_else(|_| std::borrow::Cow::Borrowed(s)).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use reqwest::StatusCode;

    #[test]
    fn validation_accepts_profile_and_only_explicit_twitch_rejection() {
        let user =
            parse_validation(StatusCode::OK, br#"{"login":"tester","user_id":"1"}"#).unwrap();
        assert_eq!(user.login, "tester");
        let denied = br#"{"status":401,"message":"invalid access token"}"#;
        assert_eq!(
            parse_validation(StatusCode::UNAUTHORIZED, denied).unwrap_err(),
            ValidationError::Unauthorized,
        );
        for status in [
            StatusCode::TOO_MANY_REQUESTS,
            StatusCode::FORBIDDEN,
            StatusCode::SERVICE_UNAVAILABLE,
            StatusCode::OK,
        ] {
            assert_eq!(
                parse_validation(status, denied).unwrap_err(),
                ValidationError::Unavailable,
            );
        }
    }

    #[test]
    fn unexpected_validation_response_keeps_login() {
        for body in [
            "<html>proxy</html>",
            "{}",
            r#"{"login":"","user_id":"1"}"#,
            r#"{"status":401}"#,
        ] {
            for status in [StatusCode::OK, StatusCode::UNAUTHORIZED] {
                assert_eq!(
                    parse_validation(status, body.as_bytes()).unwrap_err(),
                    ValidationError::Unavailable,
                );
            }
        }
    }

    #[tokio::test]
    async fn stale_check_cannot_change_login_after_logout() {
        let auth = TwitchAuth::default();
        let attempt = *auth.revision.lock().await;
        assert!(auth.current_attempt(attempt).await.is_ok());
        *auth.revision.lock().await += 1;
        assert_eq!(
            auth.current_attempt(attempt).await.unwrap_err(),
            ValidationError::Cancelled,
        );
    }
}
