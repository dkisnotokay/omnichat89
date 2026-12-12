/** Проверки без окон Tauri, аудио и сети. Запуск: npm run test:chat */
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";
import { setImmediate as flushPromises } from "node:timers/promises";
import { runInNewContext } from "node:vm";
import { createConnection } from "./connection.ts";
import { ChatModeration } from "./moderation.ts";

function message(platform = "kick", id = "1", username = "alice") {
  return { platform, id, username, display_name: username, message: "текст", timestamp: 0 };
}

function reply(platform = "kick", id = "2") {
  return {
    ...message(platform, id, "bob"), reply_id: "1", reply_username: "alice",
    reply_to: "Алиса", reply_text: "текст",
  };
}

test("Удаление и бан скрывают цитаты и сохраняют текст ответа на нужной платформе", () => {
  const rows = [message(), reply(), message("twitch"), reply("twitch")];
  for (const event of [{ platform: "kick", id: "1" }, { platform: "kick", username: "ALICE" }]) {
    const moderation = new ChatModeration();
    const updated = moderation.apply(rows, event);
    assert.equal(updated[0].deleted, true);
    assert.equal(updated[1].reply_text, null);
    assert.equal(updated[1].reply_to, null);
    assert.equal(updated[1].message, rows[1].message);
    assert.ok(!updated[1].deleted);
    assert.deepEqual(updated.slice(2), rows.slice(2));
    assert.equal(moderation.incoming(reply("kick", "3"), updated).reply_text, null);
    assert.equal(moderation.incoming(reply("twitch", "3"), updated).reply_text, "текст");
    assert.equal(moderation.incoming(reply("kick", "4"), []).reply_text, null);
  }
});

test("Модерация самого ответа и очистка платформы не оставляют цитат", () => {
  const rows = [reply(), reply("twitch")];
  for (const event of [{ platform: "kick", id: "2" }, { platform: "kick", username: "bob" }, { platform: "kick" }]) {
    const [removed, retained] = new ChatModeration().apply(rows, event);
    assert.ok(removed.deleted);
    assert.equal(removed.reply_text, null);
    assert.equal(retained, rows[1]);
  }
  assert.ok(new ChatModeration().apply(rows, { id: "2" }).every((m) => m.deleted));
});

test("Удаление до доставки скрывает запоздалый оригинал и цитату только на его платформе", () => {
  const moderation = new ChatModeration();
  moderation.apply([], { platform: "kick", id: "1" });
  assert.equal(moderation.incoming(message(), []), null);
  const late = moderation.incoming(reply(), []);
  assert.equal(late.reply_text, null);
  assert.equal(late.reply_to, null);
  assert.equal(late.message, reply().message);
  assert.deepEqual(moderation.incoming(message("twitch"), []), message("twitch"));
  assert.deepEqual(moderation.incoming(reply("twitch"), []), reply("twitch"));
});

test("Память об удалении ограничена 512 ID, старые видимые строки по-прежнему защищены", () => {
  const moderation = new ChatModeration();
  const original = moderation.apply([message()], { platform: "kick", id: "1" });
  for (let i = 2; i <= 513; i++) moderation.apply([], { platform: "kick", id: String(i) });
  assert.deepEqual(moderation.incoming(message(), []), message());
  assert.equal(moderation.incoming(message("kick", "2"), []), null);
  assert.equal(moderation.incoming(reply("kick", "late"), original).reply_text, null);
});

function connection(open = async () => {}, close = async () => {}) {
  const states: string[] = [];
  const client = createConnection({ open, close, changed: (status) => states.push(status) });
  return { ...client, states };
}

test("Реконнект после 10 ошибок продолжается, события не дублируют попытки", async (t) => {
  t.mock.timers.enable({ apis: ["setTimeout"] });
  let calls = 0;
  const client = connection(async () => { calls++; });
  await client.connect("example");
  await client.connect("example");
  client.connected("example");
  for (let i = 0; i < 13; i++) {
    client.disconnected("example");
    client.failed("network");
    client.disconnected("example");
    assert.equal(client.states.at(-1), "reconnecting");
    t.mock.timers.tick(Math.min(3000 * 2 ** i, 30000) - 1);
    await flushPromises();
    assert.equal(calls, i + 1);
    t.mock.timers.tick(1);
    await flushPromises();
    assert.equal(calls, i + 2);
  }
  client.connected("example");
  assert.equal(client.states.at(-1), "connected");
  client.disconnected("example");
  t.mock.timers.tick(3000);
  await flushPromises();
  assert.equal(calls, 15);
});

test("Ручная отмена блокирует таймер и запоздавшие события", async (t) => {
  t.mock.timers.enable({ apis: ["setTimeout"] });
  let calls = 0;
  const client = connection(async () => { calls++; throw Error("offline"); });
  await client.connect("example");
  assert.equal(client.states.at(-1), "reconnecting");
  await client.disconnect();
  client.failed("network");
  client.disconnected("example");
  client.connected("example");
  t.mock.timers.tick(60000);
  await Promise.resolve();
  assert.equal(calls, 1);
  assert.equal(client.states.at(-1), "disconnected");
});

test("Медленный IPC, отключение и подключение к новому каналу не перекрываются", async (t) => {
  t.mock.timers.enable({ apis: ["setTimeout"] });
  const log: string[] = [];
  const first = Promise.withResolvers<void>();
  const client = connection(async (target) => {
    log.push(target);
    if (target === "old") await first.promise;
  }, async () => { log.push("close"); });
  client.connect("old");
  await Promise.resolve();
  client.disconnect();
  const second = client.connect("new");
  assert.deepEqual(log, ["old"]);
  first.reject(Error("late"));
  await second;
  client.connected("new");
  client.disconnected("old");
  t.mock.timers.tick(60000);
  await Promise.resolve();
  assert.deepEqual(log, ["old", "close", "new"]);
  assert.equal(client.states.at(-1), "connected");
});

test("Не повторяем запрос к несуществующему или некорректному каналу", async (t) => {
  t.mock.timers.enable({ apis: ["setTimeout"] });
  for (const error of ["Канал 'abc' не найден на Kick", "Невалидное имя канала: 'abc'"]) {
    const client = connection(async () => { throw error; });
    await client.connect("abc");
    t.mock.timers.tick(60000);
    await Promise.resolve();
    assert.deepEqual(client.states, ["connecting", "disconnected"]);
  }
});

// Исполняем настоящий скрипт OBS с минимальной моделью DOM и входящих SSE.
function overlay() {
  const page = readFileSync(new URL("../../src-tauri/src/overlay/page.html", import.meta.url), "utf8");
  const streams = {};
  const reconnects = [];
  class Source {
    constructor(url) { this.url = url; streams[url.split("?")[0]] = this; }
    close() {}
  }
  class Element {
    attrs = {};
    innerHTML = "";
    children = [];
    classes = new Set();
    classList = { add: (name) => this.classes.add(name), contains: (name) => this.classes.has(name) };
    setAttribute(key, value) { this.attrs[key] = value; }
    getAttribute(key) { return this.attrs[key] ?? null; }
    appendChild(child) { this.children.push(child); }
    querySelectorAll(selector) {
      const filters = [...selector.matchAll(/\[([a-z-]+)="([^"]+)"\]/g)];
      assert.ok(filters.length);
      return this.children.filter((child) => filters.every(([,k,v]) => child.attrs[k] === v));
    }
    querySelector(selector) {
      if (!selector.startsWith(".")) return this.querySelectorAll(selector)[0];
      const cls = selector.slice(1);
      if (!this.innerHTML.includes('class="' + cls + '"')) return null;
      return { remove: () => { this.innerHTML = this.innerHTML.replace('class="' + cls + '"', ""); } };
    }
  }
  const chat = new Element();
  Object.defineProperty(chat, "innerHTML", {
    set(value) { assert.equal(value, ""); chat.children.length = 0; },
  });
  runInNewContext(page.match(/<script>([\s\S]+?)<\/script>/)[1], {
    document: { getElementById: (id) => id === "chat" ? chat : new Element(), createElement: () => new Element() },
    window: { location: { port: "8089", search: "" } },
    EventSource: Source, URL, URLSearchParams, CSS: { escape: String },
    fetch: () => new Promise(() => {}), setInterval() {}, setTimeout: (callback) => reconnects.push(callback),
  });
  return {
    rows: chat.children,
    post: (msg) => streams["/overlay/events"].onmessage({ data: JSON.stringify(msg) }),
    command: (data, lastEventId = "") => streams["/overlay/control"].onmessage({ data, lastEventId }),
    reconnectControls() {
      streams["/overlay/control"].onerror();
      reconnects.shift()();
      return streams["/overlay/control"].url;
    },
    reconnect() {
      streams["/overlay/events"].onerror();
      reconnects.shift()();
    },
  };
}

test("OBS запрашивает пропущенные команды с последнего ID и скрывает цитату", () => {
  const obs = overlay();
  obs.command("ready", "0");
  obs.post(message());
  obs.post(reply());
  assert.match(obs.reconnectControls(), /&v=2&since=0$/);
  obs.command("delete:kick:1", "1");
  assert.equal(obs.rows[1].querySelector(".msg-reply"), null);
  assert.match(obs.reconnectControls(), /&v=2&since=1$/);
});

test("OBS сохраняет историю при обрыве, не дублирует строки и выполняет ручную очистку", () => {
  const obs = overlay();
  obs.post(message());
  obs.reconnect();
  assert.equal(obs.rows.length, 1);
  obs.post(message());
  obs.post(reply());
  assert.equal(obs.rows.length, 2);
  obs.command("clear");
  assert.equal(obs.rows.length, 0);
});

test("OBS скрывает цитаты по ID, при бане, удалении ответа и очистке одной платформы", () => {
  for (const command of ["delete:kick:1", "clear_user:kick:Alice", "delete:kick:2", "clear:kick"]) {
    const obs = overlay();
    obs.post(message());
    obs.post(reply());
    obs.post(reply("twitch"));
    assert.ok(obs.rows[1].querySelector(".msg-reply"));
    obs.command(command);
    assert.equal(obs.rows[1].querySelector(".msg-reply"), null);
    assert.ok(obs.rows[2].querySelector(".msg-reply"));
    if (command !== "delete:kick:2") {
      obs.post(reply("kick", "3"));
      assert.equal(obs.rows[3].querySelector(".msg-reply"), null);
    }
    obs.command("delete:1");
    assert.equal(obs.rows[2].querySelector(".msg-reply"), null);
  }
});

test("OBS принимает delete до сообщения и сохраняет запрет после удаления строки из DOM", () => {
  const obs = overlay();
  obs.command("delete:kick:1");
  obs.post(message());
  assert.equal(obs.rows.length, 0);
  obs.post(reply());
  assert.equal(obs.rows[0].querySelector(".msg-reply"), null);
  obs.post(message("twitch"));
  obs.post(reply("twitch"));
  assert.equal(obs.rows.length, 3);
  assert.ok(obs.rows[2].querySelector(".msg-reply"));
  obs.command("clear_user:twitch:ALICE");
  obs.command("clear");
  obs.reconnect();
  obs.post(reply("twitch", "3"));
  assert.equal(obs.rows[0].querySelector(".msg-reply"), null);
});

test("OBS забывает старейший из 513 удалённых ID", () => {
  const obs = overlay();
  for (let i = 1; i <= 513; i++) obs.command("delete:kick:" + i);
  obs.post(message());
  obs.post(message("kick", "2"));
  assert.equal(obs.rows.length, 1);
  assert.equal(obs.rows[0].attrs["data-id"], "1");
});
