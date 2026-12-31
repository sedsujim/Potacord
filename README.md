<p align="center">
  <img src="assets/potacord_logo.png" width="220" alt="Potacord Logo" />
</p>

<h1 align="center">Potacord</h1>

<p align="center">
  <strong>Ultra-lightweight native Rust Discord client for Windows</strong><br />
  <em>Part of the PSCordia Apps — built for potatoes, old laptops, and low-CPU gaming sessions.</em>
</p>

<p align="center">
  <img src="https://img.shields.io/badge/Rust-stable--gnu-orange?logo=rust" alt="Rust" />
  <img src="https://img.shields.io/badge/Platform-Windows%2010%2F11%20x64-0078D6?logo=windows" alt="Windows" />
  <img src="https://img.shields.io/badge/License-MIT-green" alt="License: MIT" />
  <img src="https://img.shields.io/github/actions/workflow/status/sedsujim/Potacord/build.yml?branch=main&label=build" alt="Build Status" />
</p>

---

**Potacord** is a native **Rust** Discord client for Windows with **zero Electron**, **zero WebView**, and **zero bundled MinGW/LLVM runtime DLLs**. It adapts the low-memory, low-CPU architecture proven in [**PSCordia**](https://github.com/sedsujim/PSCordia) (`pscordiad` / `PSCD00001`).

## Features

- **Low CPU & RAM footprint** — Native `eframe`/`egui` (`glow`) UI, incremental `READY` parsing, bounded LRU texture/GIF caches, and ~0% UI/GPU CPU while minimized to the system tray.
- **Voice Chat + Discord DAVE E2EE v1** — Event-driven WASAPI 48 kHz audio (`cpal`), pure-Rust Opus (`rusty-opus`), AEAD (`AES-256-GCM` / `XChaCha20-Poly1305` `_rtpsize`), per-peer mixing, adaptive VAD, and live per-peer volume controls.
- **Voice Processing Modes** — Switch live mid-call between:
  - **Noise Suppression** — 100 Hz high-pass filter, adaptive downward expander, and AGC (64 kbps VoIP).
  - **Studio** — Unfiltered open mic, 128 kbps fullband (captures every detail).
  - **Custom** — Fine-tune noise suppression, high-pass, AGC, open mic, music mode, and Opus bitrate.
- **Hardware-Accelerated Go Live & Watch Stream** — DXGI Desktop Duplication + Windows Media Foundation H.264 MFT (prioritizing GPU encoders: AMD AMF/VCE, NVIDIA NVENC, Intel QuickSync, with software fallback), RFC 4588 RTX, RTCP NACK/PLI/FIR, and responsive Stage Grid.
- **Complete Chat & Media** — File picker, drag & drop, `Ctrl+V` clipboard image paste, Unicode + custom server Emoji Picker, inline custom emojis, Discord GIF Picker, animated GIF playback (~15 FPS only when visible), direct media URL inline rendering, live message updates/deletes, and local timezone timestamps.
- **Native Windows Notifications & System Tray** — Windows desktop toast notifications with icon, click-to-open target channel, synthesized 2-tone chime (`winmm`), unread/mention badges on server rail & channels, configurable modes (*DMs & mentions* / *All* / *Off*), and close-to-tray background calls with quick Mute/Deafen/Leave/Quit menu.
- **Multiple Login Methods** — Native Discord Remote Auth v2 **QR login** (Windows CNG RSA-2048 OAEP-SHA256), Wi-Fi QR, Email/Password/2FA, and Token.
- **5 Themes & Bilingual UI** — `Blurple`, `Midnight`, `Emerald`, `Crimson`, and `Potato`, with full **Español / English** support.

## Workspace Layout

| Crate | Purpose |
| :--- | :--- |
| `crates/potacord-core` | Config (`%APPDATA%\Potacord\config.json`), Discord models, REST v9, Gateway v10 (low-RAM parser + voice/stream signaling), Remote Auth v2 QR login, Win32 RAM/CPU metrics. |
| `crates/potacord-voice` | RTP + AEAD `_rtpsize`, DAVE v1 state machine (`davey`), WASAPI audio engine (`cpal` + `rusty-opus` + DSP filters + per-SSRC mixer), Voice Gateway v8 + UDP discovery. |
| `crates/potacord-video` | H.264 Annex-B / Single-NAL / FU-A / RTX / RTCP, DXGI Desktop Duplication capture, Media Foundation H.264 HW/SW encoder & decoder, Stream Engine. |
| `crates/potacord-ui` | Event-driven 4-column Discord UI (`eframe`/`egui`), Login modal, Chat/GIF/Emoji UI, Voice Stage Grid, Go Live/Watch viewer, Win32 System Tray & notifications, Settings (ES/EN, 5 themes). |

## Build & Run (Windows)

Potacord targets `x86_64-pc-windows-gnu` with native Windows `native-tls` (Schannel) — no Visual Studio Build Tools required.

```powershell
# Using the helper script (configures .cargo\bin + GNU dlltool/as shim, runs tests & release build)
.\build.ps1

# Release build only
.\build.ps1 -SkipTests

# Run
.\target\release\potacord.exe
```

Or manually (with GNU `dlltool.exe`, `as.exe`, and `windres.exe` from `w64devkit` or MSYS2 MinGW64 on `PATH`):

```powershell
cargo test --workspace
cargo build --release
.\target\release\potacord.exe
```

### Config & Logs

- **Config:** `%APPDATA%\Potacord\config.json` *(contains your session token — never share or commit it!)*
- **Logs:** `%APPDATA%\Potacord\potacord.log`

## Disclaimer

Potacord is an **unofficial, independent, third-party Discord client** created for educational and performance-research purposes. It is not affiliated with, endorsed by, or sponsored by Discord Inc. Using custom/third-party clients with user tokens may violate Discord's Terms of Service — use at your own risk.

## Credits

- Built with inspiration and core protocol architecture adapted from [**PSCordia**](https://github.com/sedsujim/PSCordia).
- DAVE E2EE powered by [`davey`](https://crates.io/crates/davey).

## License

MIT — see [LICENSE](LICENSE).
