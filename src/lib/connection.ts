/** Статус одного канала. Ожидание повтора также можно отменить вручную. */
export type ConnectionStatus = "disconnected" | "connecting" | "reconnecting" | "connected";

interface ConnectionOptions {
  open: (channel: string) => Promise<void>;
  close: () => Promise<void>;
  changed: (status: ConnectionStatus, channel: string, error?: string) => void;
}

/**
 * Один таймер и одна последовательность IPC-команд на платформу.
 * Успешный invoke означает только запуск задачи. Подключение подтверждает сервер.
 */
export function createConnection({ open, close, changed }: ConnectionOptions) {
  let target = "";
  let listening = false;
  let attempt = 0;
  let generation = 0;
  let retry: ReturnType<typeof setTimeout> | undefined;
  let pending = Promise.resolve();

  function reset() {
    generation++;
    target = "";
    listening = false;
    attempt = 0;
    clearTimeout(retry);
    retry = undefined;
  }

  function failed(error = "") {
    if (!listening) return;
    listening = false;
    if (/^Невалидное имя канала|^Канал '.+' не найден на (Twitch|Kick)/i.test(error)) {
      reset();
      // Rust запускает опрос зрителей до подтверждения подключения.
      closeChannel();
      changed("disconnected", "", error);
      return;
    }

    // Потеря сети может длиться часами. После первых попыток повторяем раз в 30 с.
    const delay = Math.min(3000 * 2 ** attempt, 30000);
    attempt = Math.min(attempt + 1, 4);
    retry = setTimeout(() => {
      retry = undefined;
      start();
    }, delay);
    changed("reconnecting", target);
  }

  function start() {
    const id = ++generation;
    pending = pending.then(async () => {
      if (id !== generation) return;
      listening = true;
      try {
        await open(target);
      } catch (error) {
        if (id === generation) failed(String(error));
      }
    });
    return pending;
  }

  function closeChannel() {
    pending = pending.then(close).catch((error) => console.error("Chat disconnect failed:", error));
    return pending;
  }

  return {
    connect(channel: string) {
      if (target || !channel) return pending;
      target = channel.toLowerCase();
      changed("connecting", target);
      return start();
    },
    connected(channel: string) {
      if (!listening || target !== channel.toLowerCase()) return;
      attempt = 0;
      changed("connected", target);
    },
    disconnected(channel: string) {
      if (target === channel.toLowerCase()) failed();
    },
    failed,
    disconnect() {
      reset();
      changed("disconnected", "");
      // Kick может ещё получать chatroom_id. Закрываем задачу после окончания invoke.
      return closeChannel();
    },
  };
}
