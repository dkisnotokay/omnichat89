//! Вывод синтезированной речи (MP3 и WAV) через rodio.

use rodio::{Decoder, OutputStream, OutputStreamHandle, Sink};
use std::io::Cursor;
use std::time::Duration;
use tokio::sync::watch;

/// Звуковой поток живёт на выделенном потоке проигрывателя.
pub struct TtsPlayer {
    _stream: OutputStream,
    stream_handle: OutputStreamHandle,
}

impl TtsPlayer {
    /// Открыть устройство вывода по умолчанию.
    pub fn new() -> Result<Self, String> {
        let (_stream, stream_handle) = OutputStream::try_default()
            .map_err(|e| format!("Ошибка инициализации аудио: {}", e))?;
        Ok(Self {
            _stream,
            stream_handle,
        })
    }

    /// Вернуть false, если фраза была отменена до или во время воспроизведения.
    pub fn play(&self, data: Vec<u8>, cancelled: watch::Receiver<bool>) -> Result<bool, String> {
        let source = Decoder::new(Cursor::new(data))
            .map_err(|e| format!("Ошибка декодирования аудио: {}", e))?;
        let sink = Sink::try_new(&self.stream_handle)
            .map_err(|e| format!("Ошибка создания Sink: {}", e))?;

        // Отмена во время декодирования не должна дать звуку даже начаться.
        sink.pause();
        sink.append(source);
        Ok(play_until_done(&sink, &cancelled, || {
            std::thread::sleep(Duration::from_millis(20));
        }))
    }
}

fn play_until_done(sink: &Sink, cancelled: &watch::Receiver<bool>, mut wait: impl FnMut()) -> bool {
    {
        let stop = cancelled.borrow();
        if *stop {
            sink.stop();
            return false;
        }
        sink.play();
    }
    while !sink.empty() {
        if *cancelled.borrow() {
            sink.stop();
            return false;
        }
        wait();
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use rodio::source::SineWave;
    use rodio::Source;

    #[test]
    fn cancelled_before_start_stays_silent() {
        let (sink, _samples) = Sink::new_idle();
        sink.pause();
        sink.append(SineWave::new(440.0));
        let (_, cancelled) = watch::channel(true);
        assert!(!play_until_done(&sink, &cancelled, || panic!(
            "отменено заранее"
        )));
        assert!(sink.is_paused());
    }

    #[test]
    fn cancellation_stops_a_running_sink_without_an_audio_device() {
        let (sink, mut samples) = Sink::new_idle();
        sink.pause();
        sink.append(SineWave::new(440.0).take_duration(Duration::from_secs(10)));
        let (stop, cancelled) = watch::channel(false);
        let played = play_until_done(&sink, &cancelled, || {
            assert!(!*cancelled.borrow(), "отмена должна завершить цикл");
            assert!(!sink.is_paused());
            // Читаем сэмплы вручную, без подключения звуковой карты.
            assert!(samples.by_ref().take(2048).any(|s| s != 0.0));
            stop.send_replace(true);
        });
        assert!(!played);
        samples.by_ref().take(4096).for_each(drop);
        assert!(sink.empty());
    }
}
