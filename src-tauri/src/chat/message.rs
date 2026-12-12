//! Единый формат сообщения чата для всех платформ.
//!
//! `ChatMessage` — это структура, которую frontend получает через Tauri events.
//! Все платформы (Twitch, Kick и т.д.) преобразуют свои сообщения в этот формат.

use serde::{Deserialize, Serialize};

/// Платформа, откуда пришло сообщение.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Platform {
    Twitch,
    Kick,
}

/// Бейдж (иконка) пользователя (broadcaster, moderator, subscriber и т.д.).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Badge {
    /// Идентификатор бейджа (set_id, например "moderator", "subscriber")
    pub id: String,
    /// Версия бейджа (например "1", "12" для уровня подписки)
    pub version: String,
    /// URL иконки бейджа (заполняется из badge map при наличии OAuth)
    pub image_url: String,
    /// Название для tooltip
    pub title: String,
}

/// Ссылка на эмоут или GIF в тексте сообщения.
/// Указывает позиции начала и конца в тексте, где находится картинка.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EmoteRef {
    /// Уникальный ID эмоута
    pub id: String,
    /// Код эмоута (текст, который заменяется картинкой)
    pub code: String,
    /// URL картинки эмоута
    pub url: String,
    /// Начальная позиция в тексте (включительно)
    pub start: usize,
    /// Конечная позиция в тексте (включительно)
    pub end: usize,
    /// GIF (Twitch, тег `gifs`) — рендерится крупнее эмоута.
    /// `default` для совместимости со старыми сохранёнными данными.
    #[serde(default)]
    pub is_gif: bool,
}

/// Единое сообщение чата, общее для всех платформ.
/// Отправляется из Rust во frontend через Tauri event `chat-message`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChatMessage {
    /// Уникальный ID сообщения (UUID v4)
    pub id: String,
    /// Платформа источника (Twitch, Kick)
    pub platform: Platform,
    /// Логин пользователя (lowercase)
    pub username: String,
    /// Отображаемое имя пользователя (может содержать заглавные буквы)
    pub display_name: String,
    /// Цвет ника в формате hex (#FF0000), None если не задан
    pub color: Option<String>,
    /// Бейджи пользователя (модератор, подписчик и т.д.)
    pub badges: Vec<Badge>,
    /// Текст сообщения
    pub message: String,
    /// Эмоуты в тексте (с позициями для замены)
    pub emotes: Vec<EmoteRef>,
    /// Временная метка сообщения (Unix timestamp в миллисекундах)
    pub timestamp: i64,
    /// Имя канала, в котором написано сообщение
    pub channel: String,
    /// Ответ на сообщение (reply) — имя автора исходного сообщения
    pub reply_to: Option<String>,
    /// Текст исходного сообщения, на которое отвечают
    pub reply_text: Option<String>,
    /// Идентификатор исходного сообщения для удаления цитаты при модерации.
    #[serde(default)]
    pub reply_id: Option<String>,
    /// Логин автора цитаты в нижнем регистре (для бана или таймаута).
    #[serde(default)]
    pub reply_username: Option<String>,
    /// Тип системного события (None для обычных сообщений).
    /// Значения: "sub", "resub", "subgift", "submysterygift", "raid",
    ///           "highlighted", "announcement", "viewermilestone"
    pub event_type: Option<String>,
    /// Системный текст события (например "Username подписался на канал!").
    /// Отображается отдельно от пользовательского сообщения.
    pub system_message: Option<String>,
}

/// Одно событие модерации для озвучки, чата и оверлея.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Moderation {
    Message(String),
    User(String),
    Channel,
}

impl Moderation {
    // У окна и оверлея один payload. Канал берём из подключения, получившего
    // событие, даже если пользователь уже переключился на другой чат.
    fn event(&self, platform: &str, channel: &str) -> (&'static str, serde_json::Value) {
        let mut payload = serde_json::json!({ "platform": platform, "channel": channel });
        let name = match self {
            Self::Message(id) => {
                payload["id"] = id.as_str().into();
                "chat-msg-deleted"
            }
            Self::User(username) => {
                payload["username"] = username.as_str().into();
                "chat-user-cleared"
            }
            Self::Channel => "chat-cleared",
        };
        (name, payload)
    }

    /// Останавливаем озвучку до отправки событий в интерфейс.
    pub(super) fn apply(self, app: &tauri::AppHandle, platform: &str, channel: &str) {
        use tauri::{Emitter, Manager};

        match &self {
            Self::Message(id) => crate::tts::cancel_message(app, platform, channel, id),
            Self::User(username) => crate::tts::cancel_user(app, platform, channel, username),
            Self::Channel => crate::tts::cancel_channel(app, platform, channel),
        }
        let (name, payload) = self.event(platform, channel);
        let _ = app.emit(name, &payload);
        if let Some(overlay) = app.try_state::<crate::overlay::OverlayState>() {
            overlay.command_tx.send(format!("moderation:{payload}"));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn moderation_events_include_the_originating_channel() {
        for platform in ["twitch", "kick"] {
            for channel in ["old", "new"] {
                assert_eq!(
                    Moderation::User("alice".into()).event(platform, channel),
                    (
                        "chat-user-cleared",
                        json!({"platform": platform, "channel": channel, "username": "alice"})
                    )
                );
                assert_eq!(
                    Moderation::Message("42".into()).event(platform, channel),
                    (
                        "chat-msg-deleted",
                        json!({"platform": platform, "channel": channel, "id": "42"})
                    )
                );
                assert_eq!(
                    Moderation::Channel.event(platform, channel),
                    (
                        "chat-cleared",
                        json!({"platform": platform, "channel": channel})
                    )
                );
            }
        }
    }
}
