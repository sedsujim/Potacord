<p align="center"><img src="assets/potacord_logo.png" width="180" alt="Potacord Logo" /></p>

# Potacord

Ultra-lightweight native **Rust** Discord client for **Windows**, adapting the proven low-memory architecture of **PSCordia** (`pscordiad` / `PSCD00001`).

## Goals
- **< 1% CPU in voice calls** (event-driven WASAPI 48 kHz + pure-Rust Opus + AEAD AES-256-GCM / XChaCha20-Poly1305 + Discord DAVE E2EE v1).
- **Hardware-accelerated Go Live & Watch Stream** (DXGI Desktop Duplication + Windows Media Foundation H.264 MFT prioritizing GPU encoders: AMD VCE/AMF, NVENC, QuickSync, with software fallback).
- **Low RAM (~20–40 MB target)** via streaming/incremental `READY` & `READY_SUPPLEMENTAL` parsing and bounded LRU avatar/image caches.
- **Zero Electron / Zero WebView / Zero Visual Studio dependency** (`eframe`/`egui` `glow`, `native-tls` Schannel, `rustup` `stable-x86_64-pc-windows-gnu`).

## Workspace Layout
- `crates/potacord-core` — Config (`%APPDATA%\Potacord\config.json`), Discord models, REST v9, Gateway v10 (incremental low-RAM parser + voice/stream signaling), Win32 RAM/CPU metrics.
- `crates/potacord-voice` — RTP + AEAD `_rtpsize`, DAVE v1 state machine (`davey`), WASAPI audio engine (`cpal` + `rusty-opus` + DC-blocker + adaptive VAD + per-SSRC mixer), Voice Gateway v8 + UDP discovery.
- `crates/potacord-video` — H.264 Annex-B / Single-NAL / FU-A / RFC 4588 RTX / RTCP SR/NACK/PLI/FIR, DXGI Desktop Duplication capture, Media Foundation H.264 HW/SW encoder & decoder, Stream Engine.
- `crates/potacord-ui` — Event-driven 4-column Discord UI (`eframe`/`egui`), Login modal (Email/Password/2FA + Token), Voice Stage Grid, Go Live & Watch Stream viewer, Settings (5 themes including **Potato**, ES/EN).

## Build & Test (Windows)
```powershell
.\build.ps1             # adds .cargo\bin + GNU dlltool/as shim to PATH, tests, builds release
.\build.ps1 -SkipTests  # build release only
.\target\release\potacord.exe
```

Or manually (with matching GNU `dlltool.exe` + `as.exe` from `w64devkit` on `PATH`):
```powershell
cargo test --workspace
cargo build --release
.\target\release\potacord.exe
```

## License
MIT
