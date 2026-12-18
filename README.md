<div align="center">
  <img src="assets/app-icon.png" alt="HLS Downloader" width="96" />

  <h1>HLS Downloader</h1>

  <p><strong>轻量、快速的 Windows 原生下载器，专为网页视频与日常大文件而生</strong></p>

  <p>
    多线程加速 · HLS / DASH 流媒体 · 双轨无损合流 · 浏览器接管 · 边下边播 · 局域网投屏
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
    <strong>简体中文</strong> · <a href="README_EN.md">English</a>
    &nbsp;|&nbsp;
    <a href="https://github.com/ciaooo55/hls-downloader/releases/latest">📥 下载安装包</a> ·
    <a href="CHANGELOG.md">📝 更新日志</a> ·
    <a href="docs/README.md">📖 完整文档</a> ·
    <a href="https://github.com/ciaooo55/hls-downloader/issues">💬 反馈与建议</a>
  </p>

  <br />

  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/images/workbench-dark.png" />
    <source media="(prefers-color-scheme: light)" srcset="docs/images/workbench-light.png" />
    <img src="docs/images/workbench-light.png" alt="HLS Downloader 桌面工作台" width="940" />
  </picture>
</div>

<br />

**HLS Downloader** 是一款纯原生 **Rust + Slint** 打造的 Windows 下载器（不套 Electron、无需 Java 运行库），把日常大文件多线程下载、网页 HLS/DASH 流媒体抓取合流、FTP/SFTP 传输和浏览器接管收进同一个清爽顺手的桌面工作台。

下载引擎在后台独立常驻运行——**关掉主窗口、关掉浏览器甚至退出播放器，正在下载的任务依然稳稳继续**；视频下到一半就能直接边下边播，或者一键投到局域网电视上看。

---

## ✨ 核心特性

<table>
  <tr>
    <td width="50%" valign="top">
      <strong>⚡ 多线程加速 &amp; 断点续传</strong><br />
      <sub>动态尾块拆分跑满带宽，支持全局/单任务限速。遇到临时签名链接过期，支持手动或浏览器辅助刷新地址接着下，已下载进度不丢失。</sub>
    </td>
    <td width="50%" valign="top">
      <strong>🎬 流媒体抓取 &amp; 双轨无损合流</strong><br />
      <sub>原生解析点播/直播 HLS（<code>.m3u8</code>）、DASH（<code>.mpd</code>）与音视频分离双轨流（如 Bilibili <code>.m4s</code>），自由选择画质和音轨，FFmpeg 无损封装 <code>.mp4</code>。</sub>
    </td>
  </tr>
  <tr>
    <td width="50%" valign="top">
      <strong>🌐 无打扰的浏览器接管</strong><br />
      <sub>网页视频悬停画质胶囊一键抓取，支持标准确认窗与静默快速下载。一次性 <code>POST</code> 表单与 <code>Blob</code> 导出安全保全，按住 <code>Alt</code> 点击可随时绕过。</sub>
    </td>
    <td width="50%" valign="top">
      <strong>📺 边下边播 &amp; 局域网投屏</strong><br />
      <sub>内置独立窗口 <code>libmpv</code> 播放器，支持兼容流媒体与 Range 文件边下边看；支持发布局域网代理并推送到 DLNA、Chromecast 与 TVBox 设备。</sub>
    </td>
  </tr>
  <tr>
    <td width="50%" valign="top">
      <strong>📦 全协议统一队列</strong><br />
      <sub>HTTP/HTTPS、HLS/DASH、FTP/FTPS、SFTP（支持 HTTP CONNECT / SOCKS 代理隧道）共享命名队列与定时计划，支持通配符批量建任务与 cURL 导入。</sub>
    </td>
    <td width="50%" valign="top">
      <strong>🧠 独立 Rust Core 守护</strong><br />
      <sub>SQLite 持久化任务库 + Windows DPAPI 凭据加密，通过 Win32 Job Object 托管子进程不留残留；配备实时速率曲线、分段监控与命令行 CLI。</sub>
    </td>
  </tr>
</table>

---

## 🖼️ 界面预览

<table>
  <tr>
    <td width="50%" align="center">
      <picture>
        <source media="(prefers-color-scheme: dark)" srcset="docs/images/details-dark.png" />
        <source media="(prefers-color-scheme: light)" srcset="docs/images/details-light.png" />
        <img src="docs/images/details-light.png" alt="实时速率曲线与多线程分段监控" width="100%" />
      </picture>
      <sub><strong>📊 实时速率曲线 &amp; 多线程分段监控</strong></sub>
    </td>
    <td width="50%" align="center">
      <picture>
        <source media="(prefers-color-scheme: dark)" srcset="docs/images/hud-dark.png" />
        <source media="(prefers-color-scheme: light)" srcset="docs/images/hud-light.png" />
        <img src="docs/images/hud-light.png" alt="浏览器接管确认与轻量悬浮进度窗" width="100%" />
      </picture>
      <sub><strong>🫧 浏览器接管确认 &amp; 轻量悬浮进度窗</strong></sub>
    </td>
  </tr>
</table>

> [!TIP]
> 应用原生支持 **浅色 / 深色 / 跟随系统** 三种外观模式与高 DPI 自动缩放（以上预览图已随 GitHub 当前主题自动切换）。

---

## 📥 快速下载

| 组件 | 适用环境 | 获取与安装 |
| :--- | :--- | :--- |
| 🖥️ **Windows 桌面端** | Windows 10 / 11 (x64) | 前往 [GitHub Releases](https://github.com/ciaooo55/hls-downloader/releases/latest) 下载 `HLSDownloader-*-Windows-x64.exe` 运行安装 |
| 🦊 **Firefox 扩展** | Firefox 桌面版 | 在 [Mozilla 附加组件商店](https://addons.mozilla.org/zh-CN/firefox/addon/hls_downloader/) 点击「添加到 Firefox」 |
| 🧩 **Chrome / Edge 扩展** | Chrome / Edge 等 Chromium 浏览器 | 在 [GitHub Releases](https://github.com/ciaooo55/hls-downloader/releases/latest) 下载 `*-Chromium.zip` 解压，打开扩展页开启「开发者模式」→「加载已解压的扩展」选择含 `manifest.json` 的目录 |

> [!NOTE]
> - 桌面端可独立使用：只粘贴链接、导入 cURL 或批量下载时无需安装扩展；安装或重载扩展后，刷新原网页再播放视频即可生效。
> - Windows 安装包暂未购买商业代码签名，首次运行如遇 SmartScreen 提示属正常情况，可按发布页的 `SHA256SUMS.txt` 校验文件完整性。
> - 已安装 NSIS 版本（`11.0.3` 及以上）的用户直接运行新版 EXE 即可原地覆盖升级，任务、设置与下载文件全部保留。

<details>
<summary>🔄 从旧版本迁移（11.0.2 及更早的 WiX 安装版 / 便携版 / 10.1.0）</summary>

- **从旧版 WiX EXE / MSI（11.0.2 及更早）升级**：先从系统托盘完全退出程序，建议备份 `%LOCALAPPDATA%\HLS Downloader\v7`，在 Windows「设置 → 应用」中卸载旧版（卸载会保留任务库与下载文件），再运行新版 EXE 安装。详见 [11.0.3 迁移说明](docs/releases/v11.0.3.md) 与 [安装与升级指南](docs/guides/v7-local-upgrade.md)。
- **从旧版便携版迁移**：退出托盘并备份原目录下的 `data` 与 `downloads`；安装版使用独立用户目录，不会自动迁移便携版任务。
- **从 10.1.0 及更早版本升级**：自 `11.0.0` 起已移除 BitTorrent / Magnet 支持，升级前请先处理未完成的种子任务。

</details>

---

## 🔌 支持协议与功能

| 类型 | 支持 | 说明 |
| :--- | :---: | :--- |
| **HTTP / HTTPS** | ✅ | 多线程分段加速、动态尾块切分、断点续传、过期签名链接刷新续传 |
| **HLS（`.m3u8`）** | ✅ | 点播 / 直播、AES-128 解密、画质与音轨选择、FFmpeg 无损 `.mp4` 封装 |
| **DASH（`.mpd` / `.m4s`）** | ✅ | 多轨道流媒体与音视频分离双轨并发下载、自动无损混流 `.mp4` |
| **FTP / FTPS / SFTP** | ✅ | 多连接传输、断点续传、SSH 主机密钥校验、HTTP CONNECT / SOCKS 代理隧道 |
| **浏览器接管（MV3）** | ✅ | Chrome / Edge / Firefox 网页嗅探、GET 直连接管、`POST` / `Blob` 安全移交、`Alt` 绕过 |
| **本地播放 &amp; 局域网投屏** | ✅ | 独立窗口 `libmpv` 边下边播，支持 DLNA / Chromecast / TVBox 推送 |
| **命令行工具（CLI）** | ✅ | 批量建任务、队列控制与任务导入导出（见 [CLI 与高级工具指南](docs/free-edition.md)） |
| **在线字幕翻译** | 可选 | 网页视频实时语音识别与字幕翻译，需自备 API Key（见 [QwenCloud 配置指南](docs/guides/qwencloud-subtitles.md)） |

---

## 🧭 更多信息与开发者指南

<details>
<summary>❓ 常见问题与快捷操作</summary>

| 遇到的问题 | 解决办法 |
| :--- | :--- |
| 添加任务后列表里看不到 | 检查左侧状态/队列筛选与顶部搜索框；添加提示「已隐藏」时点击「查看全部」即可清除筛选。 |
| 链接失效或签名过期中断 | 选中任务按 `Enter` 打开「详情与日志」，填入新链接点击「更新并继续」，或右键选择「刷新下载地址（浏览器辅助）」。 |
| 扩展提示未检测到桌面端 | 先启动对应版本的桌面程序，再在扩展弹窗中点击「重新检测」或「重试连接」。 |
| 找不到下载好的文件 | 在任务上右键选择「打开所在位置」（默认保存到 Windows「下载」文件夹，可在设置中修改）。 |
| 只想删记录不想删文件 | 「删除任务」仅清理过程缓存并保留成品文件；「删除任务和文件」才会同时删除本地成品。 |

</details>

<details>
<summary>💻 系统要求</summary>

| 项目 | 要求 |
| :--- | :--- |
| **操作系统** | Windows 10 或 Windows 11（64 位） |
| **处理器架构** | 仅支持 **x64**（内置 `ffmpeg`、`libmpv`、`curl-impersonate` 均为 x64 构建） |
| **运行环境** | 纯原生 Rust + Slint 构建，无需安装 Java / JRE 或额外运行库 |
| **安装目录** | 仅为当前用户安装，默认位于 `%LOCALAPPDATA%\HLSDownloader`，首次安装可自由选择可写目录 |
| **窗口与显示** | 最小 560×360，推荐 1024×600 及以上；自动适配系统高 DPI 与深浅主题 |

</details>

<details>
<summary>🏗️ 架构与项目结构</summary>

**Rust Core** 是下载状态、SQLite 数据库与 DPAPI 加密凭据的唯一持有者；Slint 工作台、轻量弹窗、Native Messaging Host 与 CLI 均通过 Overlapped Named Pipe IPC 与其通信，外部媒体进程通过 Win32 Job Object 隔离托管。

```mermaid
flowchart LR
    B["Chrome / Edge / Firefox (MV3)"] -->|Native Messaging| H["Native Host"]
    H <-->|Named Pipe IPC| C["Rust Core"]
    UI["Rust + Slint 工作台"] <-->|Named Pipe IPC| C
    CLI["HLSDownloaderCli"] <-->|Named Pipe IPC| C
    C --> DB[(SQLite + DPAPI)]
    C --> E["HTTP · HLS · DASH · FTP · SFTP"]
    C --> M["FFmpeg · libmpv · LAN Cast"]
```

| 目录 | 职责 |
| :--- | :--- |
| `native_shell/` | Rust Core 后台守护引擎、SQLite 持久化、多协议传输器与媒体服务 |
| `native_ui/` | Rust + Slint 原生桌面工作台、任务检视抽屉、弹窗与内置播放器界面 |
| `crates/` | 版本化 IPC 协议契约（`hls-protocol`）与共享客户端库（`hls-client`） |
| `native_clients/` | Native Messaging Host、命令行工具（CLI）、更新器与启动器 |
| `extension/` | 基于 WXT 构建的 Chromium / Firefox Manifest V3 浏览器扩展 |
| `scripts/` | Windows 构建、NSIS 打包、安装升级与自动化验证脚本（[脚本索引](scripts/README.md)） |
| `docs/` | 使用指南、运行架构与版本发布说明（[文档索引](docs/README.md)） |
| `config/` | 版本化功能契约与第三方依赖清单（[配置说明](config/README.md)） |

</details>

<details>
<summary>🛠️ 从源码构建与参与贡献</summary>

开发环境需在 Windows x64 准备 **Rust MSVC 工具链**、**Visual Studio C++ Build Tools**、**Node.js** 与 **`pnpm`**（完整版本锁定与贡献规范见 [CONTRIBUTING.md](CONTRIBUTING.md)）。

```powershell
# 运行全仓库集成测试
.\scripts\build-v7.ps1 -Task test

# 或按模块单独测试与构建
cargo test --manifest-path native_shell/Cargo.toml --lib
cargo test --manifest-path native_ui/Cargo.toml

cd extension
pnpm install --frozen-lockfile
pnpm test
pnpm run build
```

延伸文档：[完整文档索引](docs/README.md) · [运行架构](docs/architecture/v7-architecture.md) · [模块职责映射](docs/architecture/v7-module-map.md) · [下载缓存与边播边下](docs/guides/download-cache-and-playback.md) · [验证状态](docs/validation/v7-verification.md)

</details>

---

## ⚖️ 合法使用与开源许可

请仅下载你有权访问、保存或处理的内容，并遵守当地法律法规、目标网站服务条款及内容许可协议。

相关文档：[LICENSE](LICENSE) · [SECURITY](SECURITY.md) · [PRIVACY](PRIVACY.md) · [TERMS](TERMS.md) · [Third-party Notices](THIRD_PARTY_NOTICES.md)

<div align="center">
  <br />
  <sub>如果 HLS Downloader 帮到了你，欢迎点一颗 ⭐ <strong>Star</strong> 支持！遇到 Bug 或站点兼容问题欢迎提交 <a href="https://github.com/ciaooo55/hls-downloader/issues">Issue</a>。</sub>
</div>
