<script lang="ts">
  /**
   * App.svelte — корневой компонент.
   *
   * Два режима Twitch:
   * 1. Без авторизации → поле ввода канала, анонимное подключение
   * 2. С авторизацией → автоподключение к каналу пользователя (+ бейджи)
   *
   * Kick: всегда анонимный (поле ввода канала).
   *
   * Оба чата могут работать одновременно — сообщения в общем потоке.
   */
  import { onMount } from "svelte";
  import "./styles/global.css";
  import { getCurrentWindow } from "@tauri-apps/api/window";
  import TitleBar from "./lib/components/TitleBar.svelte";
  import ChatView from "./lib/components/ChatView.svelte";
  import SettingsWindow from "./lib/components/SettingsWindow.svelte";
  import {
    twitchStatus,
    twitchChannel,
    twitchAsyncError,
    kickStatus,
    kickChannel,
    kickAsyncError,
    twitchMessageCount,
    kickMessageCount,
    twitchViewers,
    kickViewers,
    clearAllMessages,
    initChatListeners,
    connectTwitch,
    disconnectTwitch,
    connectKick,
    disconnectKick,
  } from "./lib/stores/chat";
  import { settings, applyCssVariables, initSettingsSync } from "./lib/stores/settings";
  import { auth, authReady, initAuth, loginTwitch, logoutTwitch } from "./lib/stores/auth";
  import { initBadgeListener } from "./lib/stores/chat";
  import { ttsStatus, initTtsListeners, ttsSkip, ttsClearQueue } from "./lib/stores/tts";
  import { overlayServerStatus, initOverlayStatusListener } from "./lib/stores/overlay";
  import { updater, initUpdaterCheck, installUpdate, dismissUpdate } from "./lib/stores/updater";
  import { getStrings } from "./lib/i18n";
  import ContextMenu from "./lib/components/ContextMenu.svelte";
  import twitchIcon from "./lib/assets/twitch-icon.svg";
  import kickIcon from "./lib/assets/kick-icon.svg";

  /** Ссылка на компонент контекстного меню */
  let contextMenu = $state<ContextMenu>();

  let t = $derived(getStrings($settings.language));

  /** Определяем: это окно настроек или главное? */
  const isSettingsView =
    new URLSearchParams(window.location.search).get("view") === "settings";

  /** Имя канала из поля ввода (для анонимного режима Twitch) */
  let twitchInput = $state("");

  /** Имя канала из поля ввода (Kick) */
  let kickInput = $state("");

  /** Только до выбора канала позднее подтверждение входа может запустить подключение. */
  let twitchMode = $state<"auto" | "guest" | "account">("auto");
  let chatReady = $state(false);

  /** Флаг: идёт процесс выхода (отключение + очистка) */
  let loggingOut = $state(false);

  /** Флаг: идёт отключение от Kick */
  let kickDisconnecting = $state(false);

  /** Флаг: ждём проверки токена Twitch перед подключением */
  let twitchPendingAuth = $state(false);

  /** Сообщение об ошибке Twitch (отображается 4 секунды) */
  let twitchError = $state("");

  /** Сообщение об ошибке Kick (отображается 4 секунды) */
  let kickError = $state("");

  /** Таймер автоочистки ошибок */
  let twitchErrorTimer: ReturnType<typeof setTimeout> | null = null;
  let kickErrorTimer: ReturnType<typeof setTimeout> | null = null;

  let ttsFeedback = $state<"stopped" | "error" | "">("");
  const stopped = $derived(ttsFeedback === "stopped" && !$ttsStatus.is_speaking && $ttsStatus.queue_size === 0);
  let ttsFeedbackTimer: ReturnType<typeof setTimeout> | undefined;
  let ttsCommand = 0;

  /** Подтверждение после выполнения команды не блокирует повторные нажатия. */
  async function handleTtsCommand(stopAll: boolean) {
    const id = ++ttsCommand;
    clearTimeout(ttsFeedbackTimer);
    ttsFeedback = "";
    try {
      if (stopAll) await ttsClearQueue();
      else await ttsSkip();
      if (id !== ttsCommand || !stopAll) return;
      ttsFeedback = "stopped";
    } catch {
      if (id !== ttsCommand) return;
      ttsFeedback = "error";
    }
    ttsFeedbackTimer = setTimeout(() => { ttsFeedback = ""; }, ttsFeedback === "error" ? 4000 : 1500);
  }

  /** Показать ошибку Twitch на 4 секунды */
  function showTwitchError(msg: string) {
    twitchError = msg;
    if (twitchErrorTimer) clearTimeout(twitchErrorTimer);
    twitchErrorTimer = setTimeout(() => { twitchError = ""; }, 4000);
  }

  /** Показать ошибку Kick на 4 секунды */
  function showKickError(msg: string) {
    kickError = msg;
    if (kickErrorTimer) clearTimeout(kickErrorTimer);
    kickErrorTimer = setTimeout(() => { kickError = ""; }, 4000);
  }

  onMount(() => {
    // Контекстное меню: блокируем везде, кроме полей ввода каналов
    document.addEventListener("contextmenu", (e) => {
      const target = e.target as HTMLElement;
      if (target.classList.contains("channel-input") && target instanceof HTMLInputElement) {
        e.preventDefault();
        contextMenu?.show(e, target);
      } else {
        e.preventDefault();
      }
    });

    if (isSettingsView) {
      initSettingsSync();
    } else {
      initBadgeListener();
      initOverlayStatusListener();
      initUpdaterCheck();

      // Подписки должны быть готовы до первой попытки, включая сохранённые каналы.
      Promise.all([initChatListeners(), initTtsListeners(), initSettingsSync()]).then(async () => {
        chatReady = true;
        // Kick: подключаемся сразу (не зависит от auth)
        if ($settings.lastKickChannel) {
          kickInput = $settings.lastKickChannel;
          const { slug } = parseChannelInput($settings.lastKickChannel, "kick.com", "Kick");
          if (slug) connectKick(slug);
        }
        // Если проверка затянулась, читаем сохранённый канал гостем.
        twitchInput = $settings.lastTwitchChannel;
        twitchPendingAuth = true;
        await initAuth();
        twitchPendingAuth = false;
        if ((!$authReady || !$auth.userInfo) && $settings.lastTwitchChannel) {
          const { slug } = parseChannelInput($settings.lastTwitchChannel, "twitch.tv", "Twitch");
          if (slug) {
            twitchMode = "guest";
            connectTwitch(slug);
          }
        }
      });
    }
  });

  $effect(() => {
    const err = $kickAsyncError;
    if (err) {
      showKickError(err);
      kickAsyncError.set("");
    }
  });

  /** Показываем асинхронные ошибки Twitch (ROOMSTATE timeout и др.) */
  $effect(() => {
    const err = $twitchAsyncError;
    if (err) {
      showTwitchError(err);
      twitchAsyncError.set("");
    }
  });

  /** Автоподключение Twitch при авторизации (только после подтверждения токена Rust) */
  $effect(() => {
    if (
      !isSettingsView &&
      $authReady &&
      $auth.userInfo &&
      twitchMode === "auto" &&
      !loggingOut &&
      $twitchStatus === "disconnected"
    ) {
      twitchMode = "account";
      twitchPendingAuth = false;
      const login = $auth.userInfo.login;
      twitchInput = `https://twitch.tv/${login}`;
      settings.update(s => ({ ...s, lastTwitchChannel: `https://twitch.tv/${login}` }));
      connectTwitch(login);
    }
  });

  /** Применяем CSS-переменные и alwaysOnTop только в главном окне */
  $effect(() => {
    if (!isSettingsView) {
      applyCssVariables($settings);
      getCurrentWindow().setAlwaysOnTop($settings.alwaysOnTop).catch(() => {});
    }
  });

  // ──────────────────────────────────────────────────────────
  // Утилиты
  // ──────────────────────────────────────────────────────────

  /** Известные хостнеймы платформ */
  const PLATFORM_HOSTS: Record<string, string> = {
    "twitch.tv": "Twitch",
    "www.twitch.tv": "Twitch",
    "kick.com": "Kick",
    "www.kick.com": "Kick",
  };

  /**
   * Извлекает slug канала из URL или возвращает как есть.
   * Возвращает { slug, error }.
   * Если вставлен URL чужой платформы — возвращает ошибку.
   */
  function parseChannelInput(
    input: string,
    expectedHost: string,
    platformName: string
  ): { slug: string; error: string } {
    const value = input.trim().toLowerCase();
    if (!value) return { slug: "", error: "" };

    try {
      const url = new URL(value.startsWith("http") ? value : `https://${value}`);
      const host = url.hostname;

      // Проверяем, не вставлена ли ссылка другой платформы
      const detectedPlatform = PLATFORM_HOSTS[host];
      if (detectedPlatform && host !== expectedHost && host !== `www.${expectedHost}`) {
        const errMsg = $settings.language === "en"
          ? `This is a ${detectedPlatform} link. Paste it in the ${detectedPlatform} field.`
          : `Это ссылка на ${detectedPlatform}. Вставьте в поле ${detectedPlatform}.`;
        return { slug: "", error: errMsg };
      }

      // Извлекаем slug из URL правильной платформы
      if (host === expectedHost || host === `www.${expectedHost}`) {
        const slug = url.pathname.replace(/^\//, "").split("/")[0];
        if (!slug) return { slug: "", error: $settings.language === "en" ? "Could not extract channel from URL" : "Не удалось извлечь канал из URL" };
        return { slug, error: "" };
      }
    } catch {
      // Не URL — используем как slug
    }

    return { slug: value, error: "" };
  }

  // ──────────────────────────────────────────────────────────
  // Twitch handlers
  // ──────────────────────────────────────────────────────────

  /** Подключиться / отключиться от Twitch */
  async function handleTwitchConnect() {
    twitchError = "";

    if ($twitchStatus !== "disconnected") {
      const wasConnected = $twitchStatus === "connected";
      loggingOut = true;
      try {
        await disconnectTwitch();
        settings.update(s => ({ ...s, lastTwitchChannel: "" }));
        if ($kickStatus === "disconnected") {
          clearAllMessages();
        }
        twitchInput = "";
        // Выход из гостевого чата не отзывает подтверждённый позднее вход.
        if (wasConnected && twitchMode === "account" && $auth.userInfo) {
          await logoutTwitch();
        }
      } finally {
        loggingOut = false;
      }
    } else if ($twitchStatus === "disconnected") {
      const { slug, error } = parseChannelInput(twitchInput, "twitch.tv", "Twitch");
      if (error) {
        showTwitchError(error);
        return;
      }
      if (slug) {
        twitchMode = $authReady && $auth.userInfo ? "account" : "guest";
        const displayUrl = `https://twitch.tv/${slug}`;
        twitchInput = displayUrl;
        settings.update(s => ({ ...s, lastTwitchChannel: displayUrl }));
        try {
          await connectTwitch(slug);
        } catch (e) {
          showTwitchError(String(e));
        }
      }
    }
  }

  /** Войти через Twitch */
  async function handleLogin() {
    if ($twitchStatus === "disconnected") twitchMode = "auto";
    await loginTwitch();
  }

  /** Выйти из аккаунта: отключиться + очистить чат + очистить auth */
  async function handleLogout() {
    loggingOut = true;
    try {
      await disconnectTwitch();
      settings.update(s => ({ ...s, lastTwitchChannel: "" }));
      if ($kickStatus === "disconnected") {
        clearAllMessages();
      }
      twitchMode = "auto";
      twitchInput = "";
      await logoutTwitch();
    } finally {
      loggingOut = false;
    }
  }

  function handleTwitchKeydown(e: KeyboardEvent) {
    if (e.key === "Enter") {
      handleTwitchConnect();
    }
  }

  /** Форматировать число зрителей с разделителями тысяч */
  function formatViewers(n: number): string {
    return n.toLocaleString($settings.language === "en" ? "en-US" : "ru-RU");
  }

  // ──────────────────────────────────────────────────────────
  // Kick handlers
  // ──────────────────────────────────────────────────────────

  /** Подключиться / отключиться от Kick */
  async function handleKickConnect() {
    kickError = "";

    if ($kickStatus !== "disconnected") {
      kickDisconnecting = true;
      try {
        await disconnectKick();
        settings.update(s => ({ ...s, lastKickChannel: "" }));
        if ($twitchStatus === "disconnected") {
          clearAllMessages();
        }
        kickInput = "";
      } finally {
        kickDisconnecting = false;
      }
    } else if ($kickStatus === "disconnected") {
      const { slug, error } = parseChannelInput(kickInput, "kick.com", "Kick");
      if (error) {
        showKickError(error);
        return;
      }
      if (slug) {
        const displayUrl = `https://kick.com/${slug}`;
        kickInput = displayUrl;
        settings.update(s => ({ ...s, lastKickChannel: displayUrl }));
        try {
          await connectKick(slug);
        } catch (e) {
          showKickError(String(e));
        }
      }
    }
  }

  function handleKickKeydown(e: KeyboardEvent) {
    if (e.key === "Enter") {
      handleKickConnect();
    }
  }
</script>

<!-- Окно настроек -->
{#if isSettingsView}
  <SettingsWindow />

<!-- Главное окно (чат) -->
{:else}
  <main>
    <TitleBar />

    <!-- Баннер обновления (появляется, когда найдена новая версия) -->
    {#if $updater.stage === "available"}
      <div class="update-bar">
        <span class="update-text">⬆ {t.updateAvailable} {$updater.version}</span>
        <button class="update-btn primary" onclick={() => installUpdate()}>{t.updateNow}</button>
        <button class="update-btn" onclick={() => dismissUpdate()}>{t.updateLater}</button>
      </div>
    {:else if $updater.stage === "downloading"}
      <div class="update-bar">
        <span class="update-text">{t.updateDownloading}... {$updater.progress}%</span>
        <div class="update-progress"><div class="update-progress-fill" style="width: {$updater.progress}%"></div></div>
      </div>
    {:else if $updater.stage === "ready"}
      <div class="update-bar">
        <span class="update-text">{t.updateReady}</span>
      </div>
    {/if}

    <!-- ═══════════════════════════════════════════════════ -->
    <!-- TWITCH BAR                                         -->
    <!-- ═══════════════════════════════════════════════════ -->

    <!-- Состояние: Идёт выход из аккаунта Twitch -->
    {#if loggingOut}
      <div class="connect-bar">
        <img class="platform-badge-icon" src={twitchIcon} alt="Twitch" />
        <span class="status-text busy">{t.disconnecting}</span>
      </div>

    <!-- Состояние: Идёт авторизация (ждём OAuth callback) -->
    {:else if $auth.loading}
      <div class="connect-bar">
        <img class="platform-badge-icon" src={twitchIcon} alt="Twitch" />
        <span class="status-text busy">{t.authorizing}</span>
      </div>

    <!-- Twitch: идёт подключение или ожидание авторизации -->
    {:else if !chatReady || twitchPendingAuth}
      <div class="connect-bar">
        <img class="platform-badge-icon" src={twitchIcon} alt="Twitch" />
        <span class="status-text busy">{t.connecting}</span>
      </div>
    {:else if $twitchStatus === "connecting" || $twitchStatus === "reconnecting"}
      <div class="connect-bar">
        <img class="platform-badge-icon" src={twitchIcon} alt="Twitch" />
        <span class="status-text busy" role="status">
          {$twitchStatus === "reconnecting" ? t.reconnectingTo : t.connectingTo} #{$twitchChannel}…
        </span>
        <button class="connect-btn connected" title={t.cancelConnection} aria-label={t.cancelConnection}
          onclick={handleTwitchConnect}>✕</button>
      </div>
      {#if $auth.error === "unauthorized"}
        <div class="error-bar" role="status">{t.reloginTwitch}</div>
      {/if}

    <!-- Twitch: ввод канала / подключён -->
    {:else}
      <div class="connect-bar">
        <img class="platform-badge-icon" src={twitchIcon} alt="Twitch" />
        <input
          type="text"
          class="channel-input"
          class:input-error={!!twitchError}
          placeholder={t.twitchPlaceholder}
          bind:value={twitchInput}
          onkeydown={handleTwitchKeydown}
          oninput={() => { twitchError = ""; }}
          disabled={$twitchStatus === "connected"}
        />
        <button
          class="connect-btn"
          class:connected={$twitchStatus === "connected"}
          onclick={handleTwitchConnect}
        >
          {#if $twitchStatus === "connected"}
            ✕
          {:else}
            →
          {/if}
        </button>
      </div>

      {#if twitchError}
        <div class="error-bar">{twitchError}</div>
      {:else}
        <div class="status-bar">
          <button
            class="auth-btn login"
            onclick={$auth.userInfo ? handleLogout : handleLogin}
            disabled={$twitchStatus === "connected" && (!!$auth.userInfo || !$auth.error)}
          >
            {#if $auth.userInfo}
              {$auth.userInfo.display_name}{#if $twitchStatus === "disconnected"} · {t.logout}{/if}
            {:else if $auth.error === "unauthorized"}
              {t.reloginTwitch}
            {:else}
              {t.loginTwitch}
            {/if}
          </button>

          {#if $twitchStatus === "connected"}
            <span class="status-separator">│</span>
            <span class="status-dot connected"></span>
            <span>#{$twitchChannel}</span>
            {#if $settings.showViewerCount && $twitchViewers != null}
              <span class="viewer-count">👁 {formatViewers($twitchViewers)}</span>
            {/if}
            <span class="msg-count">{$twitchMessageCount} {t.msgCount}</span>
          {/if}
        </div>
      {/if}
    {/if}

    <!-- ═══════════════════════════════════════════════════ -->
    <!-- KICK BAR                                           -->
    <!-- ═══════════════════════════════════════════════════ -->

    <!-- Kick: идёт отключение -->
    {#if kickDisconnecting}
      <div class="connect-bar">
        <img class="platform-badge-icon" src={kickIcon} alt="Kick" />
        <span class="status-text busy">{t.disconnecting}</span>
      </div>

    <!-- Kick: идёт подключение -->
    {:else if !chatReady}
      <div class="connect-bar">
        <img class="platform-badge-icon" src={kickIcon} alt="Kick" />
        <span class="status-text busy">{t.connecting}</span>
      </div>
    {:else if $kickStatus === "connecting" || $kickStatus === "reconnecting"}
      <div class="connect-bar">
        <img class="platform-badge-icon" src={kickIcon} alt="Kick" />
        <span class="status-text busy" role="status">
          {$kickStatus === "reconnecting" ? t.reconnectingTo : t.connectingTo} #{$kickChannel}…
        </span>
        <button class="connect-btn connected" title={t.cancelConnection} aria-label={t.cancelConnection}
          onclick={handleKickConnect}>✕</button>
      </div>

    <!-- Kick: ввод канала / подключён -->
    {:else}
      <div class="connect-bar">
        <img class="platform-badge-icon" src={kickIcon} alt="Kick" />
        <input
          type="text"
          class="channel-input"
          class:input-error={!!kickError}
          placeholder={t.kickPlaceholder}
          bind:value={kickInput}
          onkeydown={handleKickKeydown}
          oninput={() => { kickError = ""; }}
          disabled={$kickStatus === "connected"}
        />
        <button
          class="connect-btn"
          class:connected={$kickStatus === "connected"}
          onclick={handleKickConnect}
        >
          {#if $kickStatus === "connected"}
            ✕
          {:else}
            →
          {/if}
        </button>
      </div>

      {#if kickError}
        <div class="error-bar">{kickError}</div>
      {:else if $kickStatus === "connected"}
        <div class="status-bar">
          <span class="status-dot connected"></span>
          <span>#{$kickChannel}</span>
          {#if $settings.showViewerCount && $kickViewers != null}
            <span class="viewer-count">👁 {formatViewers($kickViewers)}</span>
          {/if}
          <span class="msg-count">{$kickMessageCount} {t.msgCount}</span>
        </div>
      {/if}
    {/if}

    <!-- Оверлей не смог занять порт: чат в OBS работать не будет -->
    {#if $overlayServerStatus && !$overlayServerStatus.running}
      <div class="overlay-warning" title={t.overlayPortBusyHint}>
        <span class="overlay-warning-title">⚠ {t.overlayPortBusy} ({$overlayServerStatus.port})</span>
        <span class="overlay-warning-hint">{t.overlayPortBusyHint}</span>
      </div>
    {/if}

    <!-- TTS Controls (видимый когда TTS включён) -->
    {#if $settings.ttsEnabled}
      <div class="tts-bar">
        <span class="tts-label">TTS</span>
        {#if $ttsStatus.is_speaking}
          <span class="tts-speaking">&#9654;</span>
        {/if}
        {#if $ttsStatus.queue_size > 0}
          <span class="tts-queue">{t.ttsQueue}: {$ttsStatus.queue_size}</span>
        {/if}
        {#if $ttsStatus.skipped > 0}
          <span class="tts-skipped" title={t.ttsSkippedHint}>{t.ttsSkipped}: {$ttsStatus.skipped}</span>
        {/if}
        <div class="tts-buttons">
          <button class="tts-btn" title={t.ttsSkipHint} onclick={() => handleTtsCommand(false)}>{t.ttsSkip}</button>
          <button
            class="tts-btn"
            class:cleared={stopped}
            title={t.ttsClearHint}
            aria-label={t.ttsClear}
            onclick={() => handleTtsCommand(true)}
          >
            {stopped ? t.ttsCleared : t.ttsClear}
          </button>
        </div>
      </div>
      {#if ttsFeedback === "error"}
        <div class="error-bar" role="alert">{t.ttsCommandError}</div>
      {/if}
    {/if}

    <ChatView />
    <ContextMenu bind:this={contextMenu} />
  </main>
{/if}

<style>
  main {
    display: flex;
    flex-direction: column;
    height: 100vh;
    color: var(--text-color, #e0e0e0);
    overflow: hidden;
    background-color: transparent;
  }

  .connect-bar {
    display: flex;
    align-items: center;
    gap: 8px;
    padding: 8px 12px;
    background: #16213e;
    border-bottom: 1px solid rgba(255, 255, 255, 0.08);
    flex-shrink: 0;
  }

  .platform-badge-icon {
    width: 18px;
    height: 18px;
    flex-shrink: 0;
    border-radius: 3px;
  }

  .channel-input {
    flex: 1;
    background: rgba(255, 255, 255, 0.08);
    border: 1px solid rgba(255, 255, 255, 0.12);
    border-radius: 6px;
    padding: 7px 12px;
    color: var(--text-color, #e0e0e0);
    font-size: 0.85rem;
    outline: none;
    transition: border-color 0.2s;
  }

  .channel-input:focus {
    border-color: var(--accent-color, #667eea);
  }

  .channel-input:disabled {
    opacity: 0.5;
  }

  .connect-btn {
    width: 34px;
    height: 34px;
    border: none;
    border-radius: 6px;
    background: var(--accent-color, #667eea);
    color: white;
    font-size: 1.1rem;
    cursor: pointer;
    display: flex;
    align-items: center;
    justify-content: center;
    transition: background 0.2s;
    flex-shrink: 0;
  }

  .connect-btn:hover {
    background: var(--accent-hover, #764ba2);
  }

  .connect-btn.connected {
    background: #e74c3c;
  }

  .connect-btn.connected:hover {
    background: #c0392b;
  }

  .connect-btn:disabled {
    opacity: 0.5;
    cursor: not-allowed;
  }

  .status-bar {
    display: flex;
    align-items: center;
    gap: 8px;
    padding: 4px 12px;
    background: #141c30;
    font-size: 0.75rem;
    color: var(--text-muted, #888);
    border-bottom: 1px solid rgba(255, 255, 255, 0.05);
    flex-shrink: 0;
  }

  .status-dot {
    width: 6px;
    height: 6px;
    border-radius: 50%;
    background: #888;
    flex-shrink: 0;
  }

  .status-dot.connected {
    background: #2ecc71;
  }

  .msg-count {
    margin-left: auto;
    white-space: nowrap;
  }

  .viewer-count {
    white-space: nowrap;
    color: #2ecc71;
  }

  .status-text.busy {
    flex: 1;
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
    font-size: 0.85rem;
    color: var(--text-muted, #888);
    animation: pulse 1s ease-in-out infinite;
  }

  @keyframes pulse {
    0%, 100% { opacity: 0.5; }
    50% { opacity: 1; }
  }

  /* --- Auth --- */
  .auth-btn {
    border: none;
    border-radius: 4px;
    padding: 2px 8px;
    font-size: 0.7rem;
    cursor: pointer;
    transition: opacity 0.2s;
  }

  .auth-btn:hover {
    opacity: 0.8;
  }

  .auth-btn:disabled {
    opacity: 0.5;
    cursor: not-allowed;
  }

  .auth-btn.login {
    background: #9146ff;
    color: white;
  }

  .status-separator {
    color: rgba(255, 255, 255, 0.15);
    margin: 0 2px;
  }

  /* --- Ошибки --- */
  .error-bar {
    padding: 4px 12px;
    font-size: 0.75rem;
    color: #e74c3c;
    background: #1e1520;
    border-bottom: 1px solid rgba(231, 76, 60, 0.2);
    flex-shrink: 0;
  }

  .input-error {
    border-color: #e74c3c !important;
  }

  /* --- Баннер обновления --- */
  .update-bar {
    display: flex;
    align-items: center;
    gap: 8px;
    padding: 6px 12px;
    /* Сплошной цвет: окно прозрачное, сквозь полупрозрачную подложку
       просвечивал бы рабочий стол или игра */
    background: #232a47;
    border-left: 3px solid #667eea;
    border-bottom: 1px solid rgba(255, 255, 255, 0.06);
    font-size: 0.78rem;
    color: var(--text-color, #e0e0e0);
    flex-shrink: 0;
  }

  .update-text {
    font-weight: 600;
  }

  .update-btn {
    margin-left: auto;
    border: none;
    background: rgba(255, 255, 255, 0.12);
    color: var(--text-color, #e0e0e0);
    font-size: 0.75rem;
    padding: 3px 10px;
    border-radius: 4px;
    cursor: pointer;
    white-space: nowrap;
  }

  .update-btn + .update-btn {
    margin-left: 0;
  }

  .update-btn:hover {
    background: rgba(255, 255, 255, 0.2);
  }

  .update-btn.primary {
    background: var(--accent-color, #667eea);
    color: #fff;
  }

  .update-btn.primary:hover {
    background: var(--accent-hover, #764ba2);
  }

  .update-progress {
    flex: 1;
    height: 4px;
    background: rgba(255, 255, 255, 0.15);
    border-radius: 2px;
    overflow: hidden;
  }

  .update-progress-fill {
    height: 100%;
    background: var(--accent-color, #667eea);
    transition: width 0.2s;
  }

  /* --- Предупреждение о занятом порте оверлея --- */
  .overlay-warning {
    display: flex;
    flex-direction: column;
    gap: 2px;
    padding: 6px 12px;
    /* Сплошной цвет, как у соседних панелей: фон окна прозрачный,
       через полупрозрачную подложку просвечивал бы рабочий стол */
    background: #2e2114;
    border-left: 3px solid #e67e22;
    border-bottom: 1px solid rgba(255, 255, 255, 0.06);
    flex-shrink: 0;
  }

  .overlay-warning-title {
    font-size: 0.78rem;
    font-weight: 600;
    color: #e67e22;
  }

  .overlay-warning-hint {
    font-size: 0.7rem;
    color: var(--text-muted, #888);
    line-height: 1.3;
  }

  /* --- TTS Bar --- */
  .tts-bar {
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    gap: 8px;
    padding: 5px 12px;
    background: #141c30;
    font-size: 0.8rem;
    color: var(--text-muted, #888);
    border-bottom: 1px solid rgba(255, 255, 255, 0.06);
    flex-shrink: 0;
  }

  .tts-label {
    font-weight: 700;
    color: var(--accent-color, #667eea);
    font-size: 0.8rem;
  }

  .tts-speaking {
    color: #53fc18;
    animation: pulse 1s ease-in-out infinite;
  }

  .tts-queue {
    font-size: 0.75rem;
  }

  .tts-skipped {
    font-size: 0.75rem;
    color: #e67e22;
    cursor: help;
  }

  .tts-buttons {
    margin-left: auto;
    display: flex;
    gap: 4px;
  }

  .tts-btn {
    border: none;
    background: rgba(255, 255, 255, 0.07);
    color: var(--text-muted, #888);
    font-size: 0.75rem;
    cursor: pointer;
    padding: 4px 8px;
    border-radius: 4px;
    white-space: nowrap;
  }

  .tts-btn:hover {
    background: rgba(255, 255, 255, 0.14);
    color: var(--text-color, #e0e0e0);
  }

  /* Подтверждение очистки очереди TTS */
  .tts-btn.cleared {
    background: rgba(46, 204, 113, 0.2);
    color: #2ecc71;
  }
</style>
