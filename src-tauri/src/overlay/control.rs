//! Короткая история управляющих команд для восстановления OBS после обрыва.
//! Содержимое сообщений чата в этот поток не попадает.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};
use tokio::sync::broadcast;
use tokio_stream::{wrappers::BroadcastStream, Stream, StreamExt};

const CAPACITY: usize = 256;
type Command = (u64, String);

// Преобразуем только при отправке. В истории остаётся исходный канал для
// новых страниц, даже если одновременно открыта страница 0.3.4 или 0.3.5.
pub(super) fn for_client(command: String, version: Option<u8>) -> String {
    let version = version.unwrap_or(1);
    if version >= 3 {
        return command;
    }
    let command = command
        .strip_prefix("moderation:")
        .and_then(legacy_moderation)
        .unwrap_or(command);
    if version < 2 {
        if let Some(id) = command
            .strip_prefix("delete:twitch:")
            .or_else(|| command.strip_prefix("delete:kick:"))
        {
            return format!("delete:{id}");
        }
    }
    command
}

fn legacy_moderation(raw: &str) -> Option<String> {
    let event: serde_json::Value = serde_json::from_str(raw).ok()?;
    let platform = event["platform"].as_str()?;
    event["channel"].as_str()?;
    match (event.get("id"), event.get("username")) {
        (Some(id), None) => Some(format!("delete:{platform}:{}", id.as_str()?)),
        (None, Some(user)) => Some(format!("clear_user:{platform}:{}", user.as_str()?)),
        (None, None) if event.as_object()?.len() == 2 => Some(format!("clear:{platform}")),
        _ => None,
    }
}

struct History {
    last: u64,
    entries: VecDeque<Command>,
}

/// Порядок выдачи номера, записи в историю и отправки один для обеих платформ.
#[derive(Clone)]
pub struct Control {
    history: Arc<Mutex<History>>,
    tx: broadcast::Sender<Command>,
}

impl Default for Control {
    fn default() -> Self {
        // Открытая страница OBS может пережить перезапуск приложения. Нумерацию
        // начинаем заново с текущей эпохи в микросекундах (точное целое в JS).
        let last = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_micros() as u64;
        Self {
            history: Arc::new(Mutex::new(History {
                last,
                entries: VecDeque::new(),
            })),
            tx: broadcast::channel(CAPACITY).0,
        }
    }
}

impl Control {
    /// Метка для SSE сообщения чата. Команда N применима к строкам с меткой < N.
    pub(super) fn cursor(&self) -> u64 {
        self.history.lock().unwrap_or_else(|e| e.into_inner()).last
    }

    /// Команды хранятся только в памяти, даже когда OBS временно недоступен.
    pub fn send(&self, command: String) {
        let mut history = self.history.lock().unwrap_or_else(|e| e.into_inner());
        history.last += 1;
        if history.entries.len() >= CAPACITY {
            history.entries.pop_front();
        }
        let entry = (history.last, command);
        history.entries.push_back(entry.clone());
        let _ = self.tx.send(entry);
    }

    /// Новая страница начинает с текущего номера. При повторном подключении
    /// отдаём только пропущенные команды, затем продолжаем живую подписку.
    pub(super) fn subscribe(&self, since: Option<u64>) -> impl Stream<Item = Command> {
        let history = self.history.lock().unwrap_or_else(|e| e.into_inner());
        let live = self.tx.subscribe();
        let mut initial = Vec::new();
        if let Some(after) = since {
            initial.extend(
                history
                    .entries
                    .iter()
                    .filter(|(id, _)| *id > after || after > history.last)
                    .cloned(),
            );
        }
        initial.push((history.last, "ready".into()));
        // Отставший клиент переподключится с последним полученным ID.
        let live = BroadcastStream::new(live)
            .take_while(Result::is_ok)
            .filter_map(Result::ok);
        tokio_stream::iter(initial).chain(live)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn existing_obs_page_receives_plain_ids_until_reload() {
        for platform in ["twitch", "kick"] {
            let cmd = format!("delete:{platform}:abc");
            assert_eq!(for_client(cmd.clone(), None), "delete:abc");
            assert_eq!(for_client(cmd.clone(), Some(2)), cmd);
        }
        let cmd = "clear_user:twitch:example";
        assert_eq!(for_client(cmd.into(), None), cmd);
    }

    #[test]
    fn only_legacy_obs_pages_receive_unscoped_moderation() {
        for (fields, v1, v2) in [
            (r#","id":"a:b""#, "delete:a:b", "delete:twitch:a:b"),
            (
                r#","username":"alice""#,
                "clear_user:twitch:alice",
                "clear_user:twitch:alice",
            ),
            ("", "clear:twitch", "clear:twitch"),
        ] {
            let cmd = format!(r#"moderation:{{"platform":"twitch","channel":"old"{fields}}}"#);
            assert_eq!(for_client(cmd.clone(), None), v1);
            assert_eq!(for_client(cmd.clone(), Some(2)), v2);
            assert_eq!(for_client(cmd.clone(), Some(3)), cmd);
        }
        assert_eq!(for_client("clear".into(), Some(3)), "clear");
    }

    #[tokio::test]
    async fn resumes_after_last_seen_command_without_repeating_an_old_clear() {
        let control = Control::default();
        let start = control.cursor();
        control.send("clear".into());
        let mut fresh = control.subscribe(None);
        assert_eq!(fresh.next().await.unwrap(), (start + 1, "ready".into()));
        drop(fresh);
        control.send("delete:kick:abc".into());
        let mut resumed = control.subscribe(Some(start + 1));
        control.send("clear_user:twitch:example".into());
        assert_eq!(
            resumed.next().await.unwrap(),
            (start + 2, "delete:kick:abc".into())
        );
        assert_eq!(resumed.next().await.unwrap(), (start + 2, "ready".into()));
        assert_eq!(
            resumed.next().await.unwrap(),
            (start + 3, "clear_user:twitch:example".into())
        );
    }

    #[tokio::test]
    async fn slow_reader_resumes_from_bounded_history() {
        let control = Control::default();
        let start = control.cursor();
        let mut slow = control.subscribe(None);
        slow.next().await.unwrap();
        for i in 0..=CAPACITY {
            control.send(format!("delete:twitch:{i}"));
        }
        assert!(slow.next().await.is_none());
        assert_eq!(
            control.subscribe(Some(start)).next().await.unwrap().0,
            start + 2
        );
    }

    #[tokio::test]
    async fn stale_cursor_from_previous_server_receives_new_commands() {
        let control = Control::default();
        let prior = control.cursor() - 1;
        control.send("clear".into());
        let fresh = control.cursor();
        for since in [prior, u64::MAX] {
            let mut resumed = control.subscribe(Some(since));
            assert_eq!(resumed.next().await.unwrap(), (fresh, "clear".into()));
            assert_eq!(resumed.next().await.unwrap(), (fresh, "ready".into()));
        }
    }
}
