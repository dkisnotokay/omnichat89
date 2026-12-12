/** Команды TTS и синхронизация настроек без окна приложения. */
import assert from "node:assert/strict";
import { test } from "node:test";
import { mockIPC, clearMocks } from "@tauri-apps/api/mocks";
import { emit } from "@tauri-apps/api/event";
import { get } from "svelte/store";
import { initSettingsSync, settings } from "./stores/settings.ts";
import { initTtsListeners, ttsClearQueue, ttsSkip, ttsStatus } from "./stores/tts.ts";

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
