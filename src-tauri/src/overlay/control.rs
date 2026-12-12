//! Короткая история управляющих команд для восстановления OBS после обрыва.
//! Содержимое сообщений чата в этот поток не попадает.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use tokio::sync::broadcast;
use tokio_stream::{wrappers::BroadcastStream, Stream, StreamExt};

const CAPACITY: usize = 256;
type Command = (u64, String);

// OBS может сохранить уже открытую страницу версии 0.3.4 при обновлении
// приложения. Она воспринимает всё после "delete:" как идентификатор.
pub(super) fn for_client(command: String, version: Option<u8>) -> String {
    if version.unwrap_or(1) < 2 {
        if let Some(id) = command
            .strip_prefix("delete:twitch:")
            .or_else(|| command.strip_prefix("delete:kick:"))
        {
            return format!("delete:{id}");
        }
    }
    command
}

#[derive(Default)]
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
        Self {
            history: Default::default(),
            tx: broadcast::channel(CAPACITY).0,
        }
    }
}

impl Control {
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
                    .filter(|(id, _)| *id > after)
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

    #[tokio::test]
    async fn resumes_after_last_seen_command_without_repeating_an_old_clear() {
        let control = Control::default();
        control.send("clear".into());
        let mut fresh = control.subscribe(None);
        assert_eq!(fresh.next().await.unwrap(), (1, "ready".into()));
        drop(fresh);
        control.send("delete:kick:abc".into());
        let mut resumed = control.subscribe(Some(1));
        control.send("clear_user:twitch:example".into());
        assert_eq!(resumed.next().await.unwrap(), (2, "delete:kick:abc".into()));
        assert_eq!(resumed.next().await.unwrap(), (2, "ready".into()));
        assert_eq!(
            resumed.next().await.unwrap(),
            (3, "clear_user:twitch:example".into())
        );
    }

    #[tokio::test]
    async fn slow_reader_resumes_from_bounded_history() {
        let control = Control::default();
        let mut slow = control.subscribe(None);
        slow.next().await.unwrap();
        for i in 0..=CAPACITY {
            control.send(format!("delete:twitch:{i}"));
        }
        assert!(slow.next().await.is_none());
        assert_eq!(control.subscribe(Some(0)).next().await.unwrap().0, 2);
    }
}
