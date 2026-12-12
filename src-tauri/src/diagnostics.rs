//! Локальный журнал с ограничением размера. Исходный текст ошибок может
//! содержать сообщения, имена и URL с параметрами, поэтому в файл он не попадает.

use log::{Level, Record};
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{mpsc, OnceLock};

const LIMIT: u64 = 512 * 1024;
const CURRENT: &str = "omnichat.log";
const PREVIOUS: &str = "omnichat.previous.log";
static WRITER: OnceLock<mpsc::SyncSender<String>> = OnceLock::new();

/// Фильтруем записи до передачи в фоновый поток. При переполнении буфера
/// пропускаем запись, чтобы проблемы с диском не задерживали чат и звук.
pub fn init() {
    let default = if cfg!(debug_assertions) {
        "info"
    } else {
        "warn"
    };
    let _ = env_logger::Builder::from_env(env_logger::Env::default().default_filter_or(default))
        .format(|buf, record| {
            if let Some(writer) = WRITER.get() {
                if let Some(event) = describe(record) {
                    let _ = writer.try_send(format!("{} {event}\n", buf.timestamp_millis()));
                }
            }
            if cfg!(debug_assertions) {
                writeln!(
                    buf,
                    "{} {} {}",
                    buf.timestamp_millis(),
                    record.level(),
                    record.args()
                )?;
            }
            Ok(())
        })
        .try_init();
}

/// Вызывается после проверки единственного экземпляра приложения.
pub fn start_writer(dir: PathBuf) {
    let (tx, rx) = mpsc::sync_channel::<String>(64);
    if std::thread::Builder::new()
        .name("diagnostics".into())
        .spawn(move || {
            for entry in rx {
                let _ = append(&dir, &entry, LIMIT);
            }
        })
        .is_ok()
    {
        let _ = WRITER.set(tx);
    }
}

fn describe(record: &Record<'_>) -> Option<String> {
    if record.level() > Level::Warn {
        return None;
    }
    // Используем только место вызова log! из нашего кода. target может быть произвольным.
    let module = record.module_path()?;
    if module.split("::").next()? != "omnichat_lib" {
        return None;
    }
    let message = record.args().to_string().to_lowercase();
    let reason = match () {
        _ if message.contains("403") => "http-403",
        _ if message.contains("429") => "http-429",
        _ if message.contains("таймаут") || message.contains("timeout") => "timeout",
        _ if message.contains("viewer poller") => match () {
            _ if message.contains("incomplete") => "viewers-incomplete",
            _ if message.contains("invalidjson") => "viewers-invalid-json",
            _ if message.contains("graphql") => "viewers-graphql",
            _ if message.contains("http(") => "viewers-http",
            _ => "viewers-network",
        },
        _ if message.contains("переполн") => "queue-full",
        _ if message.contains("синтез") || message.contains("prefetch") => "synthesis",
        _ if message.contains("аудио")
            || message.contains("плеер")
            || message.contains("проигрывател") =>
        {
            "audio"
        }
        _ if message.contains("настройк") || message.contains("config.json") => "settings",
        _ if message.contains("подписк") => "subscription",
        _ if message.contains("подключен") => "connection",
        _ if message.contains("websocket") || message.contains("поток заверш") => {
            "stream"
        }
        _ if message.contains("входа twitch") && message.contains("unauthorized") => {
            "auth-rejected"
        }
        _ if message.contains("входа twitch") && message.contains("unavailable") => {
            "auth-unavailable"
        }
        _ if message.contains("oauth") || message.contains("токен") => "auth",
        _ if message.contains("бейдж") => "badges",
        _ if message.contains("трей") || message.contains("tray") => "tray",
        _ => "other",
    };
    Some(format!(
        "{} v{} {}:{} {}",
        record.level(),
        env!("CARGO_PKG_VERSION"),
        module,
        record.line().unwrap_or_default(),
        reason,
    ))
}

fn append(dir: &Path, entry: &str, limit: u64) -> io::Result<()> {
    fs::create_dir_all(dir)?;
    let path = dir.join(CURRENT);
    if let Ok(meta) = path.metadata() {
        if meta.len().saturating_add(entry.len() as u64) > limit {
            fs::rename(&path, dir.join(PREVIOUS))?;
        }
    }
    OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)?
        .write_all(entry.as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_only_safe_error_metadata() {
        let entry = |level, module| {
            describe(
                &Record::builder()
                    .args(format_args!(
                        "HTTP 403 https://example.test/?token=private User: chat text"
                    ))
                    .target("sensitive-value")
                    .level(level)
                    .module_path(Some(module))
                    .line(Some(77))
                    .build(),
            )
        };
        assert_eq!(
            entry(Level::Error, "omnichat_lib::tts").unwrap(),
            format!(
                "ERROR v{} omnichat_lib::tts:77 http-403",
                env!("CARGO_PKG_VERSION")
            )
        );
        assert!(entry(Level::Info, "omnichat_lib").is_none());
        assert!(entry(Level::Warn, "other_crate").is_none());
    }

    #[test]
    fn viewer_failures_only_record_the_category() {
        let line = describe(
            &Record::builder()
                .args(format_args!("Viewer poller (twitch): Incomplete"))
                .level(Level::Warn)
                .module_path(Some("omnichat_lib::chat::viewers"))
                .line(Some(11))
                .build(),
        )
        .unwrap();
        assert!(line.ends_with("::viewers:11 viewers-incomplete"));
        assert!(!line.contains("twitch"));
    }

    #[test]
    fn rotates_and_replaces_the_oldest_log() {
        let dir = std::env::temp_dir().join(format!("omnichat-log-test-{}", uuid::Uuid::new_v4()));
        for line in ["a\n", "b\n", "c\n", "d\n", "e\n"] {
            append(&dir, line, 4).unwrap();
        }
        assert_eq!(fs::read_to_string(dir.join(PREVIOUS)).unwrap(), "c\nd\n");
        assert_eq!(fs::read_to_string(dir.join(CURRENT)).unwrap(), "e\n");
        fs::remove_file(dir.join(PREVIOUS)).unwrap();
        fs::remove_file(dir.join(CURRENT)).unwrap();
        fs::remove_dir(dir).unwrap();
    }
}
