/** Авторизация, команды TTS и синхронизация настроек без окна приложения. */
import assert from "node:assert/strict";
import { test } from "node:test";
import { setImmediate as flush } from "node:timers/promises";
import { mockIPC, clearMocks } from "@tauri-apps/api/mocks";
import { emit } from "@tauri-apps/api/event";
import { get } from "svelte/store";
import { initSettingsSync, settings } from "./stores/settings.ts";
import { initTtsListeners, ttsClearQueue, ttsSkip, ttsStatus } from "./stores/tts.ts";
import { auth, authReady, initAuth, loginTwitch, logoutTwitch } from "./stores/auth.ts";

const profile = { login: "tester", display_name: "Tester", user_id: "1" };

function mockAuth(t, check) {
  t.mock.timers.enable({ apis: ["setTimeout"] });
  globalThis.window = { crypto: globalThis.crypto };
  t.after(() => { clearMocks(); delete globalThis.window; });
  auth.set({ userInfo: profile, loading: false, error: null });
  authReady.set(false);
  const commands = [];
  mockIPC((cmd) => {
    commands.push(cmd);
    if (cmd === "check_twitch_auth") return check();
  }, { shouldMockEvents: true });
  return commands;
}

test("Временная ошибка Twitch сохраняет вход, один отложенный повтор его подтверждает", async (t) => {
  let first = true;
  const commands = mockAuth(t, () => {
    if (first) { first = false; throw "unavailable"; }
    return { ...profile, display_name: "New" };
  });
  await initAuth();
  assert.deepEqual(get(auth).userInfo, profile);
  assert.equal(get(authReady), false);
  t.mock.timers.tick(29_999);
  assert.equal(commands.length, 1);
  t.mock.timers.tick(1);
  await flush();
  assert.equal(get(authReady), true);
  assert.equal(get(auth).userInfo.display_name, "New");
  assert.equal(get(auth).error, null);
  t.mock.timers.tick(60_000);
  assert.deepEqual(commands, ["check_twitch_auth", "check_twitch_auth"]);
});

test("Подтверждённый отказ Twitch просит войти заново и прекращает повторы", async (t) => {
  const commands = mockAuth(t, () => { throw "unauthorized"; });
  await initAuth();
  assert.equal(get(auth).userInfo, null);
  assert.equal(get(auth).error, "unauthorized");
  t.mock.timers.tick(60_000);
  assert.equal(commands.length, 1);
});

test("Если сохранённого входа нет, приглашение войти заново не нужно", async (t) => {
  const commands = mockAuth(t, () => null);
  await initAuth();
  assert.deepEqual(get(auth), { userInfo: null, loading: false, error: null });
  assert.equal(get(authReady), true);
  t.mock.timers.tick(60_000);
  assert.equal(commands.length, 1);
});

test("Ручной выход отменяет отложенный повтор проверки Twitch", async (t) => {
  const commands = mockAuth(t, () => { throw "unavailable"; });
  await initAuth();
  await logoutTwitch();
  t.mock.timers.tick(60_000);
  assert.deepEqual(commands, ["check_twitch_auth", "logout_twitch"]);
  assert.equal(get(auth).userInfo, null);
});

test("Медленная проверка не блокирует старт, её ответ после выхода игнорируется", async (t) => {
  const pending = Promise.withResolvers();
  const commands = mockAuth(t, () => pending.promise);
  let ready = false;
  const startup = initAuth().then(() => { ready = true; });
  await flush();
  t.mock.timers.tick(1_000);
  await flush();
  assert.equal(ready, true);
  await startup;
  assert.equal(get(authReady), false);
  await logoutTwitch();
  pending.resolve(profile);
  await flush();
  await emit("twitch-auth-success", profile);
  assert.equal(get(auth).userInfo, null);
  assert.deepEqual(commands, ["check_twitch_auth", "logout_twitch"]);
});

test("Долгая повторная проверка не дублируется и не сбрасывает новый вход", async (t) => {
  const pending = Promise.withResolvers();
  let calls = 0;
  const commands = mockAuth(t, () => {
    if (++calls === 1) throw "unavailable";
    return pending.promise;
  });
  await initAuth();
  t.mock.timers.tick(30_000);
  await flush();
  t.mock.timers.tick(90_000);
  assert.equal(calls, 2);
  await logoutTwitch();
  await loginTwitch();
  const next = { login: "second", display_name: "Second", user_id: "2" };
  await emit("twitch-auth-success", next);
  pending.reject("unauthorized");
  await flush();
  assert.deepEqual(get(auth), { userInfo: next, loading: false, error: null });
  assert.deepEqual(commands, ["check_twitch_auth", "check_twitch_auth", "logout_twitch", "start_twitch_oauth"]);
});

test("Озвучка выключается сразу, отложенная запись слайдера не включает её после команды из трея", async (t) => {
  t.mock.timers.enable({ apis: ["setTimeout"] });
  globalThis.window = { crypto: globalThis.crypto };
  t.after(() => { clearMocks(); delete globalThis.window; });
  const saved = [];
  mockIPC((cmd, args) => {
    if (cmd === "load_settings") return { ttsEnabled: true };
    assert.equal(cmd, "save_settings");
    saved.push(args.newSettings);
  }, { shouldMockEvents: true });

  await initSettingsSync();
  settings.update((s) => ({ ...s, ttsEnabled: false }));
  assert.equal(saved.length, 1);
  assert.equal(saved[0].ttsEnabled, false);
  settings.update((s) => ({ ...s, ttsEnabled: true }));
  settings.update((s) => ({ ...s, ttsRate: 42 }));
  t.mock.timers.tick(100);
  assert.equal(saved.length, 2);
  await emit("settings-changed", { ...get(settings), ttsEnabled: false });
  t.mock.timers.tick(300);
  assert.equal(saved.length, 3);
  assert.equal(saved[2].ttsEnabled, false);
  assert.equal(saved[2].ttsRate, 42);
});

test("Пропуск и полная остановка вызывают разные команды, статус приходит от плеера", async (t) => {
  globalThis.window = { crypto: globalThis.crypto };
  t.after(() => { clearMocks(); delete globalThis.window; });
  const commands = [];
  mockIPC((cmd) => { commands.push(cmd); }, { shouldMockEvents: true });
  await initTtsListeners();
  await emit("tts-status", { is_speaking: true, queue_size: 3, skipped: 2 });
  await ttsSkip();
  await ttsClearQueue();
  assert.deepEqual(commands, ["tts_skip", "tts_clear_queue"]);
  assert.equal(get(ttsStatus).queue_size, 3);
  const stopped = { is_speaking: false, queue_size: 0, skipped: 0 };
  await emit("tts-status", stopped);
  assert.deepEqual(get(ttsStatus), stopped);
});
