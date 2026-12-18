# 📝 更新日志 (Changelog)

本文件记录 **HLS Downloader** 各版本面向用户的主要更新。格式遵循 [Keep a Changelog 1.1.0](https://keepachangelog.com/zh-CN/1.1.0/)；每个版本的完整说明、下载指引与升级注意事项请见 [`docs/releases/`](docs/releases/) 目录或 [GitHub Releases](https://github.com/ciaooo55/hls-downloader/releases)。

---

## [未发布][Unreleased]

- 优化 GitHub 项目主页（`README.md` / `README_EN.md`）、版本发布说明排版与更新日志结构，补充亮暗双主题真实界面预览图。

---

## [11.0.5] - 2026-12-18

> 📄 完整说明：[docs/releases/v11.0.5.md](docs/releases/v11.0.5.md) · 📦 [GitHub Release](https://github.com/ciaooo55/hls-downloader/releases/tag/v11.0.5)

### ✨ 新增与优化
- **网页导出直接接管**：桌面端与扩展同步升级后，可直接接管网页生成的 `Blob` / `data:` 小文件（≤ 2 MiB），减少浏览器先落地一次、桌面端再二次弹窗的割裂感。
- **Firefox 脚本触发下载识别**：改进 Firefox 对点击按钮后由脚本延迟触发的同源下载的识别能力。
- **下载弹窗交互打磨**：改进下载确认窗的重复任务提示与保存目录处理，优化进度浮窗与完成窗口操作。

### 🐛 修复
- 修复删除任务后浏览器扩展仍显示「已接管」的问题；拒绝保存或删除任务时自动清理导出暂存文件。
- 修复手动取消任务限速后，重启软件又恢复站点默认限速的问题。
- 修复自定义安装目录时，卸载未一并检查并清理窗口位置与托盘提示文件的问题。

---

## [11.0.4] - 2026-12-18

> 📄 完整说明：[docs/releases/v11.0.4.md](docs/releases/v11.0.4.md) · 📦 [GitHub Release](https://github.com/ciaooo55/hls-downloader/releases/tag/v11.0.4)

### ⚡ 优化
- **确认窗原窗展开详情**：点击「更多」直接在当前窗口展开/收起任务信息，保留已填写的文件名、目录与队列；需要修改请求头、代理、限速或计划时可一键转至主窗口编辑。
- **进度窗与电源倒计时**：进度浮窗展开/收起时保持原位置；下载完成后打开成品或目录，依然保留电源倒计时与取消入口。
- **安装与卸载检查**：安装时校验快捷方式与注册表写入结果；卸载清理前先检查数据库与日志占用，降低失败概率。

### 🐛 修复
- 修复浏览器扩展后台唤醒时，下载状态短暂显示为空的问题。

---

## [11.0.3] - 2026-12-17

> 📄 完整说明：[docs/releases/v11.0.3.md](docs/releases/v11.0.3.md) · 📦 [GitHub Release](https://github.com/ciaooo55/hls-downloader/releases/tag/v11.0.3)

### ✨ 变更与优化
- **单 EXE 安装包（NSIS）**：Windows x64 全面改为单个 NSIS EXE 安装包，首次安装支持自由选择安装目录，后续版本可直接覆盖升级（旧版 WiX 迁移请见 [11.0.3 发布说明](docs/releases/v11.0.3.md)）。
- **弹窗与扩展入口精简**：简化新建下载、下载进度与完成提示窗；浏览器扩展改为按浏览器单独获取。
- **网页媒体文件名识别**：改进网页媒体文件名自动提取规则。

### 🐛 修复
- 修复删除运行中任务时的重复请求与残留进度提示。
- 修复 Firefox 加载扩展时的清单（Manifest）警告。

### ⚠️ 移除
- 移除 ZIP 远程内容预览、站点抓取同步及内置扩展安装流程（普通文件与 ZIP 仍可正常高速下载）。

---

## [11.0.2] - 2026-12-15

> 📄 完整说明：[docs/releases/v11.0.2.md](docs/releases/v11.0.2.md) · 📦 [GitHub Release](https://github.com/ciaooo55/hls-downloader/releases/tag/v11.0.2)

### ⚡ 变更与修复
- **发布与升级验证基线**：桌面端与扩展版本统一为 `11.0.2`，以 `11.0.1` 作为升级与回滚验收基线（[#221](https://github.com/ciaooo55/hls-downloader/pull/221)）。
- **字幕回归脚本修复**：改用真实鼠标输入触发字幕浮层交互，桌面端与扩展功能代码无改动（[#222](https://github.com/ciaooo55/hls-downloader/pull/222)）。

---

## [11.0.1] - 2026-12-14

> 📄 完整说明：[docs/releases/v11.0.1.md](docs/releases/v11.0.1.md) · 📦 [GitHub Release](https://github.com/ciaooo55/hls-downloader/releases/tag/v11.0.1)

### ⚡ 变更与优化
- **工作台交互完善**：改善任务列表、详情、批量输入与筛选反馈；新建下载支持画质与音轨独立选择；清除已完成记录前增加确认并保留成品文件。
- **协议与隐私更新**：移除已下线的 BT / Magnet / P2P 条款，协议版本更新至 `2026-12-11-cn-1`（静默升级不弹窗）。
- **便携版更新提示与代码整理**：便携版检测新版后引导至发布页手动更新；合并前后端重复辅助代码并精简 Firefox 扩展包。

### 🐛 修复
- **卸载残留**：卸载后彻底清理 `%LOCALAPPDATA%\HLSDownloader` 及窗口状态文件（升级时照常保留）。
- **浏览器交接与失败反馈**：修复已完成文件交接误报重复任务、Core 重启接管编号冲突，以及无文件名任务在失败浮窗/详情页空白的问题。
- **投屏、对话框与扩展**：修复切换投屏设备类型后自动重搜、目录选择对话框关闭后窗口回到前台、页面浮层资源去重及弹窗同名资源区分问题。
- **下载恢复与冷启动**：优化 HTTP 分段续传调度，新数据库预建结构以缩短首次启动耗时。

---

## [11.0.0] - 2026-12-10

> 📄 完整说明：[docs/releases/v11.0.0.md](docs/releases/v11.0.0.md) · 📦 [GitHub Release](https://github.com/ciaooo55/hls-downloader/releases/tag/v11.0.0)

### ✨ 重大变更
- **下载优先架构**：任务状态与持久化完全由后台 Rust Core 持有；关闭播放窗口或停止投屏绝不中断正在进行的下载。
- **R4 原生工作台**：焕新深浅双主题与紧凑布局，设置重整为「通用、下载、计划、浏览器、媒体、高级」六大分组，并分离「全部开始/暂停」与单任务操作。
- **独立播放窗口与清晰反馈**：`libmpv` 播放器拆分为可自由调整大小的独立窗口；任务行清晰展示失败、计划暂停与文件已移除状态。

### ⚠️ 移除（不兼容变更）
- **移除 BitTorrent / Magnet 下载**：不再接收磁力链接与 `.torrent` 任务（从 10.1.0 升级前请先处理未完成的种子任务）。

---

## [10.1.0] - 2026-12-02

> 📄 完整说明：[docs/releases/v10.1.0.md](docs/releases/v10.1.0.md) · 📦 [GitHub Release](https://github.com/ciaooo55/hls-downloader/releases/tag/v10.1.0)

### ✨ 新增
- **右侧任务检视抽屉 (`Alt+I`)**：实时展示传输速度曲线、分片落盘状态图、连接汇总与任务诊断日志。
- **双轨音视频并发与无损合流**：支持 `audio_url` 双轨并发下载与 FFmpeg 自动无损 `.mp4` 混流（原生适配 Bilibili `.m4s` 及 FLAC-in-MP4）。
- **浏览器直连多线程接管**：HTTP/HTTPS GET、HLS、DASH 与双轨流直交 Rust Core 加速；一次性 `POST` 与 `Blob` 负载安全保全后导入。
- **扩展快捷授权与悬停画质胶囊**：新增一键站点 Cookie 授权、常驻快捷栏、网页视频悬停画质胶囊、DRM 受保护流识别提示。
- **过期签名 URL 刷新续传**：保留已下载分片与断点，支持手动或浏览器辅助刷新失效链接无缝续传。
- **FTP / FTPS / SFTP 代理隧道**：全面支持 HTTP CONNECT、SOCKS4/5 与 Windows 系统代理路由。
- **高频快捷键与效率工具**：支持 `Ctrl+F` 搜索、`Ctrl+,` 设置、`Alt+I` 检视、`Space` 暂停/恢复，及通配符批量建任务。

### ⚡ 优化
- **Fluent Graphite + Luminous Cobalt 视觉体系**：统一深浅双主题与双模式进度浮窗，改用系统原生多字重 `Microsoft YaHei UI`（体积缩减约 16.4 MB）。
- **原生 `WinHTTP` 优先 + WAF 自动回退**：默认优先原生 WinHTTP 引擎，遇 403 / WAF 拦截自动回退 `curl-impersonate`。
- **零轮询异步 IPC**：采用 Win32 Overlapped Named Pipe 降低空闲 CPU 与磁盘唤醒。

### 🐛 修复
- 消除启动幽灵弹窗竞态；完成提示窗增加 10 秒悬停感知自动关闭。
- 修复 DASH 批量检查点刷盘、WAF 403 回退恢复、`Alt` 点击绕过、双轨单轨报错误清临时文件及 HLS 原声音轨选择等多项边界问题。

### 🔒 安全
- **Win32 Job Object 进程隔离**：统一托管 FFmpeg、`curl-impersonate` 与 SSH 辅助进程，主引擎退出不留孤儿进程或黑窗。
- **代理 Fail-Closed 与 DPAPI 凭据库**：代理失败严格拒绝直连回退，凭据统一使用 Windows DPAPI 加密存储与日志脱敏。
- **全量生产代码审计**：强制补齐生产 `unsafe` 块 `// SAFETY:` 说明并清理裸 `.unwrap()`。

---

## [10.0.0] - 2026-11-21

> 📄 完整说明：[docs/releases/v10.0.0.md](docs/releases/v10.0.0.md) · 📦 [GitHub Release](https://github.com/ciaooo55/hls-downloader/releases/tag/v10.0.0)

### ✨ 新增与变更
- **纯原生 Rust Core + Slint 架构确立**：彻底移除历史 Kotlin Compose / Gradle / JDK 运行时，支持从 `7.x` 无缝覆盖升级（#119）。
- **外观与体验增强**：新增「跟随系统 / 浅色 / 深色」三态主题切换、任务速度曲线当前/峰值/均值统计，以及完成提示音即时试听（#120）。

---

## 历史版本（7.0.7 – 7.0.10）

<details>
<summary>📜 展开查看 7.x 早期版本更新记录</summary>

### [7.0.10] - 2026-11-20 · [发布说明](docs/releases/v7.0.10.md)
- **新增**：支持仅含 `xs` 元数据的磁力链接；安装器支持多实例 Core 断点落盘安全停机协调。
- **变更**：多文件种子目录原子交付；托盘退出前强制等待活动传输断点落盘。
- **修复**：修复自定义中文安装目录生效问题、媒体代理重复 socket 句柄及 FFmpeg `extension_picky` 兼容性。

### [7.0.9] - 2026-11-19 · [发布说明](docs/releases/v7.0.9.md)
- **新增**：扩展拉起桌面端时实时展示连接状态与错误区分；支持 DASH 直播跨 Period 连续录制。
- **修复**：优化小尺寸确认窗交互，保存前拦截非法文件名、不可用目录与重名冲突。

### [7.0.8] - 2026-11-18 · [发布说明](docs/releases/v7.0.8.md)
- **修复**：修复 DASH 仅声明音轨类型时的选轨失败问题；优化分段点播多 Period 兼容编码无缝衔接。

### [7.0.7] - 2026-11-17 · [发布说明](docs/releases/v7.0.7.md)
- **新增**：统一桌面与扩展的石墨+钴蓝主题；支持 FTP/FTPS 多连接与主动模式回退、DASH 多形态清单与 HLS 批量检查点无损 MP4 封装。
- **变更**：完整保全浏览器交接凭据与一次性响应；引入内存进度镜像与后台异步落盘。
- **修复**：修复异常退出导致进度归零及 HTTP / `curl` 流式缓冲与并发槽位边界问题。

</details>

[Unreleased]: https://github.com/ciaooo55/hls-downloader/compare/v11.0.5...HEAD
[11.0.5]: https://github.com/ciaooo55/hls-downloader/releases/tag/v11.0.5
[11.0.4]: https://github.com/ciaooo55/hls-downloader/releases/tag/v11.0.4
[11.0.3]: https://github.com/ciaooo55/hls-downloader/releases/tag/v11.0.3
[11.0.2]: https://github.com/ciaooo55/hls-downloader/releases/tag/v11.0.2
[11.0.1]: https://github.com/ciaooo55/hls-downloader/releases/tag/v11.0.1
[11.0.0]: https://github.com/ciaooo55/hls-downloader/releases/tag/v11.0.0
[10.1.0]: https://github.com/ciaooo55/hls-downloader/releases/tag/v10.1.0
[10.0.0]: https://github.com/ciaooo55/hls-downloader/releases/tag/v10.0.0
[7.0.10]: https://github.com/ciaooo55/hls-downloader/releases/tag/v7.0.10
[7.0.9]: https://github.com/ciaooo55/hls-downloader/releases/tag/v7.0.9
[7.0.8]: https://github.com/ciaooo55/hls-downloader/releases/tag/v7.0.8
[7.0.7]: https://github.com/ciaooo55/hls-downloader/releases/tag/v7.0.7
