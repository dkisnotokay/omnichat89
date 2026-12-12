/**
 * Svelte store для сообщений чата.
 *
 * Подписывается на Tauri events от Twitch и Kick и накапливает сообщения.
 * Ограничение: максимум MAX_MESSAGES сообщений (старые удаляются).
 *
 * Per-platform статусы: twitchStatus / kickStatus — раздельные stores.
 * Общий connectionStatus — derived (любой connected → "connected").
 *
 * Авто-реконнект: при обрыве соединения автоматически переподключается
 * с экспоненциальным backoff (3с, 6с, 12с, 24с, далее каждые 30с).
 */
import { writable, derived, get } from "svelte/store";
import { listen } from "@tauri-apps/api/event";
import { invoke } from "@tauri-apps/api/core";
import type { ChatMessage, Platform } from "../types";
import { createConnection, type ConnectionStatus } from "../connection";
import { ChatModeration, messageKey, type ChatScope } from "../moderation";
import { settings } from "./settings";

/** Лимит сообщений в буфере — из настроек (fallback 500) */
function maxMessages(): number {
  const limit = get(settings).maxMessages;
  return limit >= 50 && limit <= 5000 ? limit : 500;
}

/** Badge map: ключ "set_id/version" → image_url */
export const badgeMap = writable<Record<string, string>>({});

/** Массив сообщений чата (общий для всех платформ) */
export const messages = writable<ChatMessage[]>([]);
/** Последние сообщения иногда повторяются при восстановлении соединения. */
const visibleIds = new Set<string>();
const moderation = new ChatModeration();

// ──────────────────────────────────────────────────────────
// Per-platform stores
// ──────────────────────────────────────────────────────────

/** Статус подключения Twitch */
export const twitchStatus = writable<ConnectionStatus>("disconnected");

/** Текущий канал Twitch */
export const twitchChannel = writable<string>("");

/** Последняя ошибка Twitch (от асинхронных событий) */
export const twitchAsyncError = writable<string>("");

/** Статус подключения Kick */
export const kickStatus = writable<ConnectionStatus>("disconnected");

/** Текущий канал Kick */
export const kickChannel = writable<string>("");

/** Ошибка канала Kick, которую повтор подключения не исправит. */
export const kickAsyncError = writable<string>("");

// ──────────────────────────────────────────────────────────
// Обратная совместимость: общие derived stores
// ──────────────────────────────────────────────────────────

/** Общий статус: connected если хотя бы одна платформа подключена */
export const connectionStatus = derived(
  [twitchStatus, kickStatus],
  ([$twitch, $kick]) => {
    if ($twitch === "connected" || $kick === "connected") return "connected" as const;
    if ($twitch === "connecting" || $kick === "connecting") return "connecting" as const;
    if ($twitch === "reconnecting" || $kick === "reconnecting") return "reconnecting" as const;
    return "disconnected" as const;
  }
);

/** Текущий канал (первый подключённый) */
export const currentChannel = derived(
  [twitchStatus, twitchChannel, kickStatus, kickChannel],
  ([$ts, $tc, $ks, $kc]) => {
    if ($ts === "connected") return $tc;
    if ($ks === "connected") return $kc;
    return "";
  }
);

/** Счётчики сообщений (writable — O(1) инкремент вместо filter по всему массиву) */
export const messageCount = writable(0);
export const twitchMessageCount = writable(0);
export const kickMessageCount = writable(0);

/** Число зрителей (null — оффлайн / недоступно / не подключены) */
export const twitchViewers = writable<number | null>(null);
export const kickViewers = writable<number | null>(null);

/** Очистить все сообщения (приложение + OBS overlay) */
export function clearAllMessages() {
  visibleIds.clear();
  messages.set([]);
  messageCount.set(0);
  twitchMessageCount.set(0);
  kickMessageCount.set(0);
  invoke("clear_overlay_chat").catch(() => {});
}

// ──────────────────────────────────────────────────────────
// Авто-реконнект (внутреннее состояние)
// ──────────────────────────────────────────────────────────

function channelConnection(platform: Platform) {
  const [status, channel, asyncError, viewers] = platform === "twitch"
    ? [twitchStatus, twitchChannel, twitchAsyncError, twitchViewers] as const
    : [kickStatus, kickChannel, kickAsyncError, kickViewers] as const;

  return createConnection({
    open: (target) => invoke<void>("connect_" + platform, { channel: target }),
    close: () => invoke<void>("disconnect_" + platform),
    changed(state, target, error = "") {
      channel.set(target);
      status.set(state);
      asyncError.set(error);
      if (state !== "connected") viewers.set(null);
    },
  });
}

const twitch = channelConnection("twitch");
const kick = channelConnection("kick");

// ──────────────────────────────────────────────────────────
// Инициализация event listeners
// ──────────────────────────────────────────────────────────

/** Инициализация подписок на Tauri events (Twitch + Kick + модерация) */
export async function initChatListeners() {
  // ── Общее: новые сообщения (от обеих платформ) ──
  await listen<ChatMessage>("chat-message", (event) => {
    const msg = moderation.incoming(event.payload, get(messages));
    if (!msg) return;
    const key = messageKey(msg);
    if (visibleIds.has(key)) return;
    visibleIds.add(key);
    const limit = maxMessages();
    messages.update((msgs) => {
      const updated = [...msgs, msg];
      if (updated.length > limit) {
        // Подсчитываем удаляемые сообщения для корректировки счётчиков
        const trimmed = updated.slice(0, updated.length - limit);
        for (const m of trimmed) {
          visibleIds.delete(messageKey(m));
          if (m.platform === "twitch") twitchMessageCount.update((n) => Math.max(0, n - 1));
          else if (m.platform === "kick") kickMessageCount.update((n) => Math.max(0, n - 1));
        }
        messageCount.update((n) => Math.max(0, n - trimmed.length));
        return updated.slice(updated.length - limit);
      }
      return updated;
    });
    // Инкремент счётчиков (O(1))
    messageCount.update((n) => n + 1);
    if (msg.platform === "twitch") twitchMessageCount.update((n) => n + 1);
    else if (msg.platform === "kick") kickMessageCount.update((n) => n + 1);
  });

  for (const [prefix, connection] of [["chat-", twitch], ["kick-chat-", kick]] as const) {
    await listen<string>(prefix + "connected", ({ payload }) => connection.connected(payload));
    await listen<string>(prefix + "disconnected", ({ payload }) => connection.disconnected(payload));
    await listen<string>(prefix + "error", ({ payload }) => connection.failed(payload));
  }

  // Старые события удаления содержали только ID.
  await listen<string | (ChatScope & { id: string })>("chat-msg-deleted", ({ payload }) => {
    const event = typeof payload === "string" ? { id: payload } : payload;
    messages.update((msgs) => moderation.apply(msgs, event));
  });

  await listen<ChatScope & { username: string }>("chat-user-cleared", ({ payload }) => {
    messages.update((msgs) => moderation.apply(msgs, payload));
  });

  // ── Счётчик зрителей (от фоновых поллеров Rust) ──
  await listen<{ platform: string; viewers: number | null }>("viewer-count", (event) => {
    const { platform, viewers } = event.payload;
    if (platform === "twitch" && get(twitchStatus) !== "disconnected") twitchViewers.set(viewers);
    else if (platform === "kick" && get(kickStatus) !== "disconnected") kickViewers.set(viewers);
  });

  await listen<Platform | ChatScope>("chat-cleared", ({ payload }) => {
    const scope = typeof payload === "string" ? { platform: payload } : payload;
    messages.update((msgs) => moderation.apply(msgs, scope));
  });
}

/** При ручной смене канала не стираем историю второй активной платформы. */
function clearIfIdle() {
  if (get(twitchStatus) === "disconnected" && get(kickStatus) === "disconnected") {
    clearAllMessages();
  }
}

/** Начать подключение Twitch. Состояние и ошибки поступают через stores. */
export function connectTwitch(channel: string) {
  clearIfIdle();
  return twitch.connect(channel);
}

/** Отменить попытки подключения Twitch и закрыть канал. */
export const disconnectTwitch = twitch.disconnect;

/** Начать подключение Kick. Состояние и ошибки поступают через stores. */
export function connectKick(channel: string) {
  clearIfIdle();
  return kick.connect(channel);
}

/** Отменить попытки подключения Kick и закрыть канал. */
export const disconnectKick = kick.disconnect;

// ──────────────────────────────────────────────────────────
// Бейджи
// ──────────────────────────────────────────────────────────

/** Слушать badge-map-loaded event от Rust */
export async function initBadgeListener() {
  await listen<Record<string, { image_url: string; title: string }>>(
    "badge-map-loaded",
    (event) => {
      const map: Record<string, string> = {};
      for (const [key, value] of Object.entries(event.payload)) {
        map[key] = value.image_url;
      }
      badgeMap.set(map);
      console.log(`Badge map loaded: ${Object.keys(map).length} badges`);
    }
  );
}
