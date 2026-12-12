//! Онлайн-синтез через клиент Edge Read Aloud. Голос и громкость задаёт Omnichat.
//! Каждый запрос живёт ровно до получения результата или отмены реплики.

use edge_tts_rust::{EdgeTtsClient, SpeakOptions};
use std::time::Duration;

const AUDIO_FORMAT: &str = "audio-24khz-48kbitrate-mono-mp3";
const TIMEOUT: Duration = Duration::from_secs(30);

fn options(voice: &str, rate: i32, volume: i32) -> Result<SpeakOptions, String> {
    if voice.is_empty()
        || !voice
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || c == b'-')
    {
        return Err("Некорректное имя голоса Edge TTS".into());
    }
    let opts = SpeakOptions {
        voice: voice.to_owned(),
        rate: format!("{:+}%", rate.clamp(-50, 100)),
        volume: format!("{:+}%", volume.clamp(-100, 0)),
        output_format: AUDIO_FORMAT.to_owned(),
        ..Default::default()
    };
    opts.validate()
        .map_err(|_| "Некорректные параметры Edge TTS")?;
    Ok(opts)
}

fn prepare(text: &str) -> Result<String, String> {
    let text: String = text.chars().take(500).collect();
    if text.trim().is_empty() {
        return Err("Пустой текст для синтеза".into());
    }
    Ok(text)
}

// Ошибки транспорта могут содержать полный адрес запроса. В журнал и UI
// передаём только категорию, сохраняя различие между отказом и таймаутом.
fn describe(error: edge_tts_rust::Error) -> String {
    let detail = error.to_string();
    let cause = if detail.contains("403") {
        "HTTP 403"
    } else if detail.contains("429") {
        "HTTP 429"
    } else if detail.contains("timed out") || detail.contains("timeout") {
        "таймаут"
    } else if matches!(error, edge_tts_rust::Error::NoAudioReceived) {
        "пустой ответ"
    } else {
        "ошибка синтеза"
    };
    format!("Edge TTS: {cause}")
}

/// Получить MP3. Клиент сам подготавливает SSML и обрабатывает протокол сервиса.
pub async fn synthesize(
    text: &str,
    voice: &str,
    rate: i32,
    volume: i32,
) -> Result<Vec<u8>, String> {
    let text = prepare(text)?;
    let opts = options(voice, rate, volume)?;
    // Без фоновых подключений и повторного использования потока после отмены.
    let client = EdgeTtsClient::builder()
        .ws_pool_size(0)
        .ws_warmup(false)
        .receive_timeout(TIMEOUT)
        .build()
        .map_err(describe)?;
    let result = tokio::time::timeout(TIMEOUT, client.synthesize(text, opts))
        .await
        .map_err(|_| "Таймаут синтеза Edge TTS")?
        .map_err(describe)?;
    if result.audio.is_empty() {
        return Err("Edge TTS: пустой ответ".into());
    }
    Ok(result.audio)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn supported_voices_keep_rate_volume_and_mp3() {
        for &(name, _) in crate::tts::settings::AVAILABLE_VOICES {
            let opts = options(name, 25, -30).unwrap();
            assert_eq!(opts.voice, name);
            assert_eq!(opts.rate, "+25%");
            assert_eq!(opts.volume, "-30%");
            assert_eq!(opts.output_format, AUDIO_FORMAT);
        }
        let limits = options("ru-RU-DmitryNeural", -500, 60).unwrap();
        assert_eq!(limits.rate, "-50%");
        assert_eq!(limits.volume, "+0%");
        assert!(options("invalid", 0, 0).is_err());
    }

    #[test]
    fn caps_unicode_text_without_double_escaping() {
        assert!(prepare("  \n").is_err());
        assert_eq!(prepare("Я & ты <3").unwrap(), "Я & ты <3");
        assert_eq!(prepare(&"ч".repeat(501)).unwrap(), "ч".repeat(500));
    }

    #[test]
    fn transport_details_are_not_returned() {
        let e = edge_tts_rust::Error::UnexpectedResponse("403 https://example.test/?q=private");
        assert_eq!(describe(e), "Edge TTS: HTTP 403");
    }

    /// Проверка подключения и декодирования без открытия аудиоустройства.
    #[tokio::test]
    #[ignore]
    async fn probe_edge_tts() {
        let data = synthesize("Проверка связи", "ru-RU-DmitryNeural", 0, 0)
            .await
            .expect("Edge TTS");
        println!("edge tts OK: {} байт", data.len());
        let mut audio = rodio::Decoder::new(std::io::Cursor::new(data)).expect("MP3");
        assert!(audio.next().is_some(), "MP3 не содержит аудио");
    }
}
