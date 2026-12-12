/** Проверки без окон Tauri, аудио и сети. Запуск: npm run test:chat */
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";
import { setImmediate as flushPromises } from "node:timers/promises";
import { runInNewContext } from "node:vm";
import { createConnection } from "./connection.ts";
import { ChatModeration, messageKey } from "./moderation.ts";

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
    style = {};
    innerHTML = "";
    children = [];
    classes = new Set();
    classList = {
      add: (name) => this.classes.add(name),
      contains: (name) => this.classes.has(name),
      toggle: (name, value) => value ? this.classes.add(name) : this.classes.delete(name),
    };
    setAttribute(key, value) { this.attrs[key] = value; }
    getAttribute(key) { return this.attrs[key] ?? null; }
    appendChild(child) { this.children.push(child); }
    removeChild(child) { this.children.splice(this.children.indexOf(child), 1); }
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
  const viewers = new Element();
  const body = new Element();
  Object.defineProperty(chat, "innerHTML", {
    set(value) { assert.equal(value, ""); chat.children.length = 0; },
  });
  runInNewContext(page.match(/<script>([\s\S]+?)<\/script>/)[1], {
    document: {
      body, documentElement: { style: { setProperty() {} } },
      getElementById: (id) => id === "chat" ? chat : id === "viewers" ? viewers : new Element(),
      createElement: () => new Element(),
    },
    window: { location: { port: "8089", search: "" } },
    EventSource: Source, URL, URLSearchParams, CSS: { escape: String },
    setInterval() {}, setTimeout: (callback) => reconnects.push(callback),
  });
  return {
    rows: chat.children,
    counts: () => [...viewers.innerHTML.matchAll(/(\d+)<\/span>/g)].map((match) => Number(match[1])),
    style: body.style,
    settings: (s) => streams["/overlay/settings/stream"].onmessage({ data: JSON.stringify(s) }),
    post: (msg) => streams["/overlay/events"].onmessage({ data: JSON.stringify(msg) }),
    postAt: (msg, lastEventId) => streams["/overlay/events"].onmessage({ data: JSON.stringify(msg), lastEventId }),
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

test("OBS показывает ноль, убирает недоступный счётчик и восстанавливает его независимо от второй платформы", () => {
  const obs = overlay();
  obs.command("viewers:twitch:0", "11");
  obs.command("viewers:kick:42", "12");
  assert.deepEqual(obs.counts(), [0, 42]);
  obs.command("viewers:twitch:null", "13");
  assert.deepEqual(obs.counts(), [42]);
  obs.command("viewers:twitch:5", "14");
  assert.deepEqual(obs.counts(), [5, 42]);
  obs.settings({ showViewerCount: false });
  assert.deepEqual(obs.counts(), []);
});

test("OBS применяет первый и повторный снимки оформления поверх той же истории", () => {
  const obs = overlay();
  obs.settings({ fontSize: 15 });
  assert.equal(obs.style.fontSize, "15px");
  obs.post(message());
  obs.settings({ fontSize: 21, textColor: "#eac321" });
  assert.equal(obs.style.fontSize, "21px");
  assert.equal(obs.style.color, "#eac321");
  assert.equal(obs.rows.length, 1);
});

test("OBS запрашивает пропущенные команды с последнего ID и скрывает цитату", () => {
  const obs = overlay();
  obs.command("ready", "0");
  obs.post(message());
  obs.post(reply());
  assert.match(obs.reconnectControls(), /&v=3&since=0$/);
  obs.command("delete:kick:1", "1");
  assert.equal(obs.rows[1].querySelector(".msg-reply"), null);
  assert.match(obs.reconnectControls(), /&v=3&since=1$/);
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

test("OBS применяет запоздалую ручную очистку только к прежним строкам, включая опоздавшие", () => {
  const obs = overlay();
  obs.command("ready", "8");
  obs.postAt(message(), "8");
  assert.match(obs.reconnectControls(), /since=8$/);
  obs.postAt(message("twitch", "fresh"), "9");
  obs.command("clear", "9");
  obs.postAt(message("kick", "prior"), "8");
  obs.postAt(message("kick", "later"), "9");
  assert.deepEqual(obs.rows.map(row => row.attrs["data-id"]), ["fresh", "later"]);
});

test("OBS разделяет несколько пропущенных команд, в том числе после перезапуска приложения", () => {
  const obs = overlay();
  obs.command("ready", "200");
  obs.postAt(message(), "200");
  obs.reconnectControls();
  // Новый процесс стартовал после перевода часов назад.
  obs.command("clear", "100");
  obs.command("ready", "100");
  assert.equal(obs.rows.length, 0);
  assert.match(obs.reconnectControls(), /since=100$/);
  obs.postAt(message("kick", "prior"), "100");
  obs.postAt(message("kick", "between"), "101");
  obs.postAt(message("kick", "fresh"), "103");
  obs.command("clear", "101");
  obs.command("viewers:kick:0", "102");
  obs.command("clear:kick", "103");
  obs.command("ready", "103");
  assert.deepEqual(obs.rows.map(row => row.attrs["data-id"]), ["between", "fresh"]);
  assert.deepEqual(obs.rows.map(row => row.classes.has("msg-deleted")), [true, false]);
});

test("OBS принимает новые реплики, когда после перевода часов чат подключился раньше команд", () => {
  const obs = overlay();
  obs.command("clear", "200");
  obs.postAt(message(), "200");
  obs.reconnect();
  obs.reconnectControls();
  obs.postAt(message("kick", "fresh"), "102");
  obs.command("clear", "101");
  obs.command("ready", "102");
  assert.deepEqual(obs.rows.map(row => row.attrs["data-id"]), ["fresh"]);
});

for (const command of [
  "clear:kick", "clear_user:kick:Alice",
  'moderation:{"platform":"kick","channel":"room"}',
  'moderation:{"platform":"kick","channel":"room","username":"Alice"}',
]) {
  test("OBS соблюдает границу модерации при разном порядке доставки — " + command, () => {
    const obs = overlay();
    const row = (id) => ({ ...message("kick", id), channel: "room" });
    obs.command("ready", "11");
    obs.postAt(row("1"), "11");
    obs.postAt(message("twitch"), "11");
    obs.reconnectControls();
    obs.postAt(row("2"), "12");
    obs.postAt({ ...reply("kick", "3"), channel: "room" }, "12");
    obs.postAt({ ...reply("kick", "4"), channel: "room", reply_id: "2" }, "12");
    obs.command(command, "12");
    obs.postAt(row("5"), "11");
    obs.postAt(row("6"), "12");
    assert.deepEqual(obs.rows.map(r => r.classes.has("msg-deleted")), [true, false, false, false, false, true, false]);
    assert.equal(obs.rows[3].querySelector(".msg-reply"), null);
    assert.ok(obs.rows[4].querySelector(".msg-reply"));
    obs.command('moderation:{"platform":"kick","channel":"room","id":"7"}', "13");
    obs.postAt(row("7"), "13");
    assert.equal(obs.rows.length, 7);
  });
}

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

// Одинаковые ID и ники у разных каналов не должны связывать их историю.
function channelRows(platform: string, channel: string) {
  return [{ ...message(platform), channel }, { ...reply(platform), channel }];
}

test("Ключ строки нормализует канал и разделяет совпадающие ID разных чатов", () => {
  const row = { ...message("twitch"), channel: "#News" };
  assert.equal(messageKey(row), messageKey({ ...row, channel: "news" }));
  assert.notEqual(messageKey(row), messageKey({ ...row, channel: "other" }));
  assert.notEqual(messageKey(row), messageKey({ ...row, platform: "kick" }));
});

test("OBS не расширяет неполную команду до очистки канала", () => {
  const obs = overlay();
  obs.post({ ...message(), channel: "news" });
  for (const payload of [
    { platform: "kick" }, { platform: "kick", channel: "" },
    { platform: "kick", channel: "news", id: null },
    { platform: "kick", channel: "news", username: "" },
    { platform: "kick", channel: "news", extra: true },
  ]) obs.command("moderation:" + JSON.stringify(payload));
  assert.equal(obs.rows.length, 1);
  assert.ok(!obs.rows[0].classes.has("msg-deleted"));
});

for (const platform of ["twitch", "kick"]) {
  const other = platform === "twitch" ? "kick" : "twitch";
  const rows = [...channelRows(platform, "old"), ...channelRows(platform, "#New"), ...channelRows(other, "new")];
  const events = [
    { platform, channel: "new", username: "ALICE" },
    { platform, channel: "new", id: "1" },
    { platform, channel: "new" },
  ];

  test(platform + ": бан, удаление и очистка не меняют соседние каналы и их цитаты", () => {
    for (const event of events) {
      const mod = new ChatModeration();
      const after = mod.apply(rows, event);
      assert.deepEqual(after.slice(0, 2), rows.slice(0, 2));
      assert.deepEqual(after.slice(4), rows.slice(4));
      assert.equal(after[2].deleted, true);
      assert.equal(after[3].reply_text, null);
      assert.equal(!!after[3].deleted, !("id" in event || "username" in event));
      assert.equal(mod.incoming({ ...reply(platform, "3"), channel: "new" }, []).reply_text, null);
      assert.equal(mod.incoming({ ...reply(platform, "3"), channel: "old" }, after).reply_text, "текст");
      assert.ok(mod.incoming({ ...message(platform, "4"), channel: "new" }, after));
    }
  });

  test(platform + ": OBS применяет восстановленные команды только к нужному каналу", () => {
    for (const event of events) {
      const obs = overlay();
      obs.command("ready", "5");
      rows.forEach(obs.post);
      obs.post({ ...rows[2], channel: "new" });
      assert.equal(obs.rows.length, 6);
      assert.match(obs.reconnectControls(), /&v=3&since=5$/);
      obs.command("moderation:" + JSON.stringify(event), "6");
      assert.deepEqual(obs.rows.map(row => row.classes.has("msg-deleted")),
        [false, false, true, !("id" in event || "username" in event), false, false]);
      assert.ok(obs.rows[1].querySelector(".msg-reply"));
      assert.equal(obs.rows[3].querySelector(".msg-reply"), null);
      assert.ok(obs.rows[5].querySelector(".msg-reply"));
      obs.post({ ...reply(platform, "3"), channel: "old" });
      obs.post({ ...reply(platform, "3"), channel: "new" });
      assert.ok(obs.rows[6].querySelector(".msg-reply"));
      assert.equal(obs.rows[7].querySelector(".msg-reply"), null);
    }
  });
}

test("Удаление до доставки скрывает сообщение только в указанном канале в окне и OBS", () => {
  const mod = new ChatModeration();
  const obs = overlay();
  const event = { platform: "twitch", channel: "#Second", id: "1" };
  mod.apply([], event);
  obs.command("moderation:" + JSON.stringify(event));
  const first = { ...message("twitch"), channel: "first" };
  const second = { ...message("twitch"), channel: "second" };
  assert.equal(mod.incoming(second, []), null);
  assert.ok(mod.incoming(first, []));
  obs.post(second);
  assert.equal(obs.rows.length, 0);
  obs.post(first);
  assert.equal(obs.rows.length, 1);
});
