/**
 * Svelte store для Twitch авторизации.
 *
 * - Сохраняет ТОЛЬКО информацию о пользователе в localStorage (без токена!)
 * - Токен хранится исключительно на стороне Rust (в памяти + auth.dat)
 * - Слушает Tauri events: twitch-auth-success, twitch-auth-error
 * - При старте вызывает check_twitch_auth для валидации сохранённого токена
 */
import { get, writable } from "svelte/store";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";

/** Информация о пользователе (от Rust после валидации токена) */
export interface TwitchUserInfo {
  login: string;
  display_name: string;
  user_id: string;
}

/** Состояние авторизации */
export interface AuthState {
  /** Информация о пользователе */
  userInfo: TwitchUserInfo | null;
  /** Идёт процесс авторизации */
  loading: boolean;
  /** Текст ошибки */
  error: string | null;
}

const AUTH_STORAGE_KEY = "omnichat-twitch-auth";

/** Загрузить из localStorage (только userInfo, без токена) */
function loadAuthFromStorage(): AuthState {
  try {
    const saved = localStorage.getItem(AUTH_STORAGE_KEY);
    if (saved) {
      const parsed = JSON.parse(saved);
      return {
        userInfo: parsed.userInfo || null,
        loading: false,
        error: null,
      };
    }
  } catch { /* ignore */ }
  return { userInfo: null, loading: false, error: null };
}

/** Стор авторизации */
export const auth = writable<AuthState>(loadAuthFromStorage());

/** Проверка завершена. Автоподключение требует ещё и подтверждённого профиля. */
export const authReady = writable<boolean>(false);

/** Автосохранение в localStorage (только userInfo) */
auth.subscribe((state) => {
  try {
    localStorage.setItem(
      AUTH_STORAGE_KEY,
      JSON.stringify({
        userInfo: state.userInfo,
      })
    );
  } catch { /* ignore */ }
});

const RETRY_DELAY = 30_000;
const STARTUP_GRACE = 750;
let revision = 0;
let retryTimer: ReturnType<typeof setTimeout> | undefined;

function cancelChecks() {
  clearTimeout(retryTimer);
  retryTimer = undefined;
  return ++revision;
}

async function restoreLogin(attempt: number): Promise<void> {
  if (revision !== attempt) return;
  try {
    const userInfo = await invoke<TwitchUserInfo | null>("check_twitch_auth");
    if (revision !== attempt) return;
    auth.set({ userInfo, loading: false, error: null });
    authReady.set(true);
  } catch (reason) {
    if (revision !== attempt || reason === "cancelled") return;
    if (reason === "unauthorized") {
      auth.set({ userInfo: null, loading: false, error: reason });
      authReady.set(true);
      return;
    }
    // Не стираем сохранённое имя. Повтор планируем после ответа, без параллельных запросов.
    auth.update((s) => ({ ...s, error: "unavailable" }));
    retryTimer = setTimeout(() => void restoreLogin(attempt), RETRY_DELAY);
  }
}

/** Проверка сохранённого входа возвращает профиль напрямую. События нужны только для OAuth. */
export async function initAuth(): Promise<void> {
  const attempt = cancelChecks();
  authReady.set(false);
  await listen<TwitchUserInfo>("twitch-auth-success", (event) => {
    if (!get(auth).loading) return;
    auth.set({ userInfo: event.payload, loading: false, error: null });
    authReady.set(true);
  });
  await listen<string>("twitch-auth-error", (event) => {
    if (!get(auth).loading) return;
    auth.update((s) => ({ ...s, loading: false, error: event.payload }));
  });

  // При быстром ответе сразу входим в IRC под аккаунтом. При медленном
  // открываем чат гостем, а проверку оставляем работать в фоне.
  let timer: ReturnType<typeof setTimeout> | undefined;
  await Promise.race([
    restoreLogin(attempt),
    new Promise<void>((resolve) => { timer = setTimeout(resolve, STARTUP_GRACE); }),
  ]);
  clearTimeout(timer);
}

/** Запустить OAuth flow (открывает браузер) */
export async function loginTwitch(): Promise<void> {
  const attempt = cancelChecks();
  auth.update((s) => ({ ...s, loading: true, error: null }));
  try {
    await invoke("start_twitch_oauth");
  } catch (e) {
    if (revision !== attempt) return;
    auth.update((s) => ({ ...s, loading: false, error: String(e) }));
  }
}

/** Выйти из Twitch аккаунта */
export async function logoutTwitch(): Promise<void> {
  cancelChecks();
  auth.set({ userInfo: null, loading: false, error: null });
  authReady.set(true);
  try {
    await invoke("logout_twitch");
  } catch { /* ignore */ }
}
