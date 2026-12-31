# Changelog

All notable changes to **Potacord** will be documented in this file.

## [0.1.0] - 2026-12-31

### Added
- **Ultra-lightweight native Windows client in Rust** (`eframe`/`egui` `glow`, zero Electron/WebView, standalone native Windows DLLs).
- **Voice engine (`potacord-voice`)**:
  - Event-driven WASAPI 48 kHz audio (`cpal`) + pure-Rust Opus (`rusty-opus`) + AEAD (`AES-256-GCM` / `XChaCha20-Poly1305` `_rtpsize`) + Discord **DAVE E2EE v1** (`davey`).
  - Per-peer mixing, linear-interpolation resampler, 240 ms VAD hangover, and live per-peer volume control.
  - **Voice Processing Modes**: *Noise Suppression* (100 Hz high-pass + adaptive noise suppressor + AGC, 64 kbps VoIP), *Studio* (unfiltered open mic, 128 kbps Fullband), and *Custom* (live sliders & toggles).
- **Video / Go Live & Watch Stream (`potacord-video`)**:
  - DXGI Desktop Duplication capture + Windows Media Foundation H.264 MFT (async hardware GPU encoders AMD AMF/VCE, NVENC, QuickSync + software fallback).
  - RFC 4588 RTX, RTCP SR/NACK/PLI/FIR, IDR SPS/PPS prepend, and responsive Discord-style Stage Grid.
- **Chat & Media (`potacord-core` + `potacord-ui`)**:
  - Attachments via native Windows file dialog, drag & drop, and `Ctrl+V` clipboard image paste.
  - Unicode & custom server Emoji Picker, inline custom emoji rendering, Discord GIF Picker (trending & search).
  - Animated GIF playback (~15 FPS only when visible), direct media URL inline rendering, clean embeds, live `MESSAGE_UPDATE`/`MESSAGE_DELETE`, and local timezone timestamps.
- **Login**:
  - Native Discord Remote Auth v2 **QR login** (Windows CNG RSA-2048 OAEP-SHA256), Wi-Fi QR helper, Email/Password/2FA, and Token login.
- **System Tray & Native Windows Notifications**:
  - Close `[X]` minimizes to tray keeping voice calls alive at ~0% UI/GPU CPU, with quick Mute/Deafen/Leave/Quit menu.
  - Native Windows balloon/toast notifications with Potacord icon, synthesized 2-tone chime (`winmm`), click-to-open channel, unread/mention badges on guild rail and channel rows, and notification settings (`DMs & mentions` / `All` / `Off` + test button).
- **Themes & Localization**:
  - 5 built-in themes (`Blurple`, `Midnight`, `Emerald`, `Crimson`, `Potato`) and ES/EN UI.
- **Custom Branding & CI**:
  - Custom burning-laptop Potacord logo embedded as PE `.rsrc` `.ico`, tray icon, window icon, and UI branding.
  - GitHub Actions workflow (`.github/workflows/build.yml`) for automated Windows GNU testing, release builds, SHA-256 checksums, and tagged releases.
