//! Очередь озвучки, фильтры, синтез и воспроизведение.

pub mod edge;
pub mod player;
pub mod settings;
pub mod windows;

use crate::chat::message::{ChatMessage, Platform};
use rand::seq::SliceRandom;
use settings::{TtsSettings, AVAILABLE_VOICES};
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tauri::{AppHandle, Emitter, Manager};
use tokio::sync::{oneshot, watch, Notify};

/// Одна запись сохраняет идентичность от приёма чата до окончания звука.
/// Отмена принадлежит конкретной записи, даже если тексты или ID совпадают.
struct Speech {
    platform: &'static str,
    channel: String,
    id: String,
    username: String,
    text: String,
    cancelled: watch::Sender<bool>,
}

impl Speech {
    fn in_channel(&self, platform: &str, channel: &str) -> bool {
        self.platform.eq_ignore_ascii_case(platform)
            && self
                .channel
                .eq_ignore_ascii_case(channel.trim_start_matches('#'))
    }

    fn cancel(&self) {
        self.cancelled.send_replace(true);
    }

    async fn synthesize(&self, params: VoiceParams) -> Result<Vec<u8>, ()> {
        self.cancellable(synthesize_with_retry(&params, &self.text))
            .await
    }

    async fn cancellable(
        &self,
        work: impl std::future::Future<Output = Result<Vec<u8>, String>>,
    ) -> Result<Vec<u8>, ()> {
        let mut cancelled = self.cancelled.subscribe();
        tokio::select! {
            biased;
            _ = cancelled.wait_for(|&stop| stop) => Err(()),
            audio = work => audio.map_err(|_| ()),
        }
    }
}

/// Во время предзагрузки запись остаётся в очереди до начала воспроизведения.
/// Поэтому её можно удалить, вытеснить при переполнении или отменить по ID.
struct Pending {
    speech: Arc<Speech>,
    prefetch: Option<tokio::task::JoinHandle<Result<Vec<u8>, ()>>>,
}

#[derive(Default)]
struct Queue {
    settings: TtsSettings,
    pending: VecDeque<Pending>,
    // Удаление может прийти по другому топику раньше сообщения. Храним
    // ограниченное число идентификаторов в памяти, без текста и авторов.
    deleted: VecDeque<String>,
    current: Option<Arc<Speech>>,
    speaking: bool,
    skipped: usize,
    pause: Option<Arc<Notify>>,
}

impl Queue {
    fn message_key(platform: &str, channel: &str, id: &str) -> String {
        format!(
            "{platform}:{}:{id}",
            channel.trim_start_matches('#').to_ascii_lowercase()
        )
    }

    fn delete_message(&mut self, platform: &str, channel: &str, id: &str) {
        if id.is_empty() {
            return;
        }
        self.cancel_matching(|s| s.in_channel(platform, channel) && s.id == id);
        Self::remember(&mut self.deleted, Self::message_key(platform, channel, id));
    }

    fn remember(recent: &mut VecDeque<String>, key: String) {
        if !recent.contains(&key) {
            if recent.len() == 512 {
                recent.pop_front();
            }
            recent.push_back(key);
        }
    }

    fn status(&self) -> TtsStatusPayload {
        TtsStatusPayload {
            is_speaking: self.speaking,
            queue_size: self.pending.len() + usize::from(self.current.is_some() && !self.speaking),
            skipped: self.skipped,
        }
    }

    fn enqueue(&mut self, msg: &ChatMessage) -> bool {
        if !self.settings.enabled {
            return false;
        }
        let platform = match msg.platform {
            Platform::Twitch => "twitch",
            Platform::Kick => "kick",
        };
        // Повторная доставка после восстановления связи или через второй
        // топик не должна вытеснять свежие реплики из заполненной очереди.
        let duplicate = |s: &Speech| s.id == msg.id && s.in_channel(platform, &msg.channel);
        if !msg.id.is_empty()
            && (self.current.as_deref().is_some_and(duplicate)
                || self.pending.iter().any(|entry| duplicate(&entry.speech))
                || (!self.deleted.is_empty()
                    && self
                        .deleted
                        .contains(&Self::message_key(platform, &msg.channel, &msg.id))))
        {
            return false;
        }
        let Some(text) = filtered_text(msg, &self.settings) else {
            return false;
        };

        while self.pending.len() >= self.settings.max_queue_size.max(1) {
            if let Some(old) = self.pending.pop_front() {
                old.speech.cancel();
                self.skipped += 1;
                log::warn!("TTS: переполнение очереди");
            }
        }

        self.pending.push_back(Pending {
            speech: Arc::new(Speech {
                platform,
                channel: msg.channel.trim_start_matches('#').to_owned(),
                id: msg.id.clone(),
                username: msg.username.to_lowercase(),
                text,
                cancelled: watch::Sender::new(false),
            }),
            prefetch: None,
        });
        true
    }

    fn skip(&mut self) {
        if let Some(speech) = self.current.take() {
            speech.cancel();
            self.speaking = false;
        }
    }

    fn cancel_matching(&mut self, matches: impl Fn(&Speech) -> bool) {
        let deleted = &mut self.deleted;
        let mut removed = |speech: &Speech| {
            if !matches(speech) {
                return false;
            }
            Self::remember(
                deleted,
                Self::message_key(speech.platform, &speech.channel, &speech.id),
            );
            speech.cancel();
            true
        };
        if self.current.as_deref().is_some_and(&mut removed) {
            self.current = None;
            self.speaking = false;
        }
        self.pending.retain(|entry| !removed(&entry.speech));
    }

    fn stop_all(&mut self) {
        self.cancel_matching(|_| true);
        self.skipped = 0;
        if let Some(pause) = self.pause.take() {
            pause.notify_one();
        }
    }

    fn set_settings(&mut self, settings: TtsSettings) {
        if self.settings.enabled && !settings.enabled {
            self.stop_all();
        } else if self.settings.blacklist != settings.blacklist
            || self.settings.whitelist != settings.whitelist
        {
            self.cancel_matching(|s| author_rule(&settings, &s.username) == AuthorRule::Block);
        }
        self.settings = settings;
    }

    fn begin(&mut self) -> Option<Pending> {
        self.pause = None;
        let next = self.pending.pop_front()?;
        self.current = Some(next.speech.clone());
        Some(next)
    }

    fn is_current(&self, speech: &Arc<Speech>) -> bool {
        self.current
            .as_ref()
            .is_some_and(|active| Arc::ptr_eq(active, speech))
    }

    fn begin_playback(&mut self, speech: &Arc<Speech>) -> bool {
        // Между завершением синтеза и запуском звука могла прийти модерация.
        if !self.is_current(speech) {
            return false;
        }
        self.speaking = true;
        true
    }

    fn prefetch_next(&mut self) {
        if let Some(next) = self.pending.front_mut() {
            let item = next.speech.clone();
            let params = voice_params(&self.settings);
            next.prefetch = Some(tokio::spawn(async move { item.synthesize(params).await }));
        }
    }

    fn finish(&mut self, speech: &Arc<Speech>, played: bool) -> Option<(Arc<Notify>, Duration)> {
        if !self.is_current(speech) {
            return None;
        }
        self.current = None;
        self.speaking = false;
        if !played {
            self.skipped += 1;
            log::error!("TTS: ошибка синтеза или воспроизведения");
            return None;
        }
        if self.settings.pause_ms == 0 {
            return None;
        }
        let pause = Arc::new(Notify::new());
        self.pause = Some(pause.clone());
        Some((pause, Duration::from_millis(self.settings.pause_ms)))
    }
}

/// Состояние озвучки. В блокировке нет ожиданий синтеза, звука или таймеров.
#[derive(Default)]
pub struct TtsState {
    queue: Mutex<Queue>,
    notify: Notify,
}

impl TtsState {
    fn update<T>(&self, app: &AppHandle, operation: impl FnOnce(&mut Queue) -> T) -> T {
        let mut q = self.queue.lock().unwrap_or_else(|e| e.into_inner());
        let before = q.status();
        let result = operation(&mut q);
        let after = q.status();
        // Сохраняем порядок событий при одновременных командах и сообщениях.
        if before != after {
            let _ = app.emit("tts-status", after);
        }
        result
    }

    /// Пропустить только текущий синтез или воспроизведение.
    pub fn skip(&self, app: &AppHandle) {
        self.update(app, Queue::skip);
    }

    /// Остановить звук и синтез, очистить очередь и сбросить счётчик пропусков.
    pub fn stop_all(&self, app: &AppHandle) {
        self.update(app, Queue::stop_all);
    }

    /// Применить настройки и одновременно остановить озвучку при выключении.
    pub fn set_settings(&self, app: &AppHandle, settings: TtsSettings) {
        self.update(app, |q| q.set_settings(settings));
    }
}

/// Статус озвучки для интерфейса.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct TtsStatusPayload {
    pub is_speaking: bool,
    pub queue_size: usize,
    pub skipped: usize,
}

/// Удалить одно сообщение из озвучки при модерации.
pub fn cancel_message(app: &AppHandle, platform: &str, channel: &str, msg_id: &str) {
    app.state::<TtsState>()
        .update(app, |q| q.delete_message(platform, channel, msg_id));
}

/// Снять с озвучки сообщения заблокированного пользователя в одном канале.
pub fn cancel_user(app: &AppHandle, platform: &str, channel: &str, username: &str) {
    let username = username.to_lowercase();
    app.state::<TtsState>().update(app, |q| {
        q.cancel_matching(|s| s.in_channel(platform, channel) && s.username == username);
    });
}

/// Снять с озвучки все сообщения одного канала.
pub fn cancel_channel(app: &AppHandle, platform: &str, channel: &str) {
    app.state::<TtsState>().update(app, |q| {
        q.cancel_matching(|s| s.in_channel(platform, channel));
    });
}

/// Регистрируем запись синхронно: последующее удаление или очистка уже видит её.
pub fn try_enqueue(app: &AppHandle, msg: &ChatMessage) {
    let state = app.state::<TtsState>();
    if state.update(app, |q| q.enqueue(msg)) {
        state.notify.notify_one();
    }
}

#[derive(PartialEq, Eq)]
enum AuthorRule {
    Allow,
    Block,
    Filter,
}

// Одинаковый приоритет списков для новых сообщений и уже принятых фраз.
fn author_rule(settings: &TtsSettings, username_lower: &str) -> AuthorRule {
    let listed = |list: &[String]| {
        list.iter()
            .any(|name| name.to_lowercase() == username_lower)
    };
    if listed(&settings.whitelist) {
        AuthorRule::Allow
    } else if listed(&settings.blacklist) {
        AuthorRule::Block
    } else {
        AuthorRule::Filter
    }
}

fn filtered_text(msg: &ChatMessage, s: &TtsSettings) -> Option<String> {
    if !s.enabled {
        return None;
    }
    match msg.event_type.as_deref() {
        None | Some("action") => {}
        Some("highlighted") if s.read_highlighted => {}
        _ => return None,
    }

    let rule = author_rule(s, &msg.username.to_lowercase());
    if rule == AuthorRule::Block {
        return None;
    }
    if rule == AuthorRule::Filter {
        // Ключевые слова
        if s.use_keywords {
            let has_keyword = s
                .keywords
                .iter()
                .any(|kw| msg.message.starts_with(kw.as_str()));
            if !has_keyword {
                return None;
            }
        }

        // Фильтр ответов (независимый от read_all)
        if !s.read_replies && msg.reply_to.is_some() {
            return None;
        }

        // Фильтр по ролям
        if !s.read_all {
            let has_badge = |id: &str| msg.badges.iter().any(|b| b.id == id);

            let should_read = (s.read_subscribers && has_badge("subscriber"))
                || (s.read_vip && has_badge("vip"))
                || (s.read_moderators && (has_badge("moderator") || has_badge("broadcaster")));

            if !should_read {
                return None;
            }
        }

        // Фильтр слов
        let msg_lower = msg.message.to_lowercase();
        if s.word_filter
            .iter()
            .any(|w| !w.is_empty() && msg_lower.contains(&w.to_lowercase()))
        {
            return None;
        }
    }

    let text = prepare_text(msg, s);
    (!text.trim().is_empty()).then_some(text)
}

/// Подготовить текст сообщения для озвучки.
fn prepare_text(msg: &ChatMessage, settings: &TtsSettings) -> String {
    let mut body = msg.message.as_str();

    // Удалить ключевые слова из начала текста
    if settings.use_keywords && settings.strip_keywords {
        for kw in &settings.keywords {
            if let Some(tail) = body.strip_prefix(kw.as_str()) {
                body = tail.trim_start();
                break;
            }
        }
    }

    // Удалить эмоуты (по позициям). GIF вырезаем всегда: их «текст» — это
    // служебное описание вида "[Y A Y Yes GIF by ...]", читать его бессмысленно.
    let strip_emotes = !settings.read_emotes;
    let has_gif = msg.emotes.iter().any(|e| e.is_gif);
    let mut text = if !msg.emotes.is_empty() && (strip_emotes || has_gif) {
        // Границы эмоутов заданы в символах исходного сообщения, включая
        // команду и все пробелы между ней и началом текста.
        let prefix_bytes = msg.message.len() - body.len();
        let prefix_chars = msg.message[..prefix_bytes].chars().count();
        let mut result = String::with_capacity(body.len());
        for (index, ch) in body.chars().enumerate() {
            let ch_idx = prefix_chars + index;
            let is_stripped = msg
                .emotes
                .iter()
                .filter(|e| strip_emotes || e.is_gif)
                .any(|e| ch_idx >= e.start && ch_idx <= e.end);
            if !is_stripped {
                result.push(ch);
            } else if !result.ends_with(' ') {
                result.push(' ');
            }
        }
        result
    } else {
        body.to_owned()
    };

    // Удалить ссылки
    if !settings.read_links {
        text = remove_urls(&text);
    }

    // Удалить игнорируемые символы/слова
    for symbol in &settings.ignore_symbols {
        if !symbol.is_empty() {
            text = text.replace(symbol.as_str(), "");
        }
    }

    // Обрезать по длине
    if settings.max_message_length > 0 {
        let chars: Vec<char> = text.chars().collect();
        if chars.len() > settings.max_message_length {
            text = chars[..settings.max_message_length].iter().collect();
        }
    }

    // Убрать лишние пробелы
    text = text.split_whitespace().collect::<Vec<&str>>().join(" ");

    // Добавить имя пользователя (связка по языку интерфейса)
    if settings.read_usernames && !text.is_empty() {
        let verb = if settings.language == "en" {
            "said"
        } else {
            "сказал"
        };
        text = format!("{} {}: {}", msg.display_name, verb, text);
    }

    text
}

/// Удалить URL-ы из текста.
fn remove_urls(text: &str) -> String {
    text.split_whitespace()
        .filter(|word| {
            !word.starts_with("http://")
                && !word.starts_with("https://")
                && !word.starts_with("www.")
        })
        .collect::<Vec<&str>>()
        .join(" ")
}

/// Параметры синтеза, прочитанные из настроек.
struct VoiceParams {
    engine: String,
    voice: String,
    windows_voice: String,
    language: String,
    rate: i32,
    volume: i32,
}

fn voice_params(s: &TtsSettings) -> VoiceParams {
    let voice = if s.voice.starts_with("random") {
        // "random-ru" → фильтр по "ru-", "random-en" → по "en-", "random" → все
        let lang_prefix = s.voice.strip_prefix("random-").unwrap_or("");
        let voices: Vec<&str> = AVAILABLE_VOICES
            .iter()
            .filter(|(v, _)| lang_prefix.is_empty() || v.starts_with(lang_prefix))
            .map(|(v, _)| *v)
            .collect();
        let mut rng = rand::thread_rng();
        voices
            .choose(&mut rng)
            .unwrap_or(&"ru-RU-DmitryNeural")
            .to_string()
    } else {
        s.voice.clone()
    };
    VoiceParams {
        engine: s.engine.clone(),
        voice,
        windows_voice: s.windows_voice.clone(),
        language: s.language.clone(),
        rate: s.rate,
        volume: s.volume,
    }
}

/// Синтезировать выбранным движком (edge / windows).
async fn synthesize_engine(p: &VoiceParams, text: &str) -> Result<Vec<u8>, String> {
    if p.engine == "windows" {
        windows::synthesize(text, &p.windows_voice, &p.language, p.rate, p.volume).await
    } else {
        edge::synthesize(text, &p.voice, p.rate, p.volume).await
    }
}

/// Синтез с одним повтором при ошибке (сетевые сбои Edge TTS не должны
/// приводить к потере сообщения).
async fn synthesize_with_retry(p: &VoiceParams, text: &str) -> Result<Vec<u8>, String> {
    match synthesize_engine(p, text).await {
        Ok(data) => Ok(data),
        Err(reason) => {
            if p.engine == "windows" {
                log::warn!("Windows TTS: ошибка синтеза, повтор через 500 мс");
            } else {
                // Клиент Edge возвращает только категорию сбоя, включая HTTP 403/429.
                log::warn!("Синтез Edge TTS: {reason}, повтор через 500 мс");
            }
            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
            synthesize_engine(p, text).await
        }
    }
}

struct Playback {
    audio: Vec<u8>,
    cancelled: watch::Receiver<bool>,
    done: oneshot::Sender<bool>,
}

// OutputStream остаётся в одном потоке. Если устройство недоступно, завершаем
// конкретную фразу с ошибкой и пробуем открыть устройство при следующем запросе.
fn player_loop(receiver: std::sync::mpsc::Receiver<Playback>) {
    let mut player = None;
    for request in receiver {
        if *request.cancelled.borrow() {
            let _ = request.done.send(false);
            continue;
        }
        let output = match player.take() {
            Some(output) => output,
            None => match player::TtsPlayer::new() {
                Ok(output) => output,
                Err(_) => {
                    log::error!("TTS: аудиоустройство недоступно");
                    let _ = request.done.send(false);
                    continue;
                }
            },
        };
        let result = output.play(request.audio, request.cancelled);
        if result.is_ok() {
            player = Some(output);
        } else {
            log::error!("TTS: ошибка проигрывателя");
        }
        let _ = request.done.send(result.unwrap_or(false));
    }
}

async fn play(player: &std::sync::mpsc::Sender<Playback>, speech: &Speech, audio: Vec<u8>) -> bool {
    let (done, result) = oneshot::channel();
    let request = Playback {
        audio,
        cancelled: speech.cancelled.subscribe(),
        done,
    };
    if player.send(request).is_err() {
        log::error!("TTS: поток проигрывателя завершён");
        return false;
    }
    result.await.unwrap_or(false)
}

/// Запустить обработчик очереди и отдельный поток вывода звука.
pub fn start_tts_processor(app: AppHandle) {
    let (player, receiver) = std::sync::mpsc::channel();
    std::thread::spawn(move || player_loop(receiver));

    tauri::async_runtime::spawn(async move {
        let state = app.state::<TtsState>();
        loop {
            let Some(Pending { speech, prefetch }) = state.update(&app, Queue::begin) else {
                state.notify.notified().await;
                continue;
            };

            let audio = if let Some(task) = prefetch {
                task.await.unwrap_or(Err(()))
            } else {
                let params = state.update(&app, |q| voice_params(&q.settings));
                speech.synthesize(params).await
            };

            let played = if let Ok(bytes) = audio {
                let active = state.update(&app, |q| {
                    if !q.begin_playback(&speech) {
                        return false;
                    }
                    q.prefetch_next();
                    true
                });
                active && play(&player, &speech, bytes).await
            } else {
                false
            };
            let pause = state.update(&app, |q| q.finish(&speech, played));
            if let Some((interrupt, duration)) = pause {
                tokio::select! {
                    _ = tokio::time::sleep(duration) => {}
                    _ = interrupt.notified() => {}
                }
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn enabled_queue() -> Queue {
        let mut q = Queue::default();
        q.settings.enabled = true;
        q
    }

    fn message(id: &str) -> ChatMessage {
        ChatMessage {
            id: id.into(),
            platform: Platform::Twitch,
            channel: "channel".into(),
            username: "user".into(),
            display_name: "User".into(),
            message: "same text".into(),
            timestamp: 0,
            badges: vec![],
            emotes: vec![],
            color: None,
            reply_to: None,
            reply_text: None,
            reply_id: None,
            reply_username: None,
            event_type: None,
            system_message: None,
        }
    }

    #[tokio::test]
    async fn skip_interrupts_only_current_and_keeps_prefetched_audio() {
        let mut q = enabled_queue();
        q.enqueue(&message("one"));
        q.enqueue(&message("two"));
        let first = q.begin().unwrap().speech;
        assert!(q.begin_playback(&first));
        q.pending[0].prefetch = Some(tokio::spawn(async { Ok(vec![42]) }));
        assert_eq!(q.status().queue_size, 1);
        q.skip();
        q.skip();
        assert!(*first.cancelled.borrow());
        assert!(!q.status().is_speaking);
        assert!(q.finish(&first, false).is_none());
        let next = q.begin().unwrap();
        assert_eq!(next.speech.id, "two");
        assert!(!*next.speech.cancelled.borrow());
        assert_eq!(next.prefetch.unwrap().await.unwrap().unwrap(), vec![42]);
        assert_eq!(q.status().skipped, 0);
    }

    #[tokio::test]
    async fn cancelled_synthesis_stops_waiting_and_late_result_is_ignored() {
        let mut q = enabled_queue();
        q.enqueue(&message("same-id"));
        let old = q.begin().unwrap().speech;
        let work = old.cancellable(std::future::pending());
        tokio::pin!(work);
        assert!(futures_util::poll!(&mut work).is_pending());
        q.skip();
        assert!(matches!(
            futures_util::poll!(&mut work),
            std::task::Poll::Ready(Err(()))
        ));
        q.enqueue(&message("same-id"));
        let fresh = q.begin().unwrap().speech;
        assert!(!q.begin_playback(&old));
        assert!(q.finish(&old, false).is_none());
        assert!(q.begin_playback(&fresh));
        assert!(q.status().is_speaking);
        assert_eq!(q.status().skipped, 0);
    }

    #[test]
    fn idle_skip_and_skip_in_pause_do_not_drop_next() {
        let mut q = enabled_queue();
        q.skip();
        q.enqueue(&message("one"));
        q.skip();
        assert_eq!(q.status().queue_size, 1);
        assert!(!q.status().is_speaking);
        let first = q.begin().unwrap().speech;
        assert!(q.begin_playback(&first));
        assert!(q.finish(&first, true).is_some());
        q.enqueue(&message("two"));
        q.skip();
        let second = q.begin().unwrap().speech;
        assert!(q.begin_playback(&second));
        assert!(!*second.cancelled.borrow());
    }

    #[test]
    fn stop_removes_current_and_pending_without_losing_new_messages() {
        let mut q = enabled_queue();
        q.skipped = 4;
        q.enqueue(&message("one"));
        q.enqueue(&message("two"));
        let active = q.begin().unwrap().speech;
        let waiting = q.pending[0].speech.clone();
        assert!(q.begin_playback(&active));
        q.stop_all();
        assert!(*active.cancelled.borrow());
        assert!(*waiting.cancelled.borrow());
        assert_eq!(q.status(), Queue::default().status());
        q.enqueue(&message("three"));
        q.finish(&active, false);
        assert_eq!(q.begin().unwrap().speech.id, "three");
    }

    #[test]
    fn disabling_cancels_audio_and_reenabling_accepts_first_message() {
        let mut q = enabled_queue();
        q.enqueue(&message("one"));
        let active = q.begin().unwrap().speech;
        q.begin_playback(&active);
        q.enqueue(&message("two"));
        q.set_settings(TtsSettings::default());
        assert!(*active.cancelled.borrow());
        assert_eq!(q.status().queue_size, 0);
        assert!(!q.enqueue(&message("disabled")));
        q.set_settings(enabled_queue().settings);
        assert!(q.enqueue(&message("three")));
        assert!(!*q.begin().unwrap().speech.cancelled.borrow());
    }

    #[tokio::test]
    async fn blacklist_stops_only_that_author_including_prefetch() {
        let mut q = enabled_queue();
        q.enqueue(&message("active"));
        q.enqueue(&message("prefetch"));
        q.enqueue(&ChatMessage {
            username: "other".into(),
            ..message("keep")
        });
        q.enqueue(&message("waiting"));
        let active = q.begin().unwrap().speech;
        assert!(q.begin_playback(&active));
        let prefetched = q.pending[0].speech.clone();
        let waiting = q.pending[2].speech.clone();
        let work = prefetched.cancellable(std::future::pending());
        tokio::pin!(work);
        assert!(futures_util::poll!(&mut work).is_pending());

        let mut settings = q.settings.clone();
        settings.blacklist.push("UsEr".into());
        q.set_settings(settings);
        assert!(*active.cancelled.borrow());
        assert!(*waiting.cancelled.borrow());
        assert!(matches!(
            futures_util::poll!(&mut work),
            std::task::Poll::Ready(Err(()))
        ));
        assert!(!q.status().is_speaking);
        assert_eq!(q.status().queue_size, 1);
        assert!(q.finish(&active, false).is_none());
        assert_eq!(q.status().skipped, 0);
        assert!(!q.enqueue(&message("blocked")));
        let next = q.begin().unwrap().speech;
        assert_eq!(next.id, "keep");
        assert!(q.begin_playback(&next));
        q.set_settings(enabled_queue().settings);
        assert!(!*next.cancelled.borrow());
        assert!(!q.enqueue(&message("prefetch")));
        assert!(q.enqueue(&message("new")));
        assert_eq!(q.pending.len(), 1);
    }

    #[test]
    fn whitelist_wins_until_removed_even_during_synthesis() {
        let mut q = enabled_queue();
        q.enqueue(&message("active"));
        let active = q.begin().unwrap().speech;
        let mut settings = q.settings.clone();
        settings.blacklist.push("USER".into());
        settings.whitelist.push("User".into());
        q.set_settings(settings.clone());
        assert!(!*active.cancelled.borrow());
        assert!(q.enqueue(&message("allowed")));
        settings.whitelist.clear();
        q.set_settings(settings);
        assert!(*active.cancelled.borrow());
        assert!(!q.begin_playback(&active));
        assert!(!q.enqueue(&message("blocked")));
        assert_eq!(q.status().queue_size, 0);
    }

    fn emote(start: usize, end: usize, is_gif: bool) -> crate::chat::message::EmoteRef {
        crate::chat::message::EmoteRef {
            id: "25".into(),
            code: if is_gif { "[GIF]" } else { "Kappa" }.into(),
            url: String::new(),
            start,
            end,
            is_gif,
        }
    }

    #[test]
    fn stripping_keyword_keeps_original_emote_positions() {
        let mut settings = TtsSettings {
            enabled: true,
            read_usernames: false,
            use_keywords: true,
            keywords: vec!["!tts".into(), "!скажи".into()],
            ..TtsSettings::default()
        };
        let mut msg = message("trigger");
        msg.message = "!tts Kappa привет".into();
        msg.emotes = vec![emote(5, 9, false)];
        assert_eq!(filtered_text(&msg, &settings).as_deref(), Some("привет"));
        msg.message = "!tts Kappa".into();
        assert_eq!(filtered_text(&msg, &settings), None);

        msg.message = "!скажи   🐱 Kappa мир [GIF] да".into();
        msg.emotes = vec![emote(11, 15, false), emote(21, 25, true)];
        assert_eq!(prepare_text(&msg, &settings), "🐱 мир да");
        settings.read_emotes = true;
        assert_eq!(prepare_text(&msg, &settings), "🐱 Kappa мир да");
        settings.strip_keywords = false;
        assert_eq!(prepare_text(&msg, &settings), "!скажи 🐱 Kappa мир да");
    }

    #[test]
    fn redelivery_does_not_duplicate_current_or_evict_another_message() {
        let mut q = enabled_queue();
        q.settings.max_queue_size = 1;
        assert!(q.enqueue(&message("one")));
        let _active = q.begin().unwrap();
        assert!(q.enqueue(&message("two")));
        assert!(!q.enqueue(&message("one")));
        assert!(!q.enqueue(&message("two")));
        assert_eq!(q.pending.front().unwrap().speech.id, "two");
        assert_eq!(q.status().skipped, 0);
    }

    #[test]
    fn early_and_repeated_delivery_after_deletion_stays_silent() {
        let mut q = enabled_queue();
        q.delete_message("twitch", "#CHANNEL", "before");
        assert!(!q.enqueue(&message("before")));
        assert!(q.enqueue(&message("after")));
        q.delete_message("twitch", "channel", "after");
        assert!(!q.enqueue(&message("after")));
        assert!(q.pending.is_empty());
        assert!(q.enqueue(&ChatMessage {
            platform: Platform::Kick,
            ..message("after")
        }));
    }

    #[test]
    fn moderation_is_scoped_to_the_channel_and_platform() {
        let mut q = enabled_queue();
        q.enqueue(&message("target"));
        q.enqueue(&message("same-user"));
        q.enqueue(&ChatMessage {
            username: "other".into(),
            ..message("other-user")
        });
        q.enqueue(&ChatMessage {
            platform: Platform::Kick,
            ..message("target")
        });
        q.enqueue(&ChatMessage {
            channel: "other".into(),
            ..message("target")
        });
        let active = q.begin().unwrap().speech;
        assert!(q.begin_playback(&active));
        q.cancel_matching(|s| s.in_channel("twitch", "#CHANNEL") && s.id == "target");
        assert!(*active.cancelled.borrow());
        assert_eq!(q.pending.len(), 4);
        q.cancel_matching(|s| s.in_channel("twitch", "channel") && s.username == "user");
        assert!(!q.enqueue(&message("same-user")));
        assert_eq!(q.pending.len(), 3);
        assert_eq!(q.pending[0].speech.id, "other-user");
        q.cancel_matching(|s| s.in_channel("twitch", "channel"));
        assert_eq!(q.pending.len(), 2);
        assert!(q.pending[0].speech.in_channel("kick", "channel"));
        assert!(q.pending[1].speech.in_channel("twitch", "other"));
    }

    #[test]
    fn overflow_cancels_oldest_waiting_message_only() {
        let mut q = enabled_queue();
        q.settings.max_queue_size = 1;
        q.enqueue(&message("one"));
        let active = q.begin().unwrap().speech;
        q.enqueue(&message("two"));
        let oldest = q.pending[0].speech.clone();
        q.enqueue(&message("three"));
        assert!(!*active.cancelled.borrow());
        assert!(*oldest.cancelled.borrow());
        assert_eq!(q.pending[0].speech.id, "three");
        assert_eq!(q.status().skipped, 1);
    }

    #[tokio::test]
    async fn failed_audio_channel_resets_status_and_accepts_more_messages() {
        let mut q = enabled_queue();
        q.enqueue(&message("one"));
        let first = q.begin().unwrap().speech;
        assert!(q.begin_playback(&first));
        let (tx, rx) = std::sync::mpsc::channel();
        drop(rx);
        let played = play(&tx, &first, vec![]).await;
        assert!(!played);
        q.finish(&first, played);
        assert!(!q.status().is_speaking);
        assert_eq!(q.status().skipped, 1);
        assert!(q.enqueue(&message("two")));
        assert_eq!(q.begin().unwrap().speech.id, "two");
    }
}
