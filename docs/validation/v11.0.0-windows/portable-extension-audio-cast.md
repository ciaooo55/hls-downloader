# v11.0.0 正式 Release 实测结果（场景 2、4、7）

> 本文是[11.0.0 正式包 Windows 补测汇总](../v11.0.0-windows-post-release.md)的分项原始记录，由执行该组测试的 Windows 机器写成，原样保留。文中的证据路径相对该组的证据压缩包（未提交进仓库，哈希见汇总文档）。PR 的最新状态以汇总文档为准。

- 测试对象：<https://github.com/ciaooo55/hls-downloader/releases/tag/v11.0.0> 的正式发布资产
- 测试机器：真实 Windows Server 2022 x64 云端虚拟机（无声卡、无局域网接收设备）
- 测试日期：2026-12-11
- 证据：同名 ZIP 中的 `evidence/` 目录，下文括号内为文件名；测试脚本在 `scripts/`

## 结果总览

| 项目 | 结果 |
|---|---|
| 资产 SHA256 核对（12 个资产） | 通过 |
| 场景 2：便携 ZIP 解压运行 | 通过 |
| 场景 2：便携版 HTTPS 下载，哈希比对 | 通过 |
| 场景 2：便携版 HLS 下载，FFmpeg 完整解码 | 通过 |
| 场景 4：正式 EXE 安装桌面端，Native Messaging 注册 | 通过 |
| 场景 4：Edge + Release Chromium 包，普通链接交接 | 通过 |
| 场景 4：Edge + Release Chromium 包，POST 交接 | 通过（发现缺陷 1，提示错误，不影响文件） |
| 场景 4：Edge + Release Chromium 包，Blob URL 交接 | 通过 |
| 场景 4：Firefox 162 + Release Firefox 包，普通链接 / POST / Blob 交接 | 通过（同样有缺陷 1；另见观察 1） |
| 场景 4：界面浏览器连接状态 | 通过（未装扩展时“浏览器未连接”，载入后“已连接 · extension 11.0.0”） |
| 场景 4：Chrome 浏览器 | 无法验证（本机没有 Chrome，只用 Edge 和 Firefox 测了） |
| 场景 7：声音输出 | 无法验证（本机 0 个音频端点） |
| 场景 7：实体投屏（DLNA / Chromecast / TVBox） | 无法验证（网络里 0 个接收端） |

## 0. 资产核对

下载 Release 全部资产后执行 `tr -d '\r' < SHA256SUMS.txt | sha256sum -c`，12 个资产全部 `OK`（`01-sha256-check.log`）。

注意：`SHA256SUMS.txt` 是 CRLF 行尾，在 Git Bash / Linux 上直接 `sha256sum -c` 会因为文件名带 `\r` 报找不到文件，需要先去掉 `\r`（见观察 2）。

## 场景 2：便携 ZIP

资产：`HLSDownloader-11.0.0-Windows-x64-Portable.zip`（SHA256 `fe998aa9…2992`）。

### 2.1 解压运行 —— 通过

- 解压后双击 `HLSDownloader.exe`，主窗口标题 `HLS Downloader 11.0.0`，Engine 和 Presenter 进程正常（`02-portable-launch.png`、`02b-portable-new-download-dialog.png`）。
- 数据写在便携目录的 `data/`、下载写在 `downloads/`，没有在 `%LOCALAPPDATA%` 创建目录；从托盘退出后无残留进程（`08-portable-tray-menu.png`、`09-portable-after-exit.log`）。
- 便携版运行时为 Chrome、Edge、Firefox、Chromium 注册了 Native Messaging（`06-portable-nm-registration.log`）；未装扩展时界面显示“浏览器未连接”（`07-portable-browser-status-disconnected.png`）。

### 2.2 HTTPS 下载 —— 通过

- 地址：`https://github.com/ciaooo55/hls-downloader/releases/download/v11.0.0/HLSDownloader-Extension-11.0.0-Firefox-Sources.zip`
- 成品 387,812 字节，SHA256 `7dec3ef40119e12387df3759c24e01598e220f31f3ba6d4bf43266afca508187`，与 `SHA256SUMS.txt` 一致（`03-portable-https-done.png`、`03-portable-https-hash.log`）。

### 2.3 HLS 下载 —— 通过

- 地址：`https://test-streams.mux.dev/x36xhzz/x36xhzz.m3u8`（64 段，合计 634.584 秒）
- 成品 `x36xhzz.mp4`，488,204,086 字节（`04-portable-hls-probe.png`、`05-portable-hls-done.png`）。
- `ffprobe`：H.264 1920x1080，38,074 帧，634.57 秒；AAC，27,312 帧，634.18 秒；容器时长 634.59 秒，与源播放列表一致。
- `ffmpeg -v error -xerror -i x36xhzz.mp4 -f null -` 退出码 0，无任何错误输出，即全片可完整解码（`05-portable-hls-ffmpeg.log`）。

## 场景 4：浏览器扩展 Native Messaging 交接

### 4.1 桌面端安装 —— 通过

- 用 `HLSDownloader-11.0.0-Windows-x64.exe`（SHA256 `6b2e07b6…366d`）交互安装到 `%LOCALAPPDATA%\HLSDownloader`，登记版本 11.0.0（`10-exe-installer-start.png`、`11-exe-installer-done.png`、`12-exe-install-state.log`）。
- Native host `com.ciaooo55.hls_downloader` 在 Chrome、Edge、Firefox、Chromium 四处注册表路径都已注册，指向安装目录的 `HLSDownloaderNativeHost.exe`。
- 载入扩展前，界面显示“浏览器未连接”（`31-installed-app-before-browser-disconnected.png`）。

### 4.2 测试方法

- 本机起一个测试服务器 `scripts/server.py`（`127.0.0.1:18765`），页面有普通链接、表单 POST、Blob URL、限速普通链接、公网 HTTPS 链接五个入口；服务器记录每个请求（`30-server-requests.jsonl`），期望哈希见 `30-server-requests.jsonl.expected.txt`。
- POST 入口要求请求体带 `token=v11-post-canary-7f3a` 才返回文件，用来确认交接没有把 POST 重放成 GET，也没有重复提交。
- Blob 内容在页面里用脚本生成，不经过服务器。

### 4.3 Edge + Release Chromium 包 —— 通过

Edge 开发者模式“加载已解压的扩展”载入 `HLSDownloader-Extension-11.0.0-Chromium.zip` 的解压目录，扩展 11.0.0，ID `bbdfldcjnikaemnimalegbopgaknjhla`（`32-edge-extension-loaded.png`）。桌面端“浏览器插件”页显示 **已连接 · extension 11.0.0**（`36-browser-status-connected.png`）。

| 入口 | 桌面端成品 | 大小 | SHA256 与期望 | 证据 |
|---|---|---|---|---|
| 普通链接 | `normal-link (2).bin` | 6,291,579 | 一致 | `33`、`34`、`35` |
| 表单 POST | `post-download (2).bin` | 4,194,381 | 一致 | `37`、`38` |
| Blob URL | `blob-download (2).bin` | 3,145,739 | 一致 | `39`、`40` |
| 限速普通链接 | `slow-link (2).bin` | 8,388,613 | 一致 | `43`、`44` |
| 公网 HTTPS（Release 的 MSI） | `HLSDownloader-11.0.0-Windows-x64.msi` | 108.7 MB | 与 `SHA256SUMS.txt` 一致 | `46`、`47` |

- 哈希记录：`41-handoff-hashes.log`；Core 日志：`42-core-log-after-handoff.jsonl`；任务列表：`45-tasks-after-four-handoffs.png`。
- 服务器只收到一次 POST，请求体正确（`token_ok=true`），没有重复提交。
- 本地回环的普通链接、POST、Blob 走的是“浏览器先下完，再把成品交给桌面端保存”（窗口标题“保存已接收文件”）；因为浏览器成品已经占了 `下载\normal-link.bin`，桌面端成品自动命名为 `… (2).bin`。公网 HTTPS 链接走的是桌面端自己下载。

### 4.4 Firefox 162 + Release Firefox 包 —— 通过

本机原来没有 Firefox，装了官方 Firefox 162.0，在 `about:debugging` 用“临时载入附加组件”直接载入 `HLSDownloader-Extension-11.0.0-Firefox.zip`，扩展 ID `hls-downloader-store@ciaooo55.com`，后台脚本 Running（`50-firefox-temporary-addon-loaded.png`）。

| 入口 | 桌面端成品 | SHA256 与期望 | 证据 |
|---|---|---|---|
| 普通链接 | `normal-link (2).bin` | 一致 | `51` |
| 表单 POST | `post-download (2).bin` | 一致 | `52` |
| Blob URL | `blob-download (2).bin` | 一致 | `53` |

- 哈希和服务器请求记录：`55-firefox-handoff-hashes.log`；Firefox 的 POST 同样只到达服务器一次。任务列表和连接状态：`54-firefox-tasks-and-status.png`（显示“已连接 · extension 11.0.0”）。
- 没测：Firefox 下的限速链接和公网 HTTPS 链接；Firefox 是临时载入，不是商店签名安装。

## 场景 7：声音输出和实体投屏 —— 无法验证

### 7.1 声音输出 —— 无法验证

`scripts/audio.ps1` 查询结果（`20-audio-endpoints.log`）：`Win32_SoundDevice` 0 个，PnP `AudioEndpoint` 0 个，PnP `MEDIA` 0 个，MMDevices Render 端点 0 个；`Audiosrv` 和 `AudioEndpointBuilder` 服务都是 Stopped / Disabled。本机没有任何音频端点，声音输出没法测。只确认了没有音频设备时内置播放器能出画面、不崩溃（`23-player-video-no-audio-device.png`）。

### 7.2 实体投屏 —— 无法验证

`scripts/discover.py` 在两块网卡（`172.16.255.2/30`、WSL 虚拟网卡）上查询（`21-cast-discovery.log`）：

- SSDP `ssdp:all`、`MediaRenderer:1`、`AVTransport:1`、DIAL：全部 0 个响应
- mDNS `_googlecast._tcp`、`_airplay._tcp`、`_services._dns-sd._udp`：全部 0 个响应
- `arp -a` 里只有网关，没有其他主机

网络里没有 DLNA、Chromecast 或 TVBox 接收端。界面的投屏窗口也显示“尚未发现设备”（`22-cast-window-no-device.png`）。实体投屏没法测。

## 缺陷

### 缺陷 1：浏览器已完成文件交接时误报“已有同一地址的任务”

- **严重程度**：低（只是提示错误；文件照常保存且内容正确。但会让用户以为点错了或重复下载，连续交接时每次都出现）
- **影响范围**：Edge 和 Firefox 都有；所有“浏览器先下完再交给桌面端”的交接（POST、回环或带 Cookie 的普通链接等）
- **复现步骤**：
  1. 安装 v11.0.0，浏览器载入 Release 扩展，界面显示已连接。
  2. 打开一个页面，点一个会被浏览器下完再交接的链接（本次是 `http://127.0.0.1:18765/files/normal-link.bin`），在“保存已接收文件”窗口点“保存文件”。
  3. 在同一页面提交表单 POST 下载另一个文件 `post-download.bin`。
  4. “保存已接收文件”窗口出现黄色提示“已有同一地址的任务：normal-link (2).bin（已完成）”，而这两个文件毫无关系（`37-post-handoff-dialog-false-duplicate.png`、`44-slow-link-handoff-dialog-false-duplicate.png`、`52-firefox-post-dialog.png`）。
- **原因**：这类交接里扩展统一用占位地址 `data:application/octet-stream,` 当 `url`，真实文件靠 `local_source_path` 区分；桌面端判重先比 `url`，于是所有这类任务互相“同地址”。
- **修复**：PR [#210](https://github.com/ciaooo55/hls-downloader/pull/210)。带 `local_source_path` 的交接不再按地址判重，“同一来源页面 + 同一目标路径”的判重保留，普通地址任务不变；加了回归单元测试。PR 检查全部通过，未合并。
- **修复后实测**（PR 构建的 Presenter + 正式 Engine，Edge）：普通链接保存后再交接 POST、Blob，确认窗口不再有该提示，三个成品哈希一致（`60-03-POST确认.png`、`60-05-Blob确认.png`、`60-12-保存成品校验.txt`）；同一页面同一目标文件仍提示重复（`60-07-同一目标重复.png`）；桌面端重复新建同一个 HTTPS 地址仍提示重复（`60-10-HTTPS同链接提示.png`）。测完安装目录已还原为正式 v11.0.0，25 个文件哈希与测试前一致（`60-13-安装还原校验.txt`）。

## 观察（没有提 PR）

1. **Firefox 载入时有一条 manifest 警告**：`web_accessible_resources.0.use_dynamic_url: An unexpected property was found`（`50-firefox-temporary-addon-loaded.png` 展开警告可见）。Firefox 不认识这个 Chromium 专有字段，只是警告，扩展正常运行。严重程度：很低。没有修：要改扩展打包配置，并且可能影响商店审核包，留给主人决定。
2. **`SHA256SUMS.txt` 是 CRLF 行尾**：在 Git Bash / Linux 上 `sha256sum -c` 直接失败，要先去掉 `\r`。Windows 的 PowerShell 校验不受影响。严重程度：很低。没有修：要改发布工作流，已发布的 v11.0.0 资产也不能改。
3. **跨入口的同地址判重**（修复验证时顺带看到，非本次引入）：浏览器交接来的 MSI 任务（带凭据引用）和桌面端手工新建的同一个 HTTPS 地址，第一次没有提示重复；两次手工新建之间会提示（`60-09-首次手工HTTPS任务.png`、`60-10-HTTPS同链接提示.png`）。没有进一步查原因，是否算缺陷待定。

## 没有覆盖的范围

- Chrome 浏览器（本机没有）；Firefox 的限速链接和公网 HTTPS 链接。
- 声音输出、实体投屏（没有设备）。
- MSI 静默安装（已有 `docs/validation/v11.0.0-msi-smoke.md`，按要求不重复）。
