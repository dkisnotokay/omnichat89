import type { ChatMessage, Platform } from "./types";

type Moderation = { platform?: Platform; id: string } | { platform: Platform; username?: string };

function withoutQuote(msg: ChatMessage): ChatMessage {
  return { ...msg, reply_id: null, reply_username: null, reply_to: null, reply_text: null };
}

/** Удаление и сообщение могут прийти в любом порядке. Храним только последние 512 ID. */
export class ChatModeration {
  private readonly deleted = new Set<string>();

  private remember(platform: Platform, id: string | null) {
    if (!id) return;
    const key = platform + ":" + id;
    this.deleted.delete(key);
    this.deleted.add(key);
    if (this.deleted.size > 512) this.deleted.delete(this.deleted.values().next().value!);
  }

  /** Скрываем цитату, сохраняя собственный текст ответа. */
  apply(messages: ChatMessage[], event: Moderation): ChatMessage[] {
    if ("id" in event && event.platform) this.remember(event.platform, event.id);
    const username = "username" in event ? event.username?.toLowerCase() : undefined;
    return messages.map((msg) => {
      if (event.platform && msg.platform !== event.platform) return msg;
      const remove = "id" in event ? msg.id === event.id
        : !username || msg.username.toLowerCase() === username;
      const quoted = "id" in event ? msg.reply_id === event.id
        : !username || (msg.reply_username || msg.reply_to)?.toLowerCase() === username;
      if (quoted) this.remember(msg.platform, msg.reply_id);
      if (remove) {
        this.remember(msg.platform, msg.id);
        return { ...withoutQuote(msg), deleted: true };
      }
      return quoted ? withoutQuote(msg) : msg;
    });
  }

  /** Отбрасываем поздний оригинал, из позднего ответа убираем только цитату. */
  incoming(msg: ChatMessage, messages: ChatMessage[]): ChatMessage | null {
    if (this.deleted.has(msg.platform + ":" + msg.id)) return null;
    if (!msg.reply_id) return msg;
    const hidden = this.deleted.has(msg.platform + ":" + msg.reply_id) ||
      messages.some((m) => m.platform === msg.platform && m.id === msg.reply_id && m.deleted);
    return hidden ? withoutQuote(msg) : msg;
  }
}
