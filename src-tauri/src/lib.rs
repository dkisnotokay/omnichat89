//! Основной модуль бэкенда Omnichat89.
//!
//! Здесь настраивается Tauri-приложение: регистрируются команды (invoke),
//! плагины, state и обработчики событий.
//!
//! Модули:
//! - `chat` — подключение к чатам (Twitch, Kick), авторизация, бейджи
//! - `tts` — Edge TTS синтез речи, очередь, воспроизведение
//! - `config` — персистенция настроек (config.json)

mod chat;
mod config;
mod diagnostics;
mod fonts;
pub mod overlay;
mod tts;

use chat::auth::{AuthSuccessPayload, TwitchAuth};
use chat::kick::KickState;
use chat::twitch::TwitchState;
use config::ConfigState;
use std::sync::Arc;
use tauri::image::Image;
use tauri::menu::{CheckMenuItem, CheckMenuItemBuilder, MenuBuilder, MenuItem, MenuItemBuilder, PredefinedMenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{Emitter, Manager};
use tokio::sync::Mutex;

/// Managed state для доступа к пунктам меню трея (синхронизация галочек и языка).
pub struct TrayMenuState {
    pub show_hide: MenuItem<tauri::Wry>,
    pub tts_check: CheckMenuItem<tauri::Wry>,
    pub aot_check: CheckMenuItem<tauri::Wry>,
    pub quit: MenuItem<tauri::Wry>,
}

// ═══════════════════════════════════════════════════════════
// Команды чата
// ═══════════════════════════════════════════════════════════

// Дождаться выхода старого обработчика, чтобы он не поставил реплику в очередь
// после отключения и не прислал статус в уже открытый другой канал.
async fn stop_task(slot: &Mutex<Option<tokio::task::JoinHandle<()>>>) {
    let task = slot.lock().await.take();
    if let Some(task) = task {
        task.abort();
        let _ = task.await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn disconnect_waits_for_pending_work_to_be_dropped_and_can_repeat() {
        let (sender, mut receiver) = tokio::sync::oneshot::channel::<()>();
        let worker = tokio::spawn(async move {
            std::future::pending::<()>().await;
            let _ = sender.send(());
        });
        let slot = Mutex::new(Some(worker));
        stop_task(&slot).await;
        assert_eq!(receiver.try_recv(), Err(tokio::sync::oneshot::error::TryRecvError::Closed));
        stop_task(&slot).await;
        assert!(slot.lock().await.is_none());
    }
}

/// Подключиться к Twitch каналу.
/// Вызывается из frontend: `invoke("connect_twitch", { channel: "channelname" })`
///
/// Запускает фоновую задачу, которая слушает IRC и отправляет
/// сообщения во frontend через event `chat-message`.
/// Если авторизованы — подключается под аккаунтом и загружает бейджи.
#[tauri::command]
async fn connect_twitch(
    channel: String,
    app_handle: tauri::AppHandle,
    state: tauri::State<'_, TwitchState>,
    auth_state: tauri::State<'_, TwitchAuth>,
) -> Result<(), String> {
    // Если уже подключены — останавливаем предыдущую задачу
    state.should_stop.store(true, std::sync::atomic::Ordering::Relaxed);
    stop_task(&state.task_handle).await;

    // Обновляем текущий канал
    *state.current_channel.lock().await = Some(channel.clone());

    // Получаем токен и user info (если авторизованы)
    let token = auth_state.access_token.lock().await.clone();
    let user_login = auth_state
        .user_info
        .lock()
        .await
        .as_ref()
        .map(|u| u.login.clone());

    // Если авторизованы — загружаем бейджи для канала
    if let Some(ref tok) = token {
        let channel_clone = channel.clone();
        let app_clone = app_handle.clone();
        let tok_clone = tok.clone();
        tokio::spawn(async move {
            match chat::badges::get_user_id(&tok_clone, &channel_clone).await {
                Ok(broadcaster_id) => {
                    match chat::badges::fetch_badges(&tok_clone, &broadcaster_id).await {
                        Ok(badge_map) => {
                            let _ = app_clone.emit("badge-map-loaded", &badge_map);
                            log::info!("Badge map отправлен во frontend");
                            // Сохраняем в overlay state для resolving badge URL в OBS
                            if let Some(ov) = app_clone.try_state::<overlay::OverlayState>() {
                                *ov.badge_map.lock().await = badge_map;
                            }
                        }
                        Err(e) => log::error!("Ошибка загрузки бейджей: {}", e),
                    }
                }
                Err(e) => log::error!("Ошибка получения broadcaster ID: {}", e),
            }
        });
    }

    // Клонируем Arc для фоновой задачи
    let should_stop = Arc::clone(&state.should_stop);

    // Запускаем опрос числа зрителей (предыдущий — останавливаем)
    stop_task(&state.viewer_task).await;
    *state.viewer_task.lock().await = Some(chat::viewers::spawn_twitch_poller(
        app_handle.clone(),
        channel.clone(),
    ));

    // Запускаем чтение чата в фоновой задаче
    let handle = tokio::spawn(async move {
        chat::twitch::connect_and_listen(channel, app_handle, should_stop, token, user_login)
            .await;
    });
    *state.task_handle.lock().await = Some(handle);

    Ok(())
}

/// Отключиться от Twitch канала.
/// Вызывается из frontend: `invoke("disconnect_twitch")`
#[tauri::command]
async fn disconnect_twitch(
    app_handle: tauri::AppHandle,
    state: tauri::State<'_, TwitchState>,
) -> Result<(), String> {
    state.should_stop.store(true, std::sync::atomic::Ordering::Relaxed);
    stop_task(&state.task_handle).await;
    stop_task(&state.viewer_task).await;
    if let Some(channel) = state.current_channel.lock().await.take() {
        tts::cancel_channel(&app_handle, "twitch", &channel);
    }
    chat::viewers::emit_viewers(&app_handle, "twitch", None);
    Ok(())
}

/// Запустить OAuth авторизацию Twitch.
/// Открывает браузер для авторизации. Результат приходит через event `twitch-auth-success`.
#[tauri::command]
async fn start_twitch_oauth(
    app_handle: tauri::AppHandle,
    auth_state: tauri::State<'_, TwitchAuth>,
) -> Result<(), String> {
    // Генерируем CSRF state
    let state = format!("{:032x}", rand::random::<u128>());
    *auth_state.oauth_state.lock().await = Some(state.clone());

    let app_clone = app_handle.clone();

    tokio::spawn(async move {
        match chat::auth::start_oauth_flow(&state).await {
            Ok(token) => {
                // Валидируем токен
                match chat::auth::validate_token(&token).await {
                    Ok(user_info) => {
                        // Сохраняем в state
                        let auth: tauri::State<TwitchAuth> = app_clone.state();
                        *auth.access_token.lock().await = Some(token.clone());
                        *auth.user_info.lock().await = Some(user_info.clone());

                        // Сохраняем токен в файл
                        {
                            let path = auth.token_path.lock().await;
                            if let Some(ref p) = *path {
                                let _ = chat::auth::save_token_to_file(p, &token);
                            }
                        }

                        // Уведомляем frontend (без токена — только user info)
                        let payload = AuthSuccessPayload {
                            login: user_info.login.clone(),
                            display_name: user_info.display_name.clone(),
                            user_id: user_info.user_id.clone(),
                        };
                        let _ = app_clone.emit("twitch-auth-success", &payload);
                        log::info!("Twitch OAuth успешно: {}", user_info.login);
                    }
                    Err(e) => {
                        log::error!("Ошибка валидации токена: {}", e);
                        let _ = app_clone.emit("twitch-auth-error", &e);
                    }
                }
            }
            Err(e) => {
                log::error!("Ошибка OAuth: {}", e);
                let _ = app_clone.emit("twitch-auth-error", &e);
            }
        }
    });

    Ok(())
}

/// Проверить сохранённую авторизацию Twitch (загружает токен из файла, валидирует).
/// Вызывается при старте frontend вместо передачи токена из localStorage.
#[tauri::command]
async fn check_twitch_auth(
    app_handle: tauri::AppHandle,
    auth_state: tauri::State<'_, TwitchAuth>,
) -> Result<Option<chat::auth::TwitchUserInfo>, String> {
    // Загружаем токен из файла
    let token = {
        let path = auth_state.token_path.lock().await;
        match &*path {
            Some(p) => chat::auth::load_token_from_file(p),
            None => None,
        }
    };

    let token = match token {
        Some(t) => t,
        None => return Ok(None),
    };

    // Предварительная проверка формата (только alnum, 20-50 символов)
    if token.len() < 20 || token.len() > 50 || !token.chars().all(|c| c.is_ascii_alphanumeric()) {
        // Повреждённый файл — удаляем
        let path = auth_state.token_path.lock().await;
        if let Some(ref p) = *path {
            chat::auth::delete_token_file(p);
        }
        return Ok(None);
    }

    // Валидируем через Twitch API
    match chat::auth::validate_token(&token).await {
        Ok(user_info) => {
            *auth_state.access_token.lock().await = Some(token);
            *auth_state.user_info.lock().await = Some(user_info.clone());

            let payload = AuthSuccessPayload {
                login: user_info.login.clone(),
                display_name: user_info.display_name.clone(),
                user_id: user_info.user_id.clone(),
            };
            let _ = app_handle.emit("twitch-auth-success", &payload);
            Ok(Some(user_info))
        }
        Err(_) => {
            // Токен невалиден — удаляем файл
            let path = auth_state.token_path.lock().await;
            if let Some(ref p) = *path {
                chat::auth::delete_token_file(p);
            }
            Ok(None)
        }
    }
}

/// Выйти из Twitch аккаунта.
#[tauri::command]
async fn logout_twitch(
    app_handle: tauri::AppHandle,
    auth_state: tauri::State<'_, TwitchAuth>,
) -> Result<(), String> {
    // Отзываем токен
    if let Some(token) = auth_state.access_token.lock().await.take() {
        let _ = chat::auth::revoke_token(&token).await;
    }
    *auth_state.user_info.lock().await = None;

    // Удаляем файл токена
    {
        let path = auth_state.token_path.lock().await;
        if let Some(ref p) = *path {
            chat::auth::delete_token_file(p);
        }
    }

    // Очищаем badge map везде (возврат к emoji-фолбэку)
    if let Some(ov) = app_handle.try_state::<overlay::OverlayState>() {
        ov.badge_map.lock().await.clear();
    }
    let empty_map: chat::badges::BadgeMap = Default::default();
    let _ = app_handle.emit("badge-map-loaded", &empty_map);

    Ok(())
}

/// Подключиться к Kick каналу.
/// Вызывается из frontend: `invoke("connect_kick", { channel: "channelname" })`
#[tauri::command]
async fn connect_kick(
    channel: String,
    app_handle: tauri::AppHandle,
    state: tauri::State<'_, KickState>,
) -> Result<(), String> {
    // Если уже подключены — останавливаем предыдущую задачу
    state.should_stop.store(true, std::sync::atomic::Ordering::Relaxed);
    stop_task(&state.task_handle).await;

    // Обновляем текущий канал
    *state.current_channel.lock().await = Some(channel.clone());

    // Старый опрос нужно остановить, даже если API нового канала недоступен.
    stop_task(&state.viewer_task).await;
    let viewer_task = Arc::clone(&state.viewer_task);
    let should_stop = Arc::clone(&state.should_stop);

    // Запрос ID тоже отменяется кнопкой отключения, даже если API не отвечает.
    let handle = tokio::spawn(async move {
        let (chatroom_id, kick_channel_id) = match chat::kick::fetch_chatroom_id(&channel).await {
            Ok(ids) => ids,
            Err(error) => {
                let _ = app_handle.emit("kick-chat-error", error);
                return;
            }
        };
        let mut poller = viewer_task.lock().await;
        *poller = Some(chat::viewers::spawn_kick_poller(app_handle.clone(), channel.clone()));
        drop(poller);
        chat::kick::connect_and_listen(
            channel,
            chatroom_id,
            kick_channel_id,
            app_handle,
            should_stop,
        )
        .await;
    });
    *state.task_handle.lock().await = Some(handle);

    Ok(())
}

/// Отключиться от Kick канала.
#[tauri::command]
async fn disconnect_kick(
    app_handle: tauri::AppHandle,
    state: tauri::State<'_, KickState>,
) -> Result<(), String> {
    state.should_stop.store(true, std::sync::atomic::Ordering::Relaxed);
    stop_task(&state.task_handle).await;
    stop_task(&state.viewer_task).await;
    if let Some(channel) = state.current_channel.lock().await.take() {
        tts::cancel_channel(&app_handle, "kick", &channel);
    }
    chat::viewers::emit_viewers(&app_handle, "kick", None);
    Ok(())
}

/// Очистить чат в OBS overlay.
/// Вызывается из frontend при очистке сообщений.
#[tauri::command]
async fn clear_overlay_chat(app_handle: tauri::AppHandle) -> Result<(), String> {
    if let Some(overlay) = app_handle.try_state::<overlay::OverlayState>() {
        overlay.command_tx.send("clear".to_string());
    }
    Ok(())
}

// ═══════════════════════════════════════════════════════════
// Команды настроек
// ═══════════════════════════════════════════════════════════

/// Загрузить настройки (при старте frontend).
/// Возвращает текущие AppSettings из памяти (загружены из config.json при запуске).
#[tauri::command]
async fn load_settings(
    config_state: tauri::State<'_, ConfigState>,
) -> Result<config::AppSettings, String> {
    let settings = config_state.settings.lock().await;
    Ok(settings.clone())
}

/// Сохранить настройки (при каждом изменении во frontend).
/// Обновляет config.json, TTS state, галочки трея и рассылает всем окнам.
#[tauri::command]
async fn save_settings(
    new_settings: config::AppSettings,
    app_handle: tauri::AppHandle,
    config_state: tauri::State<'_, ConfigState>,
    tts_state: tauri::State<'_, tts::TtsState>,
) -> Result<(), String> {
    // 0. Валидация полей настроек
    if !(1024..=65535).contains(&new_settings.overlay_port) {
        return Err("Порт overlay должен быть в диапазоне 1024-65535".to_string());
    }

    // Clamp числовых значений в допустимые диапазоны (defense-in-depth)
    let mut new_settings = new_settings;
    new_settings.font_size = new_settings.font_size.clamp(8, 72);
    new_settings.max_messages = new_settings.max_messages.clamp(50, 5000);
    new_settings.bg_opacity = new_settings.bg_opacity.clamp(0, 100);
    new_settings.app_bg_opacity = new_settings.app_bg_opacity.clamp(0, 100);
    new_settings.tts_volume = new_settings.tts_volume.clamp(0, 100);
    new_settings.tts_rate = new_settings.tts_rate.clamp(-50, 100);
    new_settings.tts_max_queue_size = new_settings.tts_max_queue_size.clamp(1, 100);
    new_settings.tts_pause_ms = new_settings.tts_pause_ms.clamp(0, 5000);
    new_settings.tts_max_message_length = new_settings.tts_max_message_length.clamp(10, 500);

    // Валидация цветов (hex формат #RRGGBB)
    let valid_hex = |s: &str| -> bool {
        s.len() == 7
            && s.starts_with('#')
            && s[1..].chars().all(|c| c.is_ascii_hexdigit())
    };
    if !valid_hex(&new_settings.text_color) {
        new_settings.text_color = "#e0e0e0".to_string();
    }
    if !valid_hex(&new_settings.bg_color) {
        new_settings.bg_color = "#1a1a2e".to_string();
    }

    // Шрифт и эффекты: clamp + санитизация (font_family попадает в CSS overlay)
    // Насыщенность — только реально поддерживаемые веса (500 у многих шрифтов нет)
    new_settings.font_weight = match new_settings.font_weight {
        w if w < 600 => 400,
        w if w < 700 => 600,
        _ => 700,
    };
    new_settings.overlay_hide_delay = new_settings.overlay_hide_delay.min(300);
    new_settings.msg_animation_ms = new_settings.msg_animation_ms.clamp(100, 1000);
    if !["edge", "windows"].contains(&new_settings.tts_engine.as_str()) {
        new_settings.tts_engine = "edge".to_string();
    }
    new_settings.font_family = new_settings
        .font_family
        .chars()
        .filter(|c| c.is_alphanumeric() || matches!(c, ' ' | ',' | '-' | '\'' | '.'))
        .take(80)
        .collect::<String>()
        .trim()
        .to_string();
    if !["none", "outline", "shadow"].contains(&new_settings.text_effect.as_str()) {
        new_settings.text_effect = "none".to_string();
    }
    if !["none", "fade", "slide"].contains(&new_settings.msg_animation.as_str()) {
        new_settings.msg_animation = "fade".to_string();
    }

    // 1. Обновить в памяти (запоминаем старый порт для проверки)
    // Preserve overlay_secret — frontend не может его менять
    let old_overlay_port;
    {
        let mut current = config_state.settings.lock().await;
        old_overlay_port = current.overlay_port;
        new_settings.overlay_secret = current.overlay_secret.clone();
        *current = new_settings.clone();
    }

    // 2. Остановка не должна зависеть от скорости и доступности диска.
    tts_state.set_settings(&app_handle, new_settings.to_tts_settings());

    // 3. Сохранить на диск
    config::save_to_file(&config_state.config_path, &new_settings)
        .inspect_err(|_| log::error!("Не удалось сохранить настройки"))?;

    // 4. Синхронизировать трей: галочки + язык (если трей создан)
    if let Some(tray_state) = app_handle.try_state::<TrayMenuState>() {
        let _ = tray_state.tts_check.set_checked(new_settings.tts_enabled);
        let _ = tray_state.aot_check.set_checked(new_settings.always_on_top);

        // Обновить тексты меню при смене языка
        let is_en = new_settings.language == "en";
        let _ = tray_state.show_hide.set_text(if is_en { "Show/Hide" } else { "Показать/Скрыть" });
        let _ = tray_state.tts_check.set_text(if is_en { "TTS" } else { "TTS Озвучка" });
        let _ = tray_state.aot_check.set_text(if is_en { "Always on Top" } else { "Поверх окон" });
        let _ = tray_state.quit.set_text(if is_en { "Exit" } else { "Выход" });
    }

    // 5. Обновить OBS overlay (настройки + settings stream)
    if let Some(overlay) = app_handle.try_state::<overlay::OverlayState>() {
        let mut config = overlay.config_state.lock().await;
        *config = new_settings.clone();
        drop(config);
        let _ = overlay.settings_tx.send(new_settings.clone());
    }

    // 6. Рассылаем всем окнам
    let _ = app_handle.emit("settings-changed", &new_settings);

    // 7. Перезапустить overlay сервер при смене порта
    if new_settings.overlay_port != old_overlay_port {
        if let Some(overlay) = app_handle.try_state::<overlay::OverlayState>() {
            overlay::restart_overlay_server(
                overlay.inner().clone(),
                new_settings.overlay_port,
                app_handle.clone(),
            )
            .await;
        }
    }

    Ok(())
}

// ═══════════════════════════════════════════════════════════
// Команды TTS
// ═══════════════════════════════════════════════════════════

/// Пропустить текущее TTS сообщение.
#[tauri::command]
async fn tts_skip(
    app_handle: tauri::AppHandle,
    state: tauri::State<'_, tts::TtsState>,
) -> Result<(), String> {
    state.skip(&app_handle);
    Ok(())
}

/// Прервать текущую речь и удалить все ожидающие реплики.
#[tauri::command]
async fn tts_clear_queue(
    app_handle: tauri::AppHandle,
    state: tauri::State<'_, tts::TtsState>,
) -> Result<(), String> {
    state.stop_all(&app_handle);
    Ok(())
}

/// Текущий статус overlay-сервера (запускается ли он и на каком порту).
/// Нужна, потому что событие `overlay-server-status` может уйти до того,
/// как frontend успеет на него подписаться.
#[tauri::command]
async fn get_overlay_status() -> Result<Option<overlay::OverlayServerStatus>, String> {
    Ok(overlay::LAST_OVERLAY_STATUS
        .lock()
        .map_err(|e| e.to_string())?
        .clone())
}

/// Список голосов Windows для локального TTS движка.
#[tauri::command]
async fn tts_list_windows_voices() -> Result<Vec<tts::windows::WindowsVoice>, String> {
    tokio::task::spawn_blocking(tts::windows::list_voices)
        .await
        .map_err(|e| e.to_string())?
}

/// Список установленных в системе шрифтов (для выпадающего списка в настройках).
#[tauri::command]
async fn list_system_fonts() -> Result<Vec<String>, String> {
    tokio::task::spawn_blocking(fonts::list_system_fonts)
        .await
        .map_err(|e| e.to_string())?
}

// ═══════════════════════════════════════════════════════════
// System Tray
// ═══════════════════════════════════════════════════════════

/// Создать системный трей с иконкой и контекстным меню.
/// Возвращает TrayMenuState для синхронизации галочек из save_settings.
fn setup_tray(
    app: &tauri::App,
    settings: &config::AppSettings,
) -> Result<TrayMenuState, Box<dyn std::error::Error>> {
    let is_en = settings.language == "en";

    let show_hide = MenuItemBuilder::with_id(
        "show_hide",
        if is_en {
            "Show/Hide"
        } else {
            "Показать/Скрыть"
        },
    )
    .build(app)?;

    let tts_toggle = CheckMenuItemBuilder::with_id(
        "tts_toggle",
        if is_en {
            "TTS"
        } else {
            "TTS Озвучка"
        },
    )
    .checked(settings.tts_enabled)
    .build(app)?;

    let aot_toggle = CheckMenuItemBuilder::with_id(
        "aot_toggle",
        if is_en {
            "Always on Top"
        } else {
            "Поверх окон"
        },
    )
    .checked(settings.always_on_top)
    .build(app)?;

    let separator = PredefinedMenuItem::separator(app)?;

    let quit = MenuItemBuilder::with_id(
        "quit",
        if is_en { "Exit" } else { "Выход" },
    )
    .build(app)?;

    let menu = MenuBuilder::new(app)
        .items(&[&show_hide, &tts_toggle, &aot_toggle, &separator, &quit])
        .build()?;

    let icon = Image::from_bytes(include_bytes!("../icons/icon.ico"))?;

    let _tray = TrayIconBuilder::new()
        .icon(icon)
        .menu(&menu)
        .tooltip("Omnichat89")
        .on_menu_event(move |app, event| {
            match event.id().as_ref() {
                "show_hide" => {
                    if let Some(window) = app.get_webview_window("main") {
                        if window.is_visible().unwrap_or(false) {
                            let _ = window.hide();
                        } else {
                            let _ = window.show();
                            let _ = window.set_focus();
                        }
                    }
                }
                "tts_toggle" => {
                    let app = app.clone();
                    tauri::async_runtime::spawn(async move {
                        let config_state: tauri::State<ConfigState> = app.state();
                        let tts_state: tauri::State<tts::TtsState> = app.state();

                        let mut settings = config_state.settings.lock().await;
                        settings.tts_enabled = !settings.tts_enabled;
                        let new_settings = settings.clone();
                        drop(settings);

                        tts_state.set_settings(&app, new_settings.to_tts_settings());
                        if config::save_to_file(&config_state.config_path, &new_settings).is_err() {
                            log::error!("Не удалось сохранить настройки");
                        }

                        // Уведомить frontend
                        let _ = app.emit("settings-changed", &new_settings);
                    });
                }
                "aot_toggle" => {
                    let app = app.clone();
                    tauri::async_runtime::spawn(async move {
                        let config_state: tauri::State<ConfigState> = app.state();

                        let mut settings = config_state.settings.lock().await;
                        settings.always_on_top = !settings.always_on_top;
                        let new_settings = settings.clone();
                        drop(settings);

                        let _ =
                            config::save_to_file(&config_state.config_path, &new_settings);
                        let _ = app.emit("settings-changed", &new_settings);
                    });
                }
                "quit" => {
                    // Очищаем overlay перед выходом
                    if let Some(overlay) = app.try_state::<overlay::OverlayState>() {
                        overlay.command_tx.send("clear".to_string());
                    }
                    // Небольшая задержка, чтобы overlay успел получить команду
                    std::thread::sleep(std::time::Duration::from_millis(50));
                    app.exit(0);
                }
                _ => {}
            }
        })
        .on_tray_icon_event(|tray, event| {
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } = event
            {
                let app = tray.app_handle();
                if let Some(window) = app.get_webview_window("main") {
                    if window.is_visible().unwrap_or(false) {
                        let _ = window.hide();
                    } else {
                        let _ = window.show();
                        let _ = window.set_focus();
                    }
                }
            }
        })
        .build(app)?;

    Ok(TrayMenuState {
        show_hide,
        tts_check: tts_toggle,
        aot_check: aot_toggle,
        quit,
    })
}

// ═══════════════════════════════════════════════════════════
// Запуск приложения
// ═══════════════════════════════════════════════════════════

/// Запуск Tauri-приложения.
/// Вызывается из main.rs.
pub fn run() {
    diagnostics::init();
    tauri::Builder::default()
        // Плагины
        // Single instance ДОЛЖЕН идти первым: второй запуск приложения не создаёт
        // новый процесс, а раскрывает окно уже работающего. Без этого второй
        // экземпляр не мог занять порт оверлея и молча работал без него —
        // в OBS при этом оставался чат от первого процесса.
        .plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| {
            log::info!("Попытка запустить второй экземпляр — раскрываем существующее окно");
            if let Some(window) = app.get_webview_window("main") {
                let _ = window.show();
                let _ = window.unminimize();
                let _ = window.set_focus();
            }
        }))
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_notification::init())
        .plugin(tauri_plugin_clipboard_manager::init())
        .plugin(tauri_plugin_updater::Builder::new().build())
        .plugin(tauri_plugin_process::init())
        // Состояния (кроме ConfigState — инициализируется в setup)
        .manage(TwitchState::default())
        .manage(KickState::default())
        .manage(TwitchAuth::default())
        .manage(tts::TtsState::default())
        // Инициализация при старте
        .setup(|app| {
            if let Ok(dir) = app.path().app_log_dir() {
                diagnostics::start_writer(dir);
            }
            // 1. Загрузить настройки из файла
            let path = config::config_path(&app.handle());
            let settings = config::load_from_file(&path);
            log::info!("Настройки загружены из {:?}", path);

            // 1.1. Инициализировать путь к файлу токена
            {
                let auth: tauri::State<TwitchAuth> = app.state();
                let token_path = path.with_file_name("auth.dat");
                *auth.token_path.blocking_lock() = Some(token_path);
            }

            // 2. Инициализировать TTS настройками из конфига
            let tts_settings = settings.to_tts_settings();
            let tts_state: tauri::State<tts::TtsState> = app.state();
            tts_state.set_settings(app.handle(), tts_settings);

            // 3. Зарегистрировать ConfigState
            app.manage(ConfigState {
                settings: Arc::new(Mutex::new(settings.clone())),
                config_path: path,
            });

            // 4. Создать System Tray + сохранить ссылки на CheckMenuItem
            match setup_tray(app, &settings) {
                Ok(tray_menu_state) => {
                    app.manage(tray_menu_state);
                }
                Err(e) => {
                    log::error!("Ошибка создания System Tray: {}", e);
                }
            }

            // 5. Запустить OBS Overlay HTTP-сервер
            let (chat_tx, _) = tokio::sync::broadcast::channel(256);
            let (settings_tx, _) = tokio::sync::broadcast::channel(16);
            let overlay_state = overlay::OverlayState {
                chat_tx,
                settings_tx,
                command_tx: Default::default(),
                config_state: Arc::new(Mutex::new(settings.clone())),
                badge_map: Arc::new(Mutex::new(Default::default())),
                shutdown_tx: Arc::new(Mutex::new(None)),
                overlay_secret: settings.overlay_secret.clone(),
            };
            app.manage(overlay_state.clone());
            overlay::start_overlay_server(overlay_state, settings.overlay_port, app.handle().clone());

            // 6. Запустить фоновый TTS процессор
            tts::start_tts_processor(app.handle().clone());

            Ok(())
        })
        // Закрытие главного окна: свернуть в трей или выйти — по настройке
        .on_window_event(|window, event| {
            if let tauri::WindowEvent::CloseRequested { api, .. } = event {
                if window.label() != "main" {
                    return; // окно настроек закрывается обычным образом
                }

                let app = window.app_handle();
                let close_to_tray = app
                    .try_state::<ConfigState>()
                    .and_then(|cs| cs.settings.try_lock().ok().map(|s| s.close_to_tray))
                    .unwrap_or(true);

                if !close_to_tray {
                    // Пользователь выбрал полный выход — чистим overlay и выходим
                    if let Some(overlay) = app.try_state::<overlay::OverlayState>() {
                        overlay.command_tx.send("clear".to_string());
                    }
                    std::thread::sleep(std::time::Duration::from_millis(50));
                    app.exit(0);
                    return;
                }

                api.prevent_close();
                let _ = window.hide();

                // Первый раз объясняем, что программа не закрылась, а свернулась:
                // иначе пользователь считает, что вышел, и запускает вторую копию
                let show_hint = app
                    .try_state::<ConfigState>()
                    .and_then(|cs| cs.settings.try_lock().ok().map(|s| !s.tray_hint_shown))
                    .unwrap_or(false);
                if show_hint {
                    let app = app.clone();
                    tauri::async_runtime::spawn(async move {
                        let mut lang_en = false;
                        if let Some(config_state) = app.try_state::<ConfigState>() {
                            let updated = {
                                let mut s = config_state.settings.lock().await;
                                s.tray_hint_shown = true;
                                s.clone()
                            };
                            lang_en = updated.language == "en";
                            let _ = config::save_to_file(&config_state.config_path, &updated);
                            let _ = app.emit("settings-changed", &updated);
                        }
                        // Окно уже скрыто — подсказка может быть только системной
                        use tauri_plugin_notification::NotificationExt;
                        let _ = app
                            .notification()
                            .builder()
                            .title(if lang_en {
                                "Omnichat89 minimised to tray"
                            } else {
                                "Omnichat89 свернулся в трей"
                            })
                            .body(if lang_en {
                                "The app keeps running — the OBS overlay stays live. Quit via the tray icon, or change the \"When closing the window\" setting."
                            } else {
                                "Программа продолжает работать — чат в OBS обновляется. Выйти можно через значок в трее или изменив настройку «При закрытии окна»."
                            })
                            .show();
                    });
                }
            }
        })
        // Регистрация команд
        .invoke_handler(tauri::generate_handler![
            connect_twitch,
            disconnect_twitch,
            connect_kick,
            disconnect_kick,
            clear_overlay_chat,
            start_twitch_oauth,
            check_twitch_auth,
            logout_twitch,
            load_settings,
            save_settings,
            tts_skip,
            tts_clear_queue,
            tts_list_windows_voices,
            list_system_fonts,
            get_overlay_status,
        ])
        .run(tauri::generate_context!())
        .expect("Ошибка при запуске Omnichat89");
}
