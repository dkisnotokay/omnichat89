# Omnichat89

Lightweight stream chat overlay for **Twitch** and **Kick** — both chats in one window with TTS, OBS overlay, and more.

> 🇷🇺 [Русская версия](README.ru.md)

![Rust](https://img.shields.io/badge/Rust-57.1%25-orange) ![Svelte](https://img.shields.io/badge/Svelte-24.3%25-red) ![TypeScript](https://img.shields.io/badge/TypeScript-12.8%25-blue) ![Windows](https://img.shields.io/badge/Windows-10%2F11-0078D6)

## Features

- **Twitch + Kick** — two chats in one app
- **Viewer counter** — live viewer count for both platforms, no login required (in the app and the OBS overlay)
- **OBS Overlay** — Browser Source for your stream (localhost), syncs settings and moderation in real time
- **TTS** — two engines: Edge TTS (online, neural voices) or **local Windows voices (fully offline)**; filters, queue with skip counter, random voice
- **Customization** — any system font, weight, text outline/shadow, message animations, auto-hide messages after a delay
- **Twitch OAuth** — badges and emotes via Helix API
- **System events** — subs, raids, gifts, highlighted messages
- **Moderation sync** — message deletion, bans, per-platform chat clear (app + overlay)
- **Auto-reconnect** — checks idle connections and retries network failures with delays capped at 30 seconds
- **Localization** — Russian and English UI
- **Secure** — Windows Credential Manager for token storage, CSP, CSRF protection

## Speech controls

- **Skip** cancels the phrase currently being prepared or played. Pressing it during a pause leaves the next phrase alone.
- **Stop all** stops speech on both platforms and clears the queue and skip counter. New messages can still play. Turn off TTS in Settings or the tray to keep it silent.
- **Clear chat** in the title bar clears the app and OBS history. It leaves speech running.

When Twitch or Kick reports a deletion, Omnichat cancels speech for that message and hides quotes of it. Bans and timeouts cancel that viewer's speech in the affected channel.

## Diagnostics

Warnings and errors go to `%LOCALAPPDATA%\com.omnichat.app\logs\omnichat.log`. The two most recent files are limited to 512 KiB each. Entries contain the UTC time, version, module, source line and error category. The files exclude messages, usernames, URLs and tokens.

## Download

Go to [**Releases**](https://github.com/dkisnotokay/omnichat89/releases) and download the latest installer:

| File | Description |
|---|---|
| `Omnichat89_*_x64-setup.exe` | NSIS installer (recommended) |
| `Omnichat89_*_x64_en-US.msi` | MSI installer |

**Requirements:** Windows 10/11 (x64), WebView2 (usually pre-installed)

## OBS Setup

1. Launch the app → Settings → copy the **Overlay URL**
2. OBS → Sources → **Browser Source** → paste the URL
3. Width: **400**, Height: **600**

The overlay syncs settings, messages, and moderation actions in real-time.

## Build from Source

```bash
# Prerequisites: Node.js 20+, Rust, Visual Studio Build Tools
git clone https://github.com/dkisnotokay/omnichat89.git
cd omnichat89
npm install
npm run tauri dev      # Dev mode (hot reload)
npm run tauri build    # Build installer
```

Use Node.js 24 for the frontend tests. Run `npm run test:security` and `npm run test:chat`, then `cargo test --manifest-path src-tauri/Cargo.toml --lib --locked` for Rust tests without playback or live chat connections.

## Tech Stack

| Layer | Technology |
|---|---|
| Desktop framework | Tauri v2 |
| Frontend | Svelte 5 + TypeScript |
| Backend | Rust (tokio, axum, reqwest) |
| Twitch | IRC WebSocket |
| Kick | Pusher WebSocket |
| TTS | Microsoft Edge TTS (WebSocket) / Windows SpeechSynthesis (WinRT, offline) |
| OBS Overlay | HTTP + SSE (axum) |
| Token storage | Windows Credential Manager (keyring) |

## License

MIT
