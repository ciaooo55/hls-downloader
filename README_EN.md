<div align="center">
  <img src="assets/app-icon.png" alt="HLS Downloader" width="112" />

  <h1>HLS Downloader</h1>

  <p><strong>A native Windows downloader with playback during download and casting.</strong></p>
  <p>Multi-connection HTTP · HLS · DASH · Dual-track muxing · FTP/SFTP · Browser handoff · Local playback · LAN casting</p>

  <p>
    <a href="README.md">简体中文</a> · <strong>English</strong>
  </p>

  <p>
    <a href="https://github.com/ciaooo55/hls-downloader/releases/latest"><img src="https://img.shields.io/badge/Download-GitHub%20Releases-2ea44f?style=for-the-badge&logo=github" alt="Download" /></a>
    <a href="https://github.com/ciaooo55/hls-downloader/actions/workflows/ci.yml"><img src="https://img.shields.io/badge/CI-GitHub%20Actions-2088FF?style=flat-square&logo=githubactions&logoColor=white" alt="CI" /></a>
    <a href="LICENSE"><img src="https://img.shields.io/github/license/ciaooo55/hls-downloader?style=flat-square" alt="License" /></a>
    <img src="https://img.shields.io/badge/platform-Windows%20x64-0078D4?style=flat-square&logo=windows11&logoColor=white" alt="Windows x64" />
    <img src="https://img.shields.io/badge/core-Rust%20%2B%20Slint-000000?style=flat-square&logo=rust&logoColor=white" alt="Rust + Slint" />
  </p>
</div>

---

HLS Downloader is a native Windows desktop download manager that brings multi-connection HTTP/HTTPS file acceleration, HLS/DASH and dual-track streaming media, FTP/FTPS, SFTP, and browser download handoff into one recoverable, persistent task queue.

Downloading is the primary workflow. Start a download from a web video, then play or cast the same task when needed. Closing the player or stopping casting leaves the download running.

Unlike downloaders whose transfers live inside the UI window, HLS Downloader runs active jobs inside an independent background **Rust Core**. The native Rust + Slint workbench, browser extension, and lightweight confirmation/progress windows connect to that Core as clients — so closing the main window, video player, or browser never interrupts active downloads.

## 🚀 Download

Download `HLSDownloader-<version>-Windows-x64.exe` from [GitHub Releases](https://github.com/ciaooo55/hls-downloader/releases/latest) for Windows x64. For browser download takeover and media detection, open the workbench menu (…) and select Browser extensions.

Windows installers are currently unsigned, so install updates manually. When migrating from WiX, back up your data and uninstall the old version first. If you already use the NSIS installer, run the new EXE directly to keep your settings and tasks.

The current source uses NSIS to build a single EXE installer. On first install, the wizard shows a dedicated page for choosing the installation folder. Downloaded files go to your Windows Downloads folder by default. You can change this in Settings or for each download.

### Installation and data

**When switching from a legacy WiX EXE or MSI to NSIS**, exit the app from the system tray, back up `%LOCALAPPDATA%\HLS Downloader\v7`, and uninstall the old version in Windows Settings → Apps. Uninstall keeps your task database and downloads. Run the new EXE to install. For subsequent NSIS upgrades, run the newer EXE directly.

If you used a previous portable build, back up `data` and `downloads` before switching. The installer does not migrate portable tasks. Before upgrading from 10.1.0, finish any active torrent downloads. Version 11.0.0 dropped BitTorrent and magnet support.

### Requirements

| Item | Requirement |
| --- | --- |
| Operating system | Windows 10 or Windows 11 (64-bit) |
| CPU architecture | **x64 only** (bundled native `ffmpeg`, `libmpv`, and `curl-impersonate` binaries target x64) |
| Runtime | Pure native Rust + Slint — no Java / JRE or external runtime required |
| Privileges | NSIS installs for the current user in `%LOCALAPPDATA%\HLSDownloader` by default. Choose a folder your account can write to. |
| Browser | Chrome, Edge (Chromium), or Firefox (Manifest V3) for browser integration |
| Display | 560×360 minimum window; 1024×600 or larger recommended; automatic system DPI scaling with Light, Dark, and System themes |

## ✨ Why HLS Downloader

| | |
| --- | --- |
| ⚡ **Multi-connection speed & resume**<br>Dynamic HTTP Range tail splitting, breakpoint recovery, global and per-task speed limits, and expired presigned URL refresh without losing downloaded bytes. | 🎬 **HLS, DASH & dual-track muxing**<br>VOD/live HLS (`.m3u8`), DASH (`.mpd`), and split video+audio streams (such as Bilibili `.m4s`) with exact quality selection and lossless FFmpeg `.mp4` muxing. |
| 🌐 **Seamless browser handoff**<br>On-video hover quality pills, popup search/category filtering, batch capture, confirmation dialog, and 1-click silent quick download. | 🧠 **Independent Rust Core**<br>Owns SQLite state and DPAPI-encrypted credentials independently of UI windows, with Win32 Job Object child-process cleanup. |
| 📦 **One queue, every protocol**<br>HTTP/HTTPS, HLS/DASH, FTP/FTPS, SFTP (with HTTP/SOCKS proxy tunneling) share named queues and scheduling. | 🧩 **Productive desktop workbench**<br>Collapsible right-side Task Inspector Drawer (live speed curve & segment map), wildcard batch URLs, and CLI. |
| 📺 **Play-while-downloading & LAN cast**<br>A `libmpv` player in a separate window with play-while-downloading support, plus DLNA / Chromecast / TVBox LAN streaming. | 🛟 **Installation and data retention**<br>The installer coordinates running processes and registers the Native Messaging Host. Uninstalling keeps your task database and downloaded files. |

## 🔌 Supported workflows

| Type | Support | Notes |
| --- | :---: | --- |
| HTTP / HTTPS | ✅ | Multi-connection segmented acceleration, dynamic tail split, resume, presigned URL refresh |
| HLS (`.m3u8`) | ✅ | VOD / Live, AES-128 decryption, exact variant selection, lossless `.mp4` muxing |
| DASH (`.mpd` / dual-track `.m4s`) | ✅ | Multi-representation streams & split video+audio concurrent download with FFmpeg `.mp4` muxing |
| FTP / FTPS | ✅ | Multi-connection transfers, resume, HTTP CONNECT / SOCKS proxy tunneling |
| SFTP | ✅ | Native SSH file transfer, host-key verification, and proxy tunneling |
| Browser extensions | ✅ | Chromium (Chrome / Edge) and Firefox Manifest V3 + Native Messaging |
| CLI | ✅ | Batch downloads, task management, and queue controls ([Tools guide](docs/free-edition.md)) |
| Local playback | ✅ | Bundled `libmpv` player in a separate window, including play-while-downloading |
| LAN casting | ✅ | LAN media proxy publishing, DLNA / Chromecast device selection, and TVBox push |
| Subtitle translation | Optional | Real-time web video speech-to-subtitle translation with user API key ([QwenCloud guide](docs/guides/qwencloud-subtitles.md)) |

## 🧭 Get started in three steps

1. Install the desktop app from [Releases](https://github.com/ciaooo55/hls-downloader/releases/latest), then choose the extension for your browser if you want download takeover and media detection.
   - **Firefox** — Select **Add to Firefox** on [Mozilla Add-ons](https://addons.mozilla.org/zh-CN/firefox/addon/hls_downloader/).
   - **Chrome / Edge** — Download the asset ending in `Chromium.zip` from [GitHub Releases](https://github.com/ciaooo55/hls-downloader/releases/latest) and extract it to a permanent folder. Open `chrome://extensions` or `edge://extensions`, enable Developer mode, and select **Load unpacked**. Choose the folder containing `manifest.json`.
2. Click a download link, pick a stream quality pill from the on-page video overlay, or paste URLs / cURL commands and drop task files directly into the workbench.
3. Inspect live speed and segment maps, pause/resume, play locally, or cast over LAN from the workbench — the background Core keeps transfers running even if you close the UI.

## 🌐 How browser handoff works

1. **Direct Multi-Connection & Stream Acceleration:** Ordinary HTTP/HTTPS file downloads, HLS (`.m3u8`), DASH (`.mpd`), and dual-track video+audio streams (such as Bilibili DASH `.m4s`) are handed directly to the desktop **Rust Core** via Native Messaging for multi-connection segmented acceleration, breakpoint resume (including rotated presigned URL refresh), and lossless FFmpeg `.mp4` muxing.
2. **Safe One-Time Payload Preservation:** One-time `POST` form downloads and browser-generated `Blob` / `data:` files are safely handed off after the browser receives the payload, avoiding duplicate `POST` submissions or broken single-use tokens.
3. **Non-Intrusive User Control:** Supports both an interactive confirmation dialog and 1-click **silent quick download** (`静默快速下载`). Holding `Alt` while clicking, turning off auto-takeover in the popup, or matching an excluded site/file rule leaves downloads in the browser untouched.

Once a task is handed off, the browser is no longer the owner of the transfer lifecycle — closing the tab or exiting the browser leaves Core-managed downloads running uninterrupted.

## 🏗️ Architecture

```mermaid
flowchart LR
    B["Chromium / Firefox (MV3)"] -->|Native Messaging| H["Native Host"]
    H <-->|Named Pipe IPC| C["Rust Core"]
    UI["Rust + Slint Workbench / Presenter"] <-->|Named Pipe IPC| C
    CLI["HLSDownloaderCli"] <-->|Named Pipe IPC| C
    C --> DB[(SQLite + DPAPI)]
    C --> E["HTTP · HLS · DASH · FTP · SFTP"]
    C --> M["FFmpeg Muxer · libmpv Player · LAN Cast"]
```

**The Rust Core is the sole owner of download state, SQLite persistence, and DPAPI-encrypted credentials.** The Slint workbench, confirmation/progress HUD windows, Native Messaging Host, and CLI communicate with the Core over overlapped Named Pipe IPC, while external media and helper child processes are isolated with Win32 Job Objects.

## 📁 Repository layout

| Path | Responsibility |
| --- | --- |
| `native_shell/` | Rust Core daemon, SQLite store, multi-protocol transfer engines, and media services |
| `crates/` | Versioned IPC protocol (`hls-protocol`) and shared client library (`hls-client`) |
| `native_clients/` | Native Messaging Host, CLI, updater, and native desktop launcher |
| `native_ui/` | Rust + Slint workbench, inspector drawer, confirmation/progress/completion HUDs, and player UI |
| `extension/` | WXT-based Chromium and Firefox Manifest V3 browser extensions |
| `scripts/` | Windows build, packaging, installer, upgrade, and validation scripts ([Script index](scripts/README.md)) |
| `docs/` | Guides, architecture notes, and release documentation ([Documentation index](docs/README.md)) |
| `config/` | Versioned feature parity and update-signer contracts ([Config overview](config/README.md)) |

## 🛠️ Build from source

Development targets Windows x64 and requires the Rust MSVC toolchain, Visual Studio C++ Build Tools, Node.js, and `pnpm` (no JDK needed). Run the following commands from the repository root:

Run the integrated test suite:

```powershell
.\scripts\build-v7.ps1 -Task test
```

Or test and build individual components:

```powershell
# Rust Core
cargo test --manifest-path native_shell/Cargo.toml --lib

# Native Slint Workbench & Presenter
cargo test --manifest-path native_ui/Cargo.toml

# Browser Extension (Chromium & Firefox)
cd extension
pnpm install --frozen-lockfile
pnpm test
pnpm run build
```

Further documentation:

- [Documentation index](docs/README.md) · [CLI & browser takeover](docs/free-edition.md)
- [Architecture review](docs/architecture/download-first-review/README.md) · [Five iteration implementation log](docs/architecture/download-first-review/iterations.md)
- [Runtime architecture](docs/architecture/v7-architecture.md) · [Module map](docs/architecture/v7-module-map.md) · [Source layout & history](docs/architecture/source-layout-and-history.md)
- [Installation, upgrades & user directories](docs/guides/v7-local-upgrade.md) · [Cache lifecycle & play-while-downloading](docs/guides/download-cache-and-playback.md)
- [Maintenance scripts](scripts/README.md) · [Verification overview](docs/validation/v7-verification.md)

## 🔐 Security, privacy, and lawful use

Only download content that you are authorized to access, store, or process, and comply with applicable laws, website terms of service, and content licenses in your jurisdiction.

Project documents: [LICENSE](LICENSE) · [SECURITY](SECURITY.md) · [PRIVACY](PRIVACY.md) · [TERMS](TERMS.md) · [Third-party notices](THIRD_PARTY_NOTICES.md)

## ⭐ Like the project?

If HLS Downloader is useful to you, consider giving the repository a **Star**. Bug reports, site compatibility feedback, and feature requests are welcome in [Issues](https://github.com/ciaooo55/hls-downloader/issues).

<div align="center">
  <sub>Built with Rust &amp; Slint for fast, resilient downloads and seamless browser handoff on Windows.</sub>
</div>
