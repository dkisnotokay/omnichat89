import type { ChatMessage, Platform } from "./types";

export type ChatScope = { platform: Platform; channel?: string };
type Moderation = (Partial<ChatScope> & { id: string }) | (ChatScope & { username?: string });

function channelName(channel = "") {
  return channel.trim().replace(/^#+/, "").trim().toLowerCase();
}

/** Одна и та же история может содержать строки нескольких каналов одной платформы. */
export function messageKey({ platform, channel, id }: ChatScope & { id: string }) {
  return platform + ":" + channelName(channel) + ":" + id;
}

function withoutQuote(msg: ChatMessage): ChatMessage {
  return { ...msg, reply_id: null, reply_username: null, reply_to: null, reply_text: null };
}

/** Удаление и сообщение могут прийти в любом порядке. Храним только последние 512 ID. */
export class ChatModeration {
  private readonly deleted = new Set<string>();

  private remember(platform: Platform, channel: string | undefined, id: string | null) {
    if (!id) return;
    const key = messageKey({ platform, channel, id });
    this.deleted.delete(key);
    this.deleted.add(key);
    if (this.deleted.size > 512) this.deleted.delete(this.deleted.values().next().value!);
  }

  private wasDeleted({ platform, channel }: ChatScope, id: string) {
    // Удаления из старых версий без канала действовали на всю платформу.
    return this.deleted.has(messageKey({ platform, channel, id })) ||
      this.deleted.has(messageKey({ platform, id }));
  }

  /** Скрываем цитату, сохраняя собственный текст ответа. */
  apply(messages: ChatMessage[], event: Moderation): ChatMessage[] {
    if ("id" in event && event.platform) this.remember(event.platform, event.channel, event.id);
    const channel = event.channel === undefined ? undefined : channelName(event.channel);
    const username = "username" in event ? event.username?.toLowerCase() : undefined;
    return messages.map((msg) => {
      if (event.platform && msg.platform !== event.platform) return msg;
      if (channel !== undefined && channelName(msg.channel) !== channel) return msg;
      const remove = "id" in event ? msg.id === event.id
        : !username || msg.username.toLowerCase() === username;
      const quoted = "id" in event ? msg.reply_id === event.id
        : !username || (msg.reply_username || msg.reply_to)?.toLowerCase() === username;
      if (quoted) this.remember(msg.platform, msg.channel, msg.reply_id);
      if (remove) {
        this.remember(msg.platform, msg.channel, msg.id);
        return { ...withoutQuote(msg), deleted: true };
      }
      return quoted ? withoutQuote(msg) : msg;
    });
  }

  /** Отбрасываем поздний оригинал, из позднего ответа убираем только цитату. */
  incoming(msg: ChatMessage, messages: ChatMessage[]): ChatMessage | null {
    if (this.wasDeleted(msg, msg.id)) return null;
    if (!msg.reply_id) return msg;
    const hidden = this.wasDeleted(msg, msg.reply_id) ||
      messages.some((m) => m.deleted && m.id === msg.reply_id && m.platform === msg.platform &&
        channelName(m.channel) === channelName(msg.channel));
    return hidden ? withoutQuote(msg) : msg;
  }
}
