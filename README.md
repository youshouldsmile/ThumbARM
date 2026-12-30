<p align="center">
  <img src="assets/thumbarm.png" width="128" alt="ThumbARM Logo" />
</p>

<h1 align="center">ThumbARM</h1>

<p align="center">
  <strong>Instant, native Windows 11 ARM64 video thumbnails in File Explorer — written in Rust &amp; C++.</strong>
</p>

<p align="center">
  <a href="LICENSE"><img src="https://img.shields.io/badge/License-MIT-blue.svg" alt="License: MIT" /></a>
  <img src="https://img.shields.io/badge/Platform-Windows%2011%20ARM64-0078D6.svg" alt="Windows 11 ARM64" />
</p>

## Why ThumbARM?

On **Windows 11 ARM64** (Snapdragon X Elite/Plus, NVIDIA N1X, Surface Pro ARM, Parallels ARM), File Explorer (`explorer.exe`) runs as a native ARM64 process. As a result:

1. **Windows Media Foundation** fails to generate thumbnails for many camera and pro video formats — such as **10-bit 4:2:2 H.264/HEVC `.MOV`** (Panasonic Lumix GH5/GH6/GH7/S5II/S9, Sony XAVC, Canon XF-AVC), **ProRes**, **MXF**, and many **MKV** files.
2. Classic x64 Shell Extensions like **Icaros** or **K-Lite Codec Pack** cannot load into ARM64 File Explorer.

**ThumbARM** solves this with a single portable native ARM64 desktop app (`ThumbARM.exe`) containing an embedded 136 KB native ARM64 COM `IThumbnailProvider` DLL (`ThumbARMProvider.dll`) powered by a **3-tier speed engine**.

---

## 3-Tier Speed Engine

```
Video File in Explorer
   │
   ├─► Tier 1 (~4–15 ms, in-process WIC, zero process spawn)
   │     Embedded HD JPEG / Cover Art extraction directly from MP4/MOV atoms:
   │     • Panasonic Lumix (moov → udta → PANA) + automatic portrait rotation (tkhd)
   │     • Camera embedded thumbnails (THM / thmb)
   │     • Standard MP4 / M4V / MOV cover art (meta → ilst → covr)
   │
   ├─► Tier 2 (~15–40 ms, in-process Windows GPU)
   │     Delegates standard 8-bit & 4:2:0 videos (H.264, HEVC, AV1, VP9)
   │     directly to Windows Media Foundation hardware decoding.
   │
   └─► Tier 3 (Universal Fallback — crash-isolated ARM64 FFmpeg)
         Handles ProRes, non-Panasonic 10-bit 4:2:2, MXF, DNxHD, and exotic MKV
         in an isolated child process with a strict 10-second timeout.
```

### Real-World Benchmark (78 × 4K 10-bit 4:2:2 `.MOV` camera files)
| Method | Average per Video | Total (78 files, uncached) |
|---|---|---|
| Default Windows 11 ARM64 | Fails (`0x8004B200`) | Blank icons |
| FFmpeg-only extraction | ~450 ms | ~35 s |
| **ThumbARM (Tier 1 WIC)** | **~4.1 ms** | **0.32 s** |

Once generated, Windows Explorer stores thumbnails in its native `thumbcache_*.db`, making subsequent folder opens instantaneous (**0–4 ms**).

---

## Features

- **Single Portable ARM64 Executable**: `ThumbARM.exe` embeds the native ARM64 COM DLL — no installer, no `.NET` runtime, and no VC++ Redistributable required.
- **No Administrator Privileges Required**: Registers cleanly per-user under `HKCU\Software\Classes` and uninstalls cleanly in 1 click, restoring default Windows handlers.
- **Auto Portrait Rotation**: Reads QuickTime/MP4 `tkhd` display matrices so vertical (9:16) camera clips appear upright.
- **Live Test & Folder Benchmark**: Drag & drop any video file or benchmark an entire folder directly inside the app to inspect which tier handled each file and its exact extraction time.
- **Optional 1-Click FFmpeg ARM64 Setup**: Works out-of-the-box for Tier 1 & Tier 2 without FFmpeg; includes auto-detection, custom path browsing, and 1-click installation via official `winget` (`BtbN.FFmpeg.GPL`) for Tier 3.
- **Explorer Cache Reset**: Built-in button to clear stale `thumbcache_*.db` files and restart File Explorer cleanly.
- **Bilingual UI**: English & Italiano (auto-detected from Windows locale, switchable anytime).

---

## Installation

1. Download **`ThumbARM.exe`** (or `ThumbARM-v1.0.0-windows-arm64.zip`) from the [Releases](https://github.com/youshouldsmile/ThumbARM/releases) page.
2. Verify the download against `SHA256SUMS.txt` if desired.
3. Run `ThumbARM.exe` and click **Enable ThumbARM**.
4. *(Optional)* If previously opened folders still show old blank icons, click **Clear Cache & Restart Explorer** inside the app.

> **SmartScreen Notice**: Because ThumbARM is an unpaid, community open-source binary without a commercial EV code-signing certificate, Windows Defender SmartScreen may show a warning on first launch. You can verify the checksum or build directly from source below.

---

## Privacy & Security

- **100% Local**: Zero telemetry, zero analytics, zero background daemons, and zero network connections unless you explicitly click *Install via Winget* or open the GitHub link.
- **Crash-Isolated**: FFmpeg runs in an isolated child process with `CREATE_NO_WINDOW`, a 20 MB output cap, and a 10-second hard timeout so corrupt video files can never crash or hang `explorer.exe`.
- **Safe Parsing**: All ISO BMFF/MOV atom reads are bounds-checked against integer overflows and malformed lengths.
- **Reproducible Open-Source Builds**: Built via GitHub Actions with `/Brepro`, stripped debug symbols, and path remapping.

---

## Build from Source

### Prerequisites
- Visual Studio 2022 (or Build Tools) with **MSVC ARM64 C++ Build Tools** & Windows 11 SDK
- Rust toolchain with `aarch64-pc-windows-msvc` target (`rustup target add aarch64-pc-windows-msvc`)

### Build Release Package
```powershell
git clone https://github.com/youshouldsmile/ThumbARM.git
cd ThumbARM
./scripts/build-release.ps1 -Version v1.0.0
```
Artifacts (`ThumbARM.exe`, `ThumbARM-v1.0.0-windows-arm64.zip`, `SHA256SUMS.txt`) will be created in `dist/`.

---

## License

Licensed under the [MIT License](LICENSE).
