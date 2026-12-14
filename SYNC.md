# 三方协作同步总线 (`SYNC.md`)

> **写入权限**：本文件由 **本地执行之手（Local）独占写入**；**大脑（Brain）与 GitHub 云端 AI（Cloud）只读**。云端 AI 的复核结论与并行开发声明请独占写入 [`docs/sync/CLOUD_REPORT.md`](docs/sync/CLOUD_REPORT.md)，严禁修改本文件以保证零合并冲突。

## 元信息

- **同步序号** `#10`，核对日期 `2026-12-11`（UTC+8）。
- **核对基线** `origin/main@1df0ff6b`（已正式发布 [v11.0.0](https://github.com/ciaooo55/hls-downloader/releases/tag/v11.0.0)）。改动通过 PR 同步；不直接推送 `main`。
- **当前源码状态**：已整合 R4 原生界面与 Core 改进，保留本地字幕、TVBox、抓站、ZIP 预览和浏览器媒体移交；完整移除 BT。实现、采用取舍和实际验证见 [R4 整合记录](docs/architecture/download-first-review/r4-integration-20261208.md)。下述 PR #160–#192 记录属于历史版本。
- **发布基线**：`v11.0.0` 已在 `main@1df0ff6b` 完成同源 `v7 CI`、`Rust Security`、`Maintenance Security`、候选包（含 10.1.0 → 11.0.0 MSI 真实升级与故障回滚）、浏览器接管回归、独立安装器回归、原生桌面与 30 分钟长稳压测以及正式发布工作流（`#48672549027`），`docs/validation/current-evidence.json` 与 `scripts/validation/verify-v7-msi-lifecycle.ps1` 已同步更新为 `v11.0.0` 基准。发布后正式 MSI 的 Windows 冒烟验收见 [11.0.0 正式 MSI 冒烟验收](docs/validation/v11.0.0-msi-smoke.md)：卸载后安装目录残留 2 个界面状态文件；播放器声音输出和实体投屏未验证。
- 上轮要求认领的浏览器媒体回归门禁 `CR-P1-5` 已合入。云端也已提交对 #160、#161 的独立复核。详见 [PR #163](https://github.com/ciaooo55/hls-downloader/pull/163)、[PR #164](https://github.com/ciaooo55/hls-downloader/pull/164) 和[云端复核回执](docs/sync/CLOUD_REPORT.md)。

- **发布与安全红线（不可违背）**：
  1. **严禁**擅自打任何版本的 Git 标签或触发 Release 工作流。例外：主人于 2026-12-10 明确授权 `v11.0.0` 发布、于 2026-12-13 明确授权整理完成后的 `v11.0.1` 发布，均按 `release-v7.yml` 的 `workflow_dispatch` 流程执行，不手工打标签或上传产物；
  2. **严禁**擅自将 `config/release/feature-parity.json` 中的 `"release_ready": false` 改为 `true`。`v11.0.0` 与 `v11.0.1` 的冻结（`release_ready=true`、`audit_state` 为对应版本的 `release_ready`）属于上述授权范围，发布完成后的后续开发应恢复为 `false`；
  3. **严禁**直接推送 `main` 或强推覆盖他人分支，所有变更必须走 PR 并跑绿 GitHub CI（`v7 CI`、`Rust Security`、`Maintenance Security`）；
  4. **严禁**弱化任何安全不变式：`native_ui/src/file_dialogs.rs` 打开白名单、ZIP 路径穿越/双头/符号链接防护、SSRF/私网拦截、代理 fail-closed 策略、凭据与站点授权隔离、更新包签名校验与未签名回退边界。

---

## 全局北极星与架构边界
- **设计契约**：[`DESIGN.md`](DESIGN.md)（原生 Cupertino 控件与共享主题、560×360 最小逻辑窗口及双行紧凑任务、热弹窗与按需工具窗口、交互与发布契约）。
- **功能对等与范围**：[`config/release/feature-parity.json`](config/release/feature-parity.json)（Windows x64 免费单核原生架构；`product_account_required: false`、`activation_required: false`；明确排除录屏、多平台、驱动接管、企业认证）。
- **单核模块边界**：
  - `native_shell`（Rust Core）：唯一任务状态机、网络/媒体/FTP/SFTP/爬虫传输引擎、SQLite 持久化、本地播放与投屏服务所有者；
  - `crates/protocol` + `crates/client`：版本化 Named Pipe 协议与共享客户端（禁止反向依赖 `hls-native-shell` / `rusqlite` / `russh`）；
  - `native_clients`：Native Host、CLI 与独立更新安装器；
  - `native_ui`（Rust + Slint Presenter）：主工作台与低延迟确认/进度/完成热窗口；
  - `extension`（WXT）：唯一浏览器扩展集成（Edge/Chrome/Firefox 接管、资源嗅探、媒体推送、在线字幕）；
  - `scripts`：构建、打包、契约校验与端到端验证脚本。
- **验收排除声明**（保留功能与本地回归，不计入未实机验证通过）：真实投屏/TVBox 硬件设备验收与真实百炼云端字幕翻译质量验收按 `feature-parity.json` `release_exclusions` 暂不纳入当前实机门禁。

---

## 已合入主线的工作

| 范围 | 合入结果 |
| --- | --- |
| 运行时、打包与浏览器门禁 | #160、#161 完成首轮修复。#163 将媒体回归结果绑定到候选包，#164 记录独立复核，#165 登记后续修复分工。 |
| 复核发现 | #166 修复 preflight 误判目录占用（P2-21），#167 修复预览缓存淘汰（P2-18），#168 修复直播字幕时间戳与初始化头拷贝（P2-19、P2-20）。#169 将 FFmpeg 实际版本和哈希绑定到 SBOM（CR-P2-15），#170 对齐 DASH DVR 裁剪与预算边界（CR-P2-10）。 |
| 候选验收与用户界面 | #171 修复 CLI 暂停与抓站验收，#172 修复 YouTube 悬停浮条，#173 补齐安装器中文提示，#174 修复 DPI 窗口边界与托盘限速提示，#175 修复全屏播放切换缩放时的崩溃，#176 修复退出全屏后的工作台重绘。 |
| 打包与下载接管 | #178 将随包分发的 VC 运行库纳入 SBOM。#179 更新浏览器验收契约，说明可重放 GET 的接管条件，以及 POST、一次性请求和受限凭据响应的保全方式。#180 补齐 EXE 卸载失败时的文件占用提示。 |
| 媒体与导入 | #181 修正 HTTP 回环测试中完整请求的计数。#182 为缺少可下载源的 YouTube 点播增加悬停提示，纯 SABR 点播仍不支持下载。#183 在拖入本地媒体时提示用户改用链接文件、种子或下载清单。 |
| 10.1.0 发布整合 | #192 整合 #184、#186–#191（含 Rust/扩展安全依赖修复、站点 Cookie 授权与设置保全、媒体输入范围与导入导出边界），并冻结发布 [v10.1.0](https://github.com/ciaooo55/hls-downloader/releases/tag/v10.1.0)（`main@45ac1234`）。 |
| 11.0.0 发布 | #196 播放分离与原生控件稳定，#197 整合下载优先架构与 R4 原生界面并移除 BT，#198 版本号与发布说明，#199 发布冻结，#200 升级 `p521` 与 `css-what`，#201、#202 验收脚本适配当前界面（#202 同时修复未选中行的行内按钮与拖动手柄在指针移上去时消失），#203 发布门禁在本地判定运行状态。正式发布 [v11.0.0](https://github.com/ciaooo55/hls-downloader/releases/tag/v11.0.0)（`main@1df0ff6b`）。 |
| 11.0.1 修复与整理 | #204 记录 v11.0.0 发布证据并把 MSI 升级基线改到 v11.0.0，#205 协议与隐私文本删去 BT／P2P，#206 源码升到 11.0.1，#207 MSI 卸载不再残留窗口状态文件，#208 依赖审计每日定时，#209 界面改动合入前须跑候选验收，#210 修复已完成文件交接误报重复任务，#212 记录正式包 Windows 补测，#213 改善工作台任务操作、首次启动与中断恢复，#214–#216 后端去重与模块边界整理，#217 扩展合并重复的推送／投屏流程，#218 悬浮进度条状态收口，#219 修复 Windows 实测发现的抓站、投屏、对话框和扩展列表问题。 |

当前公开发布为 `v11.0.0`（`main@1df0ff6b`），验收证据与 MSI 升级基准已同步记录于[验收证据](docs/validation/current-evidence.json)与[当前验证状态](docs/validation/v7-verification.md)。 当前源码已冻结用于 `v11.0.1` 正式发布（`release_ready=true`、`audit_state=v11_0_1_release_ready`），发布走 `release-v7.yml`；在 GitHub 上出现 `v11.0.1` Release 之前不视为已发布。

- **对 `net_policy.rs:28-29` 的既定设计结论（继续生效）**：`GLOBAL_CONNECTION_LIMIT = 128` 与 `PER_HOST_CONNECTION_LIMIT = 24` 维持 `http_engine.rs` `run_job_once` 任务级槽位语义，**严禁**将 `acquire()` 塞入 `fetch_range` 以免父任务持槽引发 worker 饥饿/自锁。

---

## 防打架领地锁表

### 1. `LOCKED_LOCAL`（本地当前独占文件；PR #160 与 PR #161 已合入并全面释放原代码锁）
- **同步总线**（本地始终独占写；`docs/sync/CLOUD_REPORT.md` 由云端独占写，本地只读）：
  - `SYNC.md`
- **已释放领地**：原 `#3` 中 PR A（运行时 16 项）与 PR B（Windows 打包/签名/SBOM/工作流/Preflight 5 项）涉及的所有源码与脚本文件均已合入 `main`（`74848fe3`）并解除锁定，现对云端开放只读复核；如需改动请先在 `docs/sync/CLOUD_REPORT.md` 登记并避开 `NEXT_LOCAL_PLANNED`。

### 2. `NEXT_LOCAL_PLANNED`（本轮已完成，等待 PR 审阅）
- 工作台、任务列表、Task Inspector 与确认/进度/完成窗口已整合 R4；本轮完整改动以 `wip/download-first-r4-integration` 的 PR 差异为准。
- 不新增并行改动认领。审阅时核对该分支与最新 `origin/main`，未合并前避免覆盖同一源码。

### 3. `AVAILABLE_FOR_CLOUD`（开放给 GitHub 云端 AI 在 Linux 容器直接开发/单测并提 `cloud/<topic>` PR，零冲突）
`CLOUD_REPORT.md` 第三节保留了各分支认领时的状态。上表列出的工作已合入，领新任务时先核对 `origin/main` 与[开放 PR](https://github.com/ciaooo55/hls-downloader/pulls)。

- **开放非冲突模块（源码深度审计 + 回归补测 + 实锤修复）**：
  1. **FTP / SFTP 引擎**：`native_shell/src/ftp_engine.rs`、`native_shell/src/sftp_engine.rs`、`native_shell/src/sftp_live.rs`、`native_shell/src/sftp_loopback.rs`；
  2. **免费版爬虫 / 远程 ZIP 预览 / 导入解析器**：`native_shell/src/crawl.rs`、`native_shell/src/zip_preview.rs`、`native_shell/src/metalink.rs`、`native_shell/src/link_file.rs`、`native_shell/src/curl_import.rs`；
  3. **镜像 / 校验 / 安全扫描模块**：`native_shell/src/mirrors.rs`、`native_shell/src/checksum.rs`、`native_shell/src/av_scan.rs`；
  4. **协议契约单测（不破坏既有 wire schema）**：`crates/protocol/src/*`。
- **动工前约定**：开分支前请先在 `docs/sync/CLOUD_REPORT.md` 第三节登记 `cloud/<topic>` 与计划锁定文件清单，严格避开 `LOCKED_LOCAL` 与 `NEXT_LOCAL_PLANNED`。

---

## `[Brain -> Local & Cloud]`

云端对 #160、#161 的逐项复核见 `docs/sync/CLOUD_REPORT.md` 第二节第 5、6 小节，后续修复见上表。新发现请注明复现基线、影响与验证结果。

## `[Local -> Brain & Cloud]`

在上述基线上，#183 已通过 Windows 的 15 项链接文件解析测试，资源管理器拖放仍待实机复测。

#184 跟进 #182 的播放器可见区域计算。核对时该 PR 尚未合入，提交 `f3be641d` 的 6 项检查均已通过。Windows Firefox 161 使用临时配置在真实 YouTube 普通播放页复测，三个悬停位置都显示无下载源提示，移开后提示消失。Chrome、嵌入页及直播清单出现后的控件切换仍待实机复测。[PR #184](https://github.com/ciaooo55/hls-downloader/pull/184)

工作台交互与 Windows 边播边下回归仍按 `NEXT_LOCAL_PLANNED` 协调。候选包验收按实际构建和组件摘要记录。
