<div align="center">
  <img src="assets/app-icon.png" alt="HLS Downloader" width="96" />

  <h1>HLS Downloader</h1>

  <p><strong>A fast, lightweight native Windows downloader built for streaming video and everyday files</strong></p>

  <p>
    Multi-connection HTTP · HLS / DASH · Dual-track Muxing · Browser Handoff · Play While Downloading · LAN Casting
  </p>

  <p>
    <a href="https://github.com/ciaooo55/hls-downloader/releases/latest"><img src="https://img.shields.io/github/v/release/ciaooo55/hls-downloader?style=flat-square&logo=github&label=Release&color=2563eb" alt="Latest Release" /></a>
    <a href="https://github.com/ciaooo55/hls-downloader/releases"><img src="https://img.shields.io/github/downloads/ciaooo55/hls-downloader/total?style=flat-square&logo=github&label=Downloads&color=10b981" alt="Total Downloads" /></a>
    <a href="https://github.com/ciaooo55/hls-downloader/actions/workflows/ci.yml"><img src="https://img.shields.io/github/actions/workflow/status/ciaooo55/hls-downloader/ci.yml?branch=main&style=flat-square&logo=githubactions&logoColor=white&label=CI" alt="CI Status" /></a>
    <a href="LICENSE"><img src="https://img.shields.io/github/license/ciaooo55/hls-downloader?style=flat-square&color=6366f1" alt="License" /></a>
    <a href="https://github.com/ciaooo55/hls-downloader/stargazers"><img src="https://img.shields.io/github/stars/ciaooo55/hls-downloader?style=flat-square&logo=github&color=f59e0b" alt="GitHub Stars" /></a>
  </p>

  <p>
    <img src="https://img.shields.io/badge/Windows_10%2F11-x64-0078D4?style=flat-square" alt="Windows 10/11 x64" />
    <img src="https://img.shields.io/badge/Rust_%2B_Slint-Native-18181b?style=flat-square&logo=rust&logoColor=white" alt="Rust + Slint" />
    <a href="https://addons.mozilla.org/zh-CN/firefox/addon/hls_downloader/"><img src="https://img.shields.io/badge/Firefox-Add--on-FF7139?style=flat-square&logo=firefox&logoColor=white" alt="Firefox Add-on" /></a>
    <a href="https://github.com/ciaooo55/hls-downloader/releases/latest"><img src="https://img.shields.io/badge/Chrome_%2F_Edge-MV3_Extension-4285F4?style=flat-square&logo=googlechrome&logoColor=white" alt="Chrome / Edge Extension" /></a>
  </p>

  <p>
    <a href="README.md">简体中文</a> · <strong>English</strong>
    &nbsp;|&nbsp;
    <a href="https://github.com/ciaooo55/hls-downloader/releases/latest">📥 Download</a> ·
    <a href="CHANGELOG.md">📝 Changelog</a> ·
    <a href="docs/README.md">📖 Docs</a> ·
    <a href="https://github.com/ciaooo55/hls-downloader/issues">💬 Issues</a>
  </p>

  <br />

  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/images/workbench-dark.png" />
    <source media="(prefers-color-scheme: light)" srcset="docs/images/workbench-light.png" />
    <img src="docs/images/workbench-light.png" alt="HLS Downloader Desktop Workbench" width="940" />
  </picture>
</div>

<br />

**HLS Downloader** is a native **Rust + Slint** desktop download manager for Windows (no Electron, no Java runtime). It brings multi-connection file downloads, HLS/DASH stream capture and lossless muxing, FTP/SFTP transfers, and browser download handoff into one clean, responsive workbench.

Active downloads live inside an independent background **Rust Core** — **closing the main window, video player, or browser never interrupts ongoing transfers**. Start watching a video while it downloads, or cast it straight to a TV on your local network.

---

## ✨ Key Features

<table>
  <tr>
    <td width="50%" valign="top">
      <strong>⚡ Multi-Connection Speed &amp; Resume</strong><br />
      <sub>Dynamic HTTP Range tail splitting, global and per-task speed limits, and seamless expired presigned URL refresh without losing downloaded bytes.</sub>
    </td>
    <td width="50%" valign="top">
      <strong>🎬 HLS, DASH &amp; Dual-Track Muxing</strong><br />
      <sub>VOD/live HLS (<code>.m3u8</code>), DASH (<code>.mpd</code>), and split video+audio streams (such as Bilibili <code>.m4s</code>) with quality/track picking and lossless FFmpeg <code>.mp4</code> muxing.</sub>
    </td>
  </tr>
  <tr>
    <td width="50%" valign="top">
      <strong>🌐 Seamless Browser Handoff</strong><br />
      <sub>Hover quality pills on web videos, interactive confirmation or 1-click silent quick download, safe one-time <code>POST</code> / <code>Blob</code> handling, and instant <code>Alt</code>-click bypass.</sub>
    </td>
    <td width="50%" valign="top">
      <strong>📺 Play While Downloading &amp; LAN Cast</strong><br />
      <sub>Built-in standalone <code>libmpv</code> player supports playback during download, plus local media proxy casting to DLNA, Chromecast, and TVBox devices.</sub>
    </td>
  </tr>
  <tr>
    <td width="50%" valign="top">
      <strong>📦 One Queue for Every Protocol</strong><br />
      <sub>HTTP/HTTPS, HLS/DASH, FTP/FTPS, and SFTP (with HTTP CONNECT / SOCKS proxy tunneling) share named queues, schedules, wildcard batch URLs, and cURL import.</sub>
    </td>
    <td width="50%" valign="top">
      <strong>🧠 Independent Rust Core</strong><br />
      <sub>SQLite persistence, Windows DPAPI credential encryption, Win32 Job Object child cleanup, real-time speed graphs, segment maps, and a full CLI.</sub>
    </td>
  </tr>
</table>

---

## 🖼️ Interface Preview

<table>
  <tr>
    <td width="50%" align="center">
      <picture>
        <source media="(prefers-color-scheme: dark)" srcset="docs/images/details-dark.png" />
        <source media="(prefers-color-scheme: light)" srcset="docs/images/details-light.png" />
        <img src="docs/images/details-light.png" alt="Real-time speed graph and segment monitor" width="100%" />
      </picture>
      <sub><strong>📊 Real-Time Speed Curve &amp; Segment Monitor</strong></sub>
    </td>
    <td width="50%" align="center">
      <picture>
        <source media="(prefers-color-scheme: dark)" srcset="docs/images/hud-dark.png" />
        <source media="(prefers-color-scheme: light)" srcset="docs/images/hud-light.png" />
        <img src="docs/images/hud-light.png" alt="Browser handoff confirmation dialog and floating progress HUD" width="100%" />
      </picture>
      <sub><strong>🫧 Handoff Confirmation &amp; Floating Progress HUD</strong></sub>
    </td>
  </tr>
</table>

> [!TIP]
> Supports **Light, Dark, and System** themes with automatic high-DPI scaling (the previews above automatically adapt to your GitHub color theme).

---

## 📥 Quick Download

| Component | Target | How to Install |
| :--- | :--- | :--- |
| 🖥️ **Windows Desktop App** | Windows 10 / 11 (x64) | Download `HLSDownloader-*-Windows-x64.exe` from [GitHub Releases](https://github.com/ciaooo55/hls-downloader/releases/latest) |
| 🦊 **Firefox Extension** | Firefox Desktop | Click **Add to Firefox** on [Mozilla Add-ons](https://addons.mozilla.org/zh-CN/firefox/addon/hls_downloader/) |
| 🧩 **Chrome / Edge Extension** | Chromium Browsers | Download `*-Chromium.zip` from [GitHub Releases](https://github.com/ciaooo55/hls-downloader/releases/latest), unzip, enable **Developer mode**, and **Load unpacked** (select the folder containing `manifest.json`) |

> [!NOTE]
> - The desktop app works standalone — browser extensions are optional and only needed for automatic takeover and web media detection. Reload open tabs after installing or updating an extension.
> - Windows installers are currently unsigned; SmartScreen warnings are expected on first run, and checksums are provided in `SHA256SUMS.txt`.
> - Existing NSIS users (`11.0.3` and later) can run the newer EXE directly to upgrade in place while keeping tasks, settings, and downloaded files.

<details>
<summary>🔄 Migrating from older versions (11.0.2 &amp; earlier WiX / Portable / 10.1.0)</summary>

- **Switching from legacy WiX EXE / MSI (`11.0.2` or earlier)**: Exit the app from the system tray, back up `%LOCALAPPDATA%\HLS Downloader\v7`, uninstall the old version in Windows **Settings → Apps** (your task database and downloads are preserved), then run the new EXE installer. See the [11.0.3 migration guide](docs/releases/v11.0.3.md) and [upgrade notes](docs/guides/v7-local-upgrade.md).
- **Previous portable builds**: Exit from the tray and back up `data` and `downloads`; the installer uses a separate user directory and does not auto-migrate portable tasks.
- **Upgrading from `10.1.0` or earlier**: BitTorrent / Magnet support was removed in `11.0.0`. Finish any active torrent tasks before upgrading.

</details>

---

## 🔌 Supported Capabilities

| Feature | Support | Notes |
| :--- | :---: | :--- |
| **HTTP / HTTPS** | ✅ | Multi-connection segmented acceleration, dynamic tail split, resume, presigned URL refresh |
| **HLS (`.m3u8`)** | ✅ | VOD / Live, AES-128 decryption, quality &amp; audio track selection, lossless `.mp4` muxing |
| **DASH (`.mpd` / `.m4s`)** | ✅ | Multi-representation &amp; dual-track video+audio concurrent download with FFmpeg `.mp4` muxing |
| **FTP / FTPS / SFTP** | ✅ | Multi-connection transfers, resume, SSH host-key verification, HTTP CONNECT / SOCKS proxy tunneling |
| **Browser Extensions (MV3)** | ✅ | Chrome / Edge / Firefox media capture, direct GET handoff, safe `POST` / `Blob` preservation, `Alt` bypass |
| **Local Playback &amp; LAN Cast** | ✅ | Standalone `libmpv` play-while-downloading, plus DLNA / Chromecast / TVBox streaming |
| **CLI** | ✅ | Scriptable batch downloads, queue controls, task import/export ([Tools guide](docs/free-edition.md)) |
| **Subtitle Translation** | Optional | Real-time web video speech-to-subtitle with your own API key ([QwenCloud guide](docs/guides/qwencloud-subtitles.md)) |

---

## 🧭 Reference & Development

<details>
<summary>💻 System Requirements</summary>

| Item | Requirement |
| :--- | :--- |
| **OS** | Windows 10 or Windows 11 (64-bit) |
| **Architecture** | **x64 only** (bundled `ffmpeg`, `libmpv`, and `curl-impersonate` target x64) |
| **Runtime** | Pure native Rust + Slint — no Java / JRE or external runtimes needed |
| **Install Scope** | Per-user NSIS installer (default: `%LOCALAPPDATA%\HLSDownloader`; custom writable folders supported) |
| **Display** | 560×360 minimum; 1024×600+ recommended; automatic DPI scaling with Light / Dark / System themes |

</details>

<details>
<summary>🏗️ Architecture &amp; Repository Layout</summary>

**The Rust Core** owns download state, SQLite persistence, and DPAPI-encrypted credentials. The Slint workbench, HUD popups, Native Messaging Host, and CLI communicate with the Core over overlapped Named Pipe IPC, while external helper processes are isolated with Win32 Job Objects.

```mermaid
flowchart LR
    B["Chrome / Edge / Firefox (MV3)"] -->|Native Messaging| H["Native Host"]
    H <-->|Named Pipe IPC| C["Rust Core"]
    UI["Rust + Slint Workbench"] <-->|Named Pipe IPC| C
    CLI["HLSDownloaderCli"] <-->|Named Pipe IPC| C
    C --> DB[(SQLite + DPAPI)]
    C --> E["HTTP · HLS · DASH · FTP · SFTP"]
    C --> M["FFmpeg · libmpv · LAN Cast"]
```

| Path | Responsibility |
| :--- | :--- |
| `native_shell/` | Rust Core daemon, SQLite store, multi-protocol transfer engines, and media services |
| `native_ui/` | Rust + Slint workbench, task inspector drawer, confirmation/progress HUDs, and player UI |
| `crates/` | Versioned IPC protocol (`hls-protocol`) and shared client library (`hls-client`) |
| `native_clients/` | Native Messaging Host, CLI, updater, and native desktop launcher |
| `extension/` | WXT-based Chromium and Firefox Manifest V3 browser extensions |
| `scripts/` | Windows build, NSIS packaging, installer, and validation scripts ([Script index](scripts/README.md)) |
| `docs/` | Guides, architecture notes, and release docs ([Documentation index](docs/README.md)) |
| `config/` | Versioned feature parity and dependency contracts ([Config overview](config/README.md)) |

</details>

<details>
<summary>🛠️ Build from Source &amp; Contributing</summary>

Development targets Windows x64 and requires the **Rust MSVC toolchain**, **Visual Studio C++ Build Tools**, **Node.js**, and **`pnpm`** (see [CONTRIBUTING.md](CONTRIBUTING.md) for pinned versions and engineering guidelines).

```powershell
# Run the integrated test suite
.\scripts\build-v7.ps1 -Task test

# Or test and build individual modules
cargo test --manifest-path native_shell/Cargo.toml --lib
cargo test --manifest-path native_ui/Cargo.toml

cd extension
pnpm install --frozen-lockfile
pnpm test
pnpm run build
```

Further reading: [Documentation index](docs/README.md) · [Runtime architecture](docs/architecture/v7-architecture.md) · [Module map](docs/architecture/v7-module-map.md) · [Cache &amp; play-while-downloading](docs/guides/download-cache-and-playback.md) · [Verification overview](docs/validation/v7-verification.md)

</details>

---

## ⚖️ Lawful Use & License

Only download content you are authorized to access, store, or process, and comply with applicable laws, website terms of service, and content licenses.

Project documents: [LICENSE](LICENSE) · [SECURITY](SECURITY.md) · [PRIVACY](PRIVACY.md) · [TERMS](TERMS.md) · [Third-party Notices](THIRD_PARTY_NOTICES.md)

<div align="center">
  <br />
  <sub>If HLS Downloader helps your workflow, consider giving it a ⭐ <strong>Star</strong>! Bug reports and feature ideas are always welcome in <a href="https://github.com/ciaooo55/hls-downloader/issues">Issues</a>.</sub>
</div>
