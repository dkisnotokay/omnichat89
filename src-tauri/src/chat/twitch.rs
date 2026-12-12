//! Twitch IRC WebSocket клиент.
//!
//! Подключается анонимно (justinfan) к Twitch IRC через WebSocket.
//! Не требует авторизации для чтения сообщений чата.
//!
//! Протокол: IRC over WebSocket (wss://irc-ws.chat.twitch.tv:443)
//! Документация: https://dev.twitch.tv/docs/irc/

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use futures_util::StreamExt;
use log::{error, info, warn};
use tauri::Emitter;
use tokio::sync::Mutex;
use tokio_tungstenite::connect_async;
use tokio_tungstenite::tungstenite::Message;

use super::message::{Badge, ChatMessage, EmoteRef, Moderation, Platform};
use super::{send_frame, Heartbeat};
use tauri::Manager;

/// URL Twitch IRC WebSocket сервера.
const TWITCH_IRC_URL: &str = "wss://irc-ws.chat.twitch.tv:443";

/// Состояние подключения к Twitch IRC.
/// Хранится в Tauri State для управления из команд.
pub struct TwitchState {
    /// Флаг для остановки цикла чтения сообщений (AtomicBool — без lock contention)
    pub should_stop: Arc<AtomicBool>,
    /// Текущий канал (None если не подключен)
    pub current_channel: Arc<Mutex<Option<String>>>,
    /// Handle фоновой задачи для принудительной остановки
    pub task_handle: Arc<Mutex<Option<tokio::task::JoinHandle<()>>>>,
    /// Handle задачи опроса числа зрителей
    pub viewer_task: Arc<Mutex<Option<tokio::task::JoinHandle<()>>>>,
}

impl Default for TwitchState {
    fn default() -> Self {
        Self {
            should_stop: Arc::new(AtomicBool::new(false)),
            current_channel: Arc::new(Mutex::new(None)),
            task_handle: Arc::new(Mutex::new(None)),
            viewer_task: Arc::new(Mutex::new(None)),
        }
    }
}

// Валидация каналов удалена — проверка через ROOMSTATE при подключении к IRC.
// GQL API с публичным Client-ID ненадёжен.

/// Подключается к каналу Twitch и начинает слушать сообщения.
///
/// Отправляет каждое сообщение чата во frontend через Tauri event `chat-message`.
/// Автоматически отвечает на PING от сервера (keepalive).
///
/// # Аргументы
/// * `channel` — имя канала Twitch (без #)
/// * `app_handle` — хэндл Tauri для отправки событий
/// * `should_stop` — флаг для остановки
/// * `auth_token` — OAuth токен (None для анонимного подключения)
/// * `user_login` — логин пользователя (нужен при авторизованном подключении)
pub async fn connect_and_listen(
    channel: String,
    app_handle: tauri::AppHandle,
    should_stop: Arc<AtomicBool>,
    auth_token: Option<String>,
    user_login: Option<String>,
) {
    // Сбрасываем флаг остановки
    should_stop.store(false, Ordering::Relaxed);

    let channel_lower = channel.to_lowercase();

    // Валидация имени канала: только a-z, 0-9, _ (до 25 символов)
    if channel_lower.is_empty()
        || channel_lower.len() > 25
        || !channel_lower
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_')
    {
        error!("Невалидное имя канала Twitch");
        let _ = app_handle.emit(
            "chat-error",
            format!("Невалидное имя канала: '{}'", channel_lower),
        );
        return;
    }

    info!("Подключение к Twitch IRC");
    let ws_stream =
        match tokio::time::timeout(Duration::from_secs(15), connect_async(TWITCH_IRC_URL)).await {
            Ok(Ok((stream, _))) => stream,
            Ok(Err(_)) => {
                error!("Ошибка подключения к Twitch IRC");
                let _ = app_handle.emit("chat-error", "Ошибка подключения к Twitch IRC");
                return;
            }
            Err(_) => {
                warn!("Таймаут подключения к Twitch IRC");
                let _ = app_handle.emit("chat-error", "Таймаут подключения к Twitch IRC");
                return;
            }
        };
    let (mut write, mut read) = ws_stream.split();

    let mut commands = vec!["CAP REQ :twitch.tv/tags twitch.tv/commands\r\n".to_string()];
    if let (Some(token), Some(login)) = (&auth_token, &user_login) {
        commands.push(format!("PASS oauth:{token}\r\n"));
        commands.push(format!("NICK {login}\r\n"));
    } else {
        commands.push("NICK justinfan12345\r\n".to_string());
    }
    commands.push(format!("JOIN #{channel_lower}\r\n"));
    for command in commands {
        if !send_frame(&mut write, Message::Text(command.into())).await {
            warn!("Twitch IRC: обрыв при отправке команд подключения");
            let _ = app_handle.emit("chat-error", "Не удалось подключиться к чату Twitch");
            return;
        }
    }

    // Сеть может оборваться ещё до ROOMSTATE. Таймаут не доказывает отсутствие канала.
    let roomstate_timeout = tokio::time::sleep(Duration::from_secs(10));
    tokio::pin!(roomstate_timeout);
    let mut connected = false;
    // Twitch присылает PING примерно раз в пять минут. После шести минут
    // полной тишины дополнительно проверяем транспорт перед переподключением.
    let mut heartbeat = Heartbeat::new(Duration::from_secs(360));

    'listen: loop {
        if should_stop.load(Ordering::Relaxed) {
            break;
        }

        tokio::select! {
            _ = &mut roomstate_timeout, if !connected => {
                warn!("Twitch IRC: таймаут ожидания ROOMSTATE");
                let _ = app_handle.emit("chat-error", "Twitch не подтвердил подключение к каналу");
                return;
            }
            msg = read.next() => {
                heartbeat.received();
                match msg {
                    Some(Ok(Message::Text(text))) => {
                        for line in text.lines() {
                            // Один кадр может содержать ROOMSTATE и первые сообщения чата.
                            let (command, args) = irc_command(line);
                            match command {
                                "PING" => {
                                    let pong = Message::Text("PONG :tmi.twitch.tv\r\n".into());
                                    if !send_frame(&mut write, pong).await {
                                        warn!("Twitch IRC: обрыв при отправке PONG");
                                        break 'listen;
                                    }
                                }
                                "RECONNECT" => {
                                    warn!("Twitch IRC запросил переподключение");
                                    break 'listen;
                                }
                                "ROOMSTATE" if !connected && args.trim_start_matches('#').eq_ignore_ascii_case(&channel_lower) => {
                                    connected = true;
                                    let _ = app_handle.emit("chat-connected", &channel_lower);
                                }
                                _ if !connected => {}
                                "PRIVMSG" => {
                                    if let Some(msg) = parse_privmsg(line, &channel_lower) {
                                        dispatch_chat_message(&app_handle, &msg).await;
                                    }
                                }
                                "USERNOTICE" => {
                                    let lang = get_language(&app_handle);
                                    if let Some(msg) = parse_usernotice(line, &channel_lower, &lang) {
                                        dispatch_chat_message(&app_handle, &msg).await;
                                    }
                                }
                                "CLEARCHAT" | "CLEARMSG" => {
                                    if let Some(action) = parse_moderation(line, &channel_lower) {
                                        action.apply(&app_handle, "twitch", &channel_lower);
                                    }
                                }
                                _ => {}
                            }
                        }
                    }
                    Some(Ok(Message::Close(_))) | Some(Err(_)) | None => {
                        warn!("Обрыв соединения Twitch IRC");
                        break;
                    }
                    _ => {}
                }
            }
            _ = tokio::time::sleep(Duration::from_secs(1)) => {
                if !heartbeat.alive(&mut write).await {
                    warn!("Twitch IRC: таймаут ответа на WebSocket Ping");
                    break;
                }
            }
        }
    }

    if connected || should_stop.load(Ordering::Relaxed) {
        let _ = app_handle.emit("chat-disconnected", &channel_lower);
    } else {
        let _ = app_handle.emit("chat-error", "Соединение с Twitch прервано");
    }
}

/// Команда идёт после необязательных тегов и префикса. Её имя также
/// может встретиться в тексте сообщения или в тегах, например у CLEARMSG.
fn irc_command(raw: &str) -> (&str, &str) {
    let mut rest = raw;
    for marker in ['@', ':'] {
        if rest.starts_with(marker) {
            rest = rest
                .split_once(' ')
                .map_or("", |(_, tail)| tail.trim_start());
        }
    }
    rest.split_once(' ')
        .map_or((rest, ""), |(cmd, args)| (cmd, args.trim()))
}

/// Парсит IRC PRIVMSG в структуру `ChatMessage`.
///
/// Формат IRC сообщения с тегами:
/// `@badge-info=...;badges=...;color=#FF0000;display-name=User;emotes=...;id=...
///  :user!user@user.tmi.twitch.tv PRIVMSG #channel :message text`
///
/// # Аргументы
/// * `raw` — сырая IRC строка
/// * `channel` — имя канала (для заполнения поля channel)
fn parse_privmsg(raw: &str, channel: &str) -> Option<ChatMessage> {
    // Разделяем теги и основное сообщение
    // Формат: @tags :prefix PRIVMSG #channel :message
    let (tags_str, rest) = if raw.starts_with('@') {
        let space_idx = raw.find(' ')?;
        (&raw[1..space_idx], &raw[space_idx + 1..])
    } else {
        ("", raw)
    };

    // Находим PRIVMSG
    let privmsg_idx = rest.find("PRIVMSG")?;

    // Извлекаем username из prefix (:username!username@username.tmi.twitch.tv)
    let prefix = &rest[..privmsg_idx].trim();
    let username = if prefix.starts_with(':') {
        prefix[1..].split('!').next().unwrap_or("unknown")
    } else {
        "unknown"
    };

    // Извлекаем текст сообщения (после второго ':')
    let after_privmsg = &rest[privmsg_idx..];
    let msg_start = after_privmsg.find(':').map(|i| i + 1)?;
    let raw_message = after_privmsg[msg_start..].trim_end().to_string();

    // Обработка /me (ACTION): IRC отправляет как \x01ACTION текст\x01
    let (message, is_action) =
        if raw_message.starts_with("\x01ACTION ") && raw_message.ends_with('\x01') {
            let text = raw_message[8..raw_message.len() - 1].to_string();
            (text, true)
        } else {
            (raw_message, false)
        };

    // Парсим теги IRC
    let tags = parse_tags(tags_str);

    // Извлекаем display-name
    let display_name = tags
        .iter()
        .find(|(k, _)| *k == "display-name")
        .map(|(_, v)| v.to_string())
        .unwrap_or_else(|| username.to_string());

    // Извлекаем цвет ника
    let color = tags.iter().find(|(k, _)| *k == "color").and_then(|(_, v)| {
        if v.is_empty() {
            None
        } else {
            Some(v.to_string())
        }
    });

    // Извлекаем бейджи
    let badges = parse_badges(&tags);

    // Эмоуты + GIF (тег `gifs`) в одном списке, отсортированном по позиции
    let mut emotes = parse_emotes(&tags, &message);
    let gifs = parse_gifs(&tags, &message);
    if !gifs.is_empty() {
        emotes.extend(gifs);
        emotes.sort_by_key(|e| e.start);
    }

    // Временная метка
    let timestamp = tags
        .iter()
        .find(|(k, _)| *k == "tmi-sent-ts")
        .and_then(|(_, v)| v.parse::<i64>().ok())
        .unwrap_or_else(|| {
            SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis() as i64
        });

    // ID сообщения
    let id = tags
        .iter()
        .find(|(k, _)| *k == "id")
        .map(|(_, v)| v.to_string())
        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());

    // Извлекаем данные ответа (reply)
    let reply_id = tags
        .iter()
        .find(|(k, _)| *k == "reply-parent-msg-id")
        .map(|(_, v)| v.to_string())
        .filter(|v| !v.is_empty());
    let reply_to = tags
        .iter()
        .find(|(k, _)| *k == "reply-parent-display-name")
        .map(|(_, v)| v.to_string())
        .filter(|v| !v.is_empty());

    let reply_username = tags
        .iter()
        .find(|(k, _)| *k == "reply-parent-user-login")
        .map(|(_, v)| *v)
        .filter(|v| !v.is_empty())
        .or(reply_to.as_deref())
        .map(str::to_lowercase);

    let reply_text = tags
        .iter()
        .find(|(k, _)| *k == "reply-parent-msg-body")
        .map(|(_, v)| {
            // Twitch экранирует пробелы как \s в тегах
            v.replace("\\s", " ")
                .replace("\\n", " ")
                .replace("\\r", "")
                .replace("\\\\", "\\")
        })
        .filter(|v| !v.is_empty());

    // Детектируем выделенное сообщение (Channel Points) или /me (ACTION)
    let event_type = if is_action {
        Some("action".to_string())
    } else {
        tags.iter()
            .find(|(k, _)| *k == "msg-id")
            .and_then(|(_, v)| {
                if *v == "highlighted-message" {
                    Some("highlighted".to_string())
                } else {
                    None
                }
            })
    };

    Some(ChatMessage {
        id,
        platform: Platform::Twitch,
        username: username.to_lowercase(),
        display_name,
        color,
        badges,
        message,
        emotes,
        timestamp,
        channel: channel.to_string(),
        reply_to,
        reply_text,
        reply_id,
        reply_username,
        event_type,
        system_message: None,
    })
}

/// Парсит строку тегов IRC в вектор пар (ключ, значение).
///
/// Формат: `key1=value1;key2=value2;key3=value3`
fn parse_tags(tags_str: &str) -> Vec<(&str, &str)> {
    if tags_str.is_empty() {
        return Vec::new();
    }
    tags_str
        .split(';')
        .filter_map(|tag| {
            let mut parts = tag.splitn(2, '=');
            let key = parts.next()?;
            let value = parts.next().unwrap_or("");
            Some((key, value))
        })
        .collect()
}

/// Отправляет ChatMessage во frontend, OBS overlay (с resolved badge URLs) и TTS.
async fn dispatch_chat_message(app_handle: &tauri::AppHandle, chat_msg: &ChatMessage) {
    // Удаление из интерфейса уже должно видеть запись, даже пока OBS ждёт бейджи.
    crate::tts::try_enqueue(app_handle, chat_msg);
    let _ = app_handle.emit("chat-message", chat_msg);
    // Отправляем в OBS overlay через broadcast (с resolved badge URLs)
    if let Some(overlay) = app_handle.try_state::<crate::overlay::OverlayState>() {
        let mut msg_for_overlay = chat_msg.clone();
        {
            let bmap = overlay.badge_map.lock().await;
            for badge in &mut msg_for_overlay.badges {
                if badge.image_url.is_empty() {
                    let key = format!("{}/{}", badge.id, badge.version);
                    if let Some(entry) = bmap.get(&key) {
                        badge.image_url = entry.image_url.clone();
                    }
                }
            }
        }
        overlay.send_chat(msg_for_overlay);
    }
}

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

/// Парсит IRC USERNOTICE в структуру `ChatMessage`.
///
/// USERNOTICE — системные события: подписки, рейды, подарки и т.д.
/// Тег `msg-id` определяет тип события, `system-msg` содержит текст.
/// Пользователь может добавить свой текст (после последнего `:`).
fn parse_usernotice(raw: &str, channel: &str, lang: &str) -> Option<ChatMessage> {
    // Парсим теги
    let (tags_str, rest) = if raw.starts_with('@') {
        let space_idx = raw.find(' ')?;
        (&raw[1..space_idx], &raw[space_idx + 1..])
    } else {
        ("", raw)
    };

    let tags = parse_tags(tags_str);

    // Тип события
    let msg_id = tags
        .iter()
        .find(|(k, _)| *k == "msg-id")
        .map(|(_, v)| *v)
        .unwrap_or("");

    let event_type = match msg_id {
        "sub" | "resub" | "subgift" | "submysterygift" | "raid" | "announcement"
        | "viewermilestone" => msg_id.to_string(),
        _ => return None, // Неизвестный USERNOTICE, пропускаем
    };

    info!("Twitch: USERNOTICE {}", event_type);

    // Системный текст (локализованный)
    let system_message = build_system_message(&tags, msg_id, lang);

    // Username из тега login (USERNOTICE использует login, не prefix)
    let username = tags
        .iter()
        .find(|(k, _)| *k == "login")
        .map(|(_, v)| v.to_string())
        .unwrap_or_else(|| "unknown".to_string());

    let display_name = tags
        .iter()
        .find(|(k, _)| *k == "display-name")
        .map(|(_, v)| v.to_string())
        .unwrap_or_else(|| username.clone());

    let color = tags.iter().find(|(k, _)| *k == "color").and_then(|(_, v)| {
        if v.is_empty() {
            None
        } else {
            Some(v.to_string())
        }
    });

    let badges = parse_badges(&tags);

    // Пользовательское сообщение (после USERNOTICE #channel :text)
    let user_message = rest
        .find("USERNOTICE")
        .and_then(|idx| {
            let after = &rest[idx..];
            // Находим #channel, потом ищем : после него
            after.find('#').and_then(|hash_idx| {
                after[hash_idx..]
                    .find(':')
                    .map(|colon_idx| after[hash_idx + colon_idx + 1..].trim_end().to_string())
            })
        })
        .filter(|s| !s.is_empty());

    let emotes = if let Some(ref msg) = user_message {
        parse_emotes(&tags, msg)
    } else {
        Vec::new()
    };

    let timestamp = tags
        .iter()
        .find(|(k, _)| *k == "tmi-sent-ts")
        .and_then(|(_, v)| v.parse::<i64>().ok())
        .unwrap_or_else(|| {
            SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis() as i64
        });

    let id = tags
        .iter()
        .find(|(k, _)| *k == "id")
        .map(|(_, v)| v.to_string())
        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());

    Some(ChatMessage {
        id,
        platform: Platform::Twitch,
        username: username.to_string(),
        display_name,
        color,
        badges,
        message: user_message.unwrap_or_default(),
        emotes,
        timestamp,
        channel: channel.to_string(),
        reply_to: None,
        reply_text: None,
        reply_id: None,
        reply_username: None,
        event_type: Some(event_type),
        system_message,
    })
}

/// Формирует локализованный системный текст из тегов USERNOTICE.
fn build_system_message(tags: &[(&str, &str)], msg_id: &str, lang: &str) -> Option<String> {
    let display_name = tags
        .iter()
        .find(|(k, _)| *k == "display-name")
        .map(|(_, v)| *v)
        .unwrap_or("???");

    let is_ru = lang == "ru";

    match msg_id {
        "sub" => {
            let plan = tags
                .iter()
                .find(|(k, _)| *k == "msg-param-sub-plan")
                .map(|(_, v)| *v)
                .unwrap_or("1000");
            let tier = match plan {
                "Prime" => "Twitch Prime",
                "2000" => "Tier 2",
                "3000" => "Tier 3",
                _ => "Tier 1",
            };
            if is_ru {
                Some(format!("{} подписался на канал! ({})", display_name, tier))
            } else {
                Some(format!("{} subscribed! ({})", display_name, tier))
            }
        }
        "resub" => {
            let months = tags
                .iter()
                .find(|(k, _)| *k == "msg-param-cumulative-months")
                .and_then(|(_, v)| v.parse::<u32>().ok())
                .unwrap_or(1);
            if is_ru {
                Some(format!(
                    "{} переподписался на {} {}!",
                    display_name,
                    months,
                    super::plural_ru(months, "месяц", "месяца", "месяцев")
                ))
            } else {
                Some(format!(
                    "{} resubscribed for {} months!",
                    display_name, months
                ))
            }
        }
        "subgift" => {
            let recipient = tags
                .iter()
                .find(|(k, _)| *k == "msg-param-recipient-display-name")
                .map(|(_, v)| *v)
                .unwrap_or("???");
            if is_ru {
                Some(format!("{} подарил подписку {}!", display_name, recipient))
            } else {
                Some(format!("{} gifted a sub to {}!", display_name, recipient))
            }
        }
        "submysterygift" => {
            let count = tags
                .iter()
                .find(|(k, _)| *k == "msg-param-mass-gift-count")
                .and_then(|(_, v)| v.parse::<u32>().ok())
                .unwrap_or(1);
            if is_ru {
                Some(format!(
                    "{} подарил {} {}!",
                    display_name,
                    count,
                    super::plural_ru(count, "подписку", "подписки", "подписок")
                ))
            } else {
                Some(format!("{} gifted {} subs!", display_name, count))
            }
        }
        "raid" => {
            let viewers = tags
                .iter()
                .find(|(k, _)| *k == "msg-param-viewerCount")
                .and_then(|(_, v)| v.parse::<u32>().ok())
                .unwrap_or(0);
            if is_ru {
                Some(format!(
                    "{} рейдит с {} {}!",
                    display_name,
                    viewers,
                    super::plural_ru(viewers, "зрителем", "зрителями", "зрителями")
                ))
            } else {
                Some(format!("{} raided with {} viewers!", display_name, viewers))
            }
        }
        "announcement" => {
            if is_ru {
                Some(format!("Объявление от {}", display_name))
            } else {
                Some(format!("Announcement from {}", display_name))
            }
        }
        "viewermilestone" => {
            let count = tags
                .iter()
                .find(|(k, _)| *k == "msg-param-value")
                .and_then(|(_, v)| v.parse::<u32>().ok())
                .unwrap_or(0);
            if is_ru {
                Some(format!(
                    "{} смотрит {} {} подряд!",
                    display_name,
                    count,
                    super::plural_ru(count, "стрим", "стрима", "стримов")
                ))
            } else {
                Some(format!(
                    "{} watched {} streams in a row!",
                    display_name, count
                ))
            }
        }
        _ => None,
    }
}

/// Извлекает бейджи из IRC тегов.
///
/// Формат тега badges: `moderator/1,subscriber/12,premium/1`
fn parse_badges(tags: &[(&str, &str)]) -> Vec<Badge> {
    let badges_str = tags
        .iter()
        .find(|(k, _)| *k == "badges")
        .map(|(_, v)| *v)
        .unwrap_or("");

    if badges_str.is_empty() {
        return Vec::new();
    }

    badges_str
        .split(',')
        .filter_map(|badge| {
            let mut parts = badge.splitn(2, '/');
            let id = parts.next()?;
            let version = parts.next().unwrap_or("1");

            // URL бейджей — пустой, будет заполнен из badge map (после OAuth)
            // На фронтенде используется emoji-фоллбэк если URL пустой
            let title = match id {
                "broadcaster" => "Стример",
                "moderator" => "Модератор",
                "vip" => "VIP",
                "subscriber" => "Подписчик",
                "premium" => "Twitch Prime",
                "bits" => "Bits",
                _ => id,
            };

            Some(Badge {
                id: id.to_string(),
                version: version.to_string(),
                image_url: String::new(),
                title: title.to_string(),
            })
        })
        .collect()
}

/// Извлекает эмоуты из IRC тегов.
///
/// Формат тега emotes: `emote_id:start-end,start-end/emote_id:start-end`
/// Пример: `25:0-4,12-16/1902:6-10` означает Kappa на позициях 0-4 и 12-16
fn parse_emotes(tags: &[(&str, &str)], message: &str) -> Vec<EmoteRef> {
    let emotes_str = tags
        .iter()
        .find(|(k, _)| *k == "emotes")
        .map(|(_, v)| *v)
        .unwrap_or("");

    if emotes_str.is_empty() {
        return Vec::new();
    }

    // Twitch передаёт позиции эмоутов как индексы символов (не байтов).
    // Для корректной работы с кириллицей и другими многобайтовыми символами
    // конвертируем в вектор символов.
    let chars: Vec<char> = message.chars().collect();

    let mut result = Vec::new();

    for emote_group in emotes_str.split('/') {
        let mut parts = emote_group.splitn(2, ':');
        let emote_id = match parts.next() {
            Some(id) if !id.is_empty() => id,
            _ => continue,
        };
        let positions = match parts.next() {
            Some(p) => p,
            None => continue,
        };

        for pos in positions.split(',') {
            let mut range = pos.splitn(2, '-');
            let start: usize = match range.next().and_then(|s| s.parse().ok()) {
                Some(s) => s,
                None => continue,
            };
            let end: usize = match range.next().and_then(|s| s.parse().ok()) {
                Some(e) => e,
                None => continue,
            };

            // Извлекаем код эмоута из текста сообщения (через char-индексы)
            let code = if end < chars.len() {
                chars[start..=end].iter().collect::<String>()
            } else {
                format!("emote_{}", emote_id)
            };

            // URL эмоута Twitch (CDN)
            let url = format!(
                "https://static-cdn.jtvnw.net/emoticons/v2/{}/default/dark/2.0",
                emote_id
            );

            result.push(EmoteRef {
                id: emote_id.to_string(),
                code,
                url,
                start,
                end,
                is_gif: false,
            });
        }
    }

    // Сортируем по позиции начала (для правильной замены в тексте)
    result.sort_by_key(|e| e.start);
    result
}

/// Извлекает GIF из IRC тега `gifs` (фича Twitch с июля 2026).
///
/// Формат: `<start>-<end>|<gifID>|<gifURL>`, несколько через запятую.
/// Позиции — индексы символов (как у эмоутов), текст сообщения при этом
/// содержит описание вида `[Y A Y Yes GIF by Djemilah Birnie]`.
fn parse_gifs(tags: &[(&str, &str)], message: &str) -> Vec<EmoteRef> {
    let gifs_str = tags
        .iter()
        .find(|(k, _)| *k == "gifs")
        .map(|(_, v)| *v)
        .unwrap_or("");

    if gifs_str.is_empty() {
        return Vec::new();
    }

    let chars: Vec<char> = message.chars().collect();
    let mut result = Vec::new();

    for entry in gifs_str.split(',') {
        // URL содержит символы '|' крайне маловероятно, но splitn защищает
        let mut parts = entry.splitn(3, '|');
        let positions = match parts.next() {
            Some(p) if !p.is_empty() => p,
            _ => continue,
        };
        let gif_id = parts.next().unwrap_or("");
        let gif_url = match parts.next() {
            Some(u) if u.starts_with("https://") => u,
            _ => continue, // без валидного URL показывать нечего
        };

        let mut range = positions.splitn(2, '-');
        let start: usize = match range.next().and_then(|s| s.parse().ok()) {
            Some(s) => s,
            None => continue,
        };
        let end: usize = match range.next().and_then(|e| e.parse().ok()) {
            Some(e) => e,
            None => continue,
        };
        if start > end || end >= chars.len() {
            continue; // позиции не бьются с текстом — пропускаем
        }

        let code: String = chars[start..=end].iter().collect();

        result.push(EmoteRef {
            id: gif_id.to_string(),
            code,
            url: gif_url.to_string(),
            start,
            end,
            is_gif: true,
        });
    }

    result
}

/// Удаление сообщения, таймаут/бан автора или очистка конкретного канала.
fn parse_moderation(raw: &str, channel: &str) -> Option<Moderation> {
    let (command, args) = irc_command(raw);
    let (target, user) = args.split_once(' ').unwrap_or((args, ""));
    if !target.strip_prefix('#')?.eq_ignore_ascii_case(channel) {
        return None;
    }
    let tags = raw
        .strip_prefix('@')
        .and_then(|s| s.split_once(' '))
        .map_or("", |(tags, _)| tags);
    match command {
        "CLEARMSG" => parse_tags(tags)
            .into_iter()
            .find(|(key, value)| *key == "target-msg-id" && !value.is_empty())
            .map(|(_, id)| Moderation::Message(id.to_string())),
        "CLEARCHAT" => {
            let name = user.trim().trim_start_matches(':').trim();
            if !name.is_empty() {
                Some(Moderation::User(name.to_lowercase()))
            } else if parse_tags(tags)
                .iter()
                .any(|(key, _)| *key == "target-user-id")
            {
                // Неполное событие бана не должно очищать весь канал.
                None
            } else {
                Some(Moderation::Channel)
            }
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::{SinkExt, StreamExt};

    /// Пример GIF-сообщения из официальной документации Twitch IRC.
    const GIF_LINE: &str = "@badge-info=subscriber/30;badges=broadcaster/1,subscriber/0;color=#033700;display-name=TwitchDev;emotes=;first-msg=0;flags=;gifs=0-33|joSNxeswxuc74Juo8X|https://media4.giphy.com/media/joSNxeswxuc74Juo8X/giphy.gif?cid=095d7a5d&ep=v1_gifs_trending&rid=giphy.gif&ct=g;id=401abf17-7e99-45d6-9bdf-43934e839327;mod=0;returning-chatter=0;room-id=12826;subscriber=1;tmi-sent-ts=1783632907018;turbo=0;user-id=141981764;user-type= :twitchdev!twitchdev@twitchdev.tmi.twitch.tv PRIVMSG #twitch :[Y A Y Yes GIF by Djemilah Birnie]";

    #[test]
    fn parses_gif_message() {
        let msg = parse_privmsg(GIF_LINE, "twitch").expect("сообщение распарсено");
        assert_eq!(msg.message, "[Y A Y Yes GIF by Djemilah Birnie]");
        assert_eq!(msg.emotes.len(), 1, "GIF должен попасть в emotes");

        let gif = &msg.emotes[0];
        assert!(gif.is_gif, "помечен как GIF");
        assert_eq!(gif.id, "joSNxeswxuc74Juo8X");
        assert!(
            gif.url.starts_with("https://media4.giphy.com/"),
            "url: {}",
            gif.url
        );
        // URL не должен обрезаться по '&' из query-строки
        assert!(gif.url.contains("ct=g"), "URL обрезан: {}", gif.url);
        assert_eq!((gif.start, gif.end), (0, 33));
        // Позиции покрывают весь текст-описание
        assert_eq!(msg.message.chars().count(), 34);
    }

    /// Реальный USERNOTICE со стриком просмотра, снятый с живого канала.
    const WATCH_STREAK_LINE: &str = "@badge-info=;badges=;color=#8A2BE2;display-name=ahmed_hcy;emotes=;flags=;id=2bf23ef2-038c-4a70-8ef8-a0f56080e782;login=ahmed_hcy;mod=0;msg-id=viewermilestone;msg-param-category=watch-streak;msg-param-copoReward=350;msg-param-value=3;room-id=63936838;subscriber=0;system-msg=ahmed_hcy\\swatched\\s3\\sconsecutive\\sstreams\\sand\\ssparked\\sa\\swatch\\sstreak!;tmi-sent-ts=1788697244990;user-id=1475875045;user-type=;vip=0 :tmi.twitch.tv USERNOTICE #mastu :Ww BigAlain";

    #[test]
    fn parses_watch_streak() {
        let msg = parse_usernotice(WATCH_STREAK_LINE, "mastu", "ru").expect("стрик распарсен");
        assert_eq!(msg.event_type.as_deref(), Some("viewermilestone"));
        assert_eq!(msg.display_name, "ahmed_hcy");
        assert_eq!(
            msg.system_message.as_deref(),
            Some("ahmed_hcy смотрит 3 стрима подряд!")
        );
        // Текст, который зритель приложил к стрику, сохраняется
        assert_eq!(msg.message, "Ww BigAlain");

        let en = parse_usernotice(WATCH_STREAK_LINE, "mastu", "en").unwrap();
        assert_eq!(
            en.system_message.as_deref(),
            Some("ahmed_hcy watched 3 streams in a row!")
        );
    }

    #[test]
    fn ignores_malformed_gif_tag() {
        // Позиции за пределами текста, битый URL, мусор — ничего не падает
        for bad in [
            "gifs=0-999|abc|https://media.giphy.com/x.gif",
            "gifs=|abc|https://media.giphy.com/x.gif",
            "gifs=0-3|abc|ftp://evil/x.gif",
            "gifs=garbage",
        ] {
            let line = format!("@{} :u!u@u.tmi.twitch.tv PRIVMSG #c :short", bad);
            let msg = parse_privmsg(&line, "c").expect("парсится");
            assert!(msg.emotes.is_empty(), "не должно быть GIF для: {}", bad);
        }
    }

    #[test]
    fn keeps_emotes_and_gifs_sorted() {
        // Эмоут в начале, GIF после — оба в одном списке по позициям
        let line = "@emotes=25:0-4;gifs=6-9|gid|https://media.giphy.com/a.gif :u!u@u.tmi.twitch.tv PRIVMSG #c :Kappa [gif]";
        let msg = parse_privmsg(line, "c").expect("парсится");
        assert_eq!(msg.emotes.len(), 2);
        assert!(!msg.emotes[0].is_gif && msg.emotes[0].start == 0);
        assert!(msg.emotes[1].is_gif && msg.emotes[1].start == 6);
    }

    #[test]
    fn distinguishes_commands_from_tags_and_deleted_text() {
        let deleted = "@target-msg-id=42 :tmi.twitch.tv CLEARMSG #room :PRIVMSG CLEARCHAT";
        assert_eq!(irc_command(deleted).0, "CLEARMSG");
        assert_eq!(
            parse_moderation(deleted, "room"),
            Some(Moderation::Message("42".into()))
        );
        assert_eq!(parse_moderation(deleted, "other"), None);
        let message = "@reply-parent-msg-body=CLEARCHAT :u!u@host PRIVMSG #room :CLEARMSG";
        assert_eq!(irc_command(message).0, "PRIVMSG");
        assert_eq!(parse_moderation(message, "room"), None);
        assert_eq!(irc_command("PING :tmi.twitch.tv").0, "PING");
        assert_eq!(irc_command(":tmi.twitch.tv RECONNECT").0, "RECONNECT");
    }

    #[test]
    fn distinguishes_user_timeout_from_full_clear() {
        let ban = "@target-user-id=3;ban-duration=60 :tmi.twitch.tv CLEARCHAT #room :User";
        assert_eq!(
            parse_moderation(ban, "room"),
            Some(Moderation::User("user".into()))
        );
        assert_eq!(
            parse_moderation("@target-user-id=3 :tmi.twitch.tv CLEARCHAT #room", "room"),
            None
        );
        assert_eq!(
            parse_moderation(":tmi.twitch.tv CLEARCHAT #room", "room"),
            Some(Moderation::Channel)
        );
        assert_eq!(
            parse_moderation(":tmi.twitch.tv CLEARMSG #room :oops", "room"),
            None
        );
    }

    #[test]
    fn retains_reply_id_and_login_for_moderation() {
        let line = "@id=42;reply-parent-msg-id=41;reply-parent-user-login=Original;reply-parent-display-name=Автор;reply-parent-msg-body=текст :Reply!u@host PRIVMSG #room :ответ";
        let msg = parse_privmsg(line, "room").unwrap();
        assert_eq!(msg.username, "reply");
        assert_eq!(msg.id, "42");
        assert_eq!(msg.reply_to.as_deref(), Some("Автор"));
        assert_eq!(msg.reply_id.as_deref(), Some("41"));
        assert_eq!(msg.reply_username.as_deref(), Some("original"));
    }

    /// Ручная сетевая проверка анонимного подключения к Twitch IRC:
    /// `cargo test probe_twitch_irc -- --ignored --nocapture`
    ///
    /// Проверяет, что justinfan-подключение всё ещё принимается, приходит
    /// ROOMSTATE и парсятся PRIVMSG.
    #[tokio::test]
    #[ignore]
    async fn probe_twitch_irc() {
        let channel = std::env::var("PROBE_CHANNEL").unwrap_or_else(|_| "eslcs".to_string());
        let (ws, _) = tokio_tungstenite::connect_async(TWITCH_IRC_URL)
            .await
            .expect("WebSocket connect");
        let (mut write, mut read) = ws.split();

        write
            .send(Message::Text(
                "CAP REQ :twitch.tv/tags twitch.tv/commands\r\n".into(),
            ))
            .await
            .unwrap();
        write
            .send(Message::Text("NICK justinfan12345\r\n".into()))
            .await
            .unwrap();
        write
            .send(Message::Text(format!("JOIN #{}\r\n", channel).into()))
            .await
            .unwrap();

        let mut got_roomstate = false;
        let mut received = 0;
        let mut parsed = 0;
        let deadline = tokio::time::sleep(std::time::Duration::from_secs(20));
        tokio::pin!(deadline);

        loop {
            tokio::select! {
                _ = &mut deadline => break,
                msg = read.next() => match msg {
                    Some(Ok(Message::Text(text))) => {
                        for line in text.lines() {
                            let (command, args) = irc_command(line);
                            match command {
                                "PING" => {
                                    let _ = write.send(Message::Text("PONG :tmi.twitch.tv\r\n".into())).await;
                                }
                                "ROOMSTATE" if args.trim_start_matches('#').eq_ignore_ascii_case(&channel) => got_roomstate = true,
                                "PRIVMSG" => {
                                    received += 1;
                                    if parse_privmsg(line, &channel).is_some() {
                                        parsed += 1;
                                    }
                                }
                                "NOTICE" => println!("Twitch: NOTICE"),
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

        println!("twitch irc: roomstate={got_roomstate} received_privmsg={received} parsed_privmsg={parsed}");
        assert!(
            got_roomstate,
            "ROOMSTATE не получен — анонимный вход сломан?"
        );
        if received == 0 {
            println!("twitch irc: за время проверки сообщений не было, разбор не проверен");
        }
        assert_eq!(parsed, received, "Twitch: не все PRIVMSG удалось разобрать");
    }
}
