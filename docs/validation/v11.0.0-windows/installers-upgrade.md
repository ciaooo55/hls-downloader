# HLS Downloader v11.0.0 正式资产实测结果（场景 1、3、5）

> 本文是[11.0.0 正式包 Windows 补测汇总](../v11.0.0-windows-post-release.md)的分项原始记录，由执行该组测试的 Windows 机器写成，原样保留。文中的证据路径相对该组的证据压缩包（未提交进仓库，哈希见汇总文档）。PR 的最新状态以汇总文档为准。

- 测试机：真实 Windows Server 2022 x64，账户 `Administrator`（管理员，已提升权限），测试日期 2026-12-11。
- 被测资产：GitHub Release `v11.0.0` 的 `HLSDownloader-11.0.0-Windows-x64.exe`、`HLSDownloader-11.0.0-Windows-x64.msi`；升级基线为 Release `v10.1.0` 的同名 EXE 与 MSI。
- 所有向导操作都是在桌面上用鼠标真实点击完成；“静默”字样的步骤会单独标明。
- 证据都在同一个 zip 里，下文路径相对 zip 根目录。

## 0. 资产校验

| 文件 | SHA256（本机计算） | 与 SHA256SUMS.txt |
|---|---|---|
| v11.0.0 EXE（114,173,641 字节） | `6b2e07b63528222443d7fe0e3a6d935844326838f920348a1cd915f846fb366d` | 一致 |
| v11.0.0 MSI（114,024,448 字节） | `1d17ababad8c65378fa1bf8f2b0ac8bf5e527952cdfd74b4af4387ff0c857b34` | 一致 |
| v11.0.0 ARTIFACT-MANIFEST.json | `e82802fb129003bdf217b5afb3e2443516ce5272df15a790a8c60e00cfd6a5cd` | 一致 |
| v10.1.0 EXE（115,341,728 字节） | `b17520011874aa2c97ca172c1b64b5b45c756c7f4a453cfcc738e45d8463a6bd` | 一致（v10.1.0 的 SHA256SUMS.txt） |
| v10.1.0 MSI（115,183,616 字节） | `98c124dfadac1f7d44b82c8400870705253def047ddb91f11f66d2efaff48f44` | 一致（v10.1.0 的 SHA256SUMS.txt） |

证据：`evidence/asset-sha256.txt`、`assets-sums/`。两个 v11.0.0 安装包 `Get-AuthenticodeSignature` 均为 `NotSigned`（已知情况，见观察项 O5）。

## 1. 结果总表

| 编号 | 项目 | 结果 | 证据 |
|---|---|---|---|
| A1 | v11.0.0 MSI 向导交互式安装（欢迎、许可、安装位置、准备安装、进度、完成，逐页截图） | 通过 | `evidence/shots/A1-*`，`evidence/logs/A1-msi-ui-install.log`，`evidence/state-A1-*.txt` |
| A1 | MSI 安装后从开始菜单启动 | 通过 | `evidence/shots/A1-07`、`evidence/shots/A1-08` |
| A2 | v11.0.0 MSI 交互式卸载（“程序和功能”里点卸载并确认） | 通过（卸载本身成功） | `evidence/shots/A2-*`，`evidence/logs/A2-msi-ui-uninstall-appwiz.log` |
| A2 | MSI 卸载后无残留 | **失败**（缺陷 D1） | `evidence/state-A2-after-msi-ui-uninstall.txt` |
| B1 | v11.0.0 setup EXE 向导交互式安装（Burn 首页、选项页、内嵌 MSI 全部页面、完成页，逐页截图） | 通过，Burn 退出码 0x0 | `evidence/shots/B1-*`，`evidence/logs/B1-*` |
| B1 | setup EXE 安装后启动 | 通过 | `evidence/shots/B1-13` |
| B2 | v11.0.0 setup EXE 交互式卸载（“程序和功能”→ Burn 维护页 → 卸载 → 完成页） | 通过，Burn 退出码 0x0 | `evidence/shots/B2-*`，`evidence/logs/B2-*` |
| B2 | setup EXE 卸载后无残留 | **失败**（缺陷 D1） | `evidence/state-B2-after-exe-ui-uninstall.txt` |
| C1/C2 | setup EXE 静默安装（`/quiet`）、启动、静默卸载（补充复核，非交互） | 安装、启动、卸载通过；残留同 D1 | `evidence/logs/C1-*`、`evidence/logs/C2-*`，`evidence/shots/C1-01`，`evidence/state-C*.txt` |
| D1/D2 | v10.1.0 MSI 交互式安装，改设置、建 7 个不同状态任务 | 通过（基线准备） | `evidence/shots/D1-*`、`evidence/shots/D2-*`，`evidence/db/E0-pre-upgrade-v10.1.0/` |
| E1 | 10.1.0→11.0.0 MSI 交互式升级（旧版运行中、t6 正在下载时升级） | 通过，msiexec 返回 0 | `evidence/shots/E1-*`，`evidence/logs/E1-msi-ui-upgrade-10.1.0-to-11.0.0.log` |
| E1 | MSI 升级后设置逐项比对（22 项） | 通过，22 项全部一致 | 第 4 节对照表，`evidence/db/E1-diff.txt` |
| E1 | MSI 升级后任务逐项比对（7 个） | 通过，6 个完全一致；t6 由“下载中”变“已暂停”，属预期 | 第 4 节对照表 |
| E1 | 升级后任务可继续（恢复 t6 续传；暂停 t6 后 t7 出队开始下载） | 通过 | `evidence/shots/E1-06`、`evidence/shots/E1-07` |
| F1 | v10.1.0 setup EXE 交互式安装（作 EXE 升级路径基线） | 通过，Burn 退出码 0x0 | `evidence/shots/F1-*`，`evidence/logs/F1-*` |
| F2 | 10.1.0→11.0.0 setup EXE 交互式升级（旧版运行中、t6 正在下载时升级） | 通过，Burn 退出码 0x0，旧 Bundle 与旧 MSI 均被移除 | `evidence/shots/F2-*`，`evidence/logs/F2-*`，`evidence/state-F2-after-exe-ui-upgrade.txt` |
| F2 | setup EXE 升级后设置逐项比对（22 项） | 通过，22 项全部一致 | 第 5 节对照表，`evidence/db/F2-diff.txt` |
| F2 | setup EXE 升级后任务逐项比对（7 个） | 通过，6 个完全一致；t6 由“下载中”变“已暂停”，属预期 | 第 5 节对照表 |
| — | 升级后设置界面显示值（6 个设置页全部控件） | 通过；两条升级路径读到的界面值完全相同，且与数据库值一致 | `evidence/ui/E1-*.txt`、`evidence/ui/F2-*.txt`，`evidence/shots/E1-05`、`evidence/shots/F2-06`～`F2-08` |

## 2. 交互式安装与卸载细节

### 2.1 MSI（A1、A2）
- 安装页面顺序：欢迎 → 许可协议（勾选接受）→ 安装位置（默认 `C:\Users\Administrator\AppData\Local\HLSDownloader\`）→ 准备安装 → 进度 → 完成。全程中文，没有报错或 UAC 以外的弹窗。
- 安装后：“程序和功能”出现 HLS Downloader 11.0.0；开始菜单有快捷方式；Chrome/Edge 等 Native Messaging 登记已写入；启动后主界面正常。
- 卸载：在“程序和功能”选中条目点卸载，确认框点“是”，条目消失。

### 2.2 setup EXE（B1、B2）
- 安装页面顺序：Burn 首页（许可链接、勾选“我同意”后“安装”才可点）→ 可选的“选项”页 → 内嵌 MSI 的欢迎、许可、安装位置、准备安装、进度、完成 → Burn“安装完成”页。
- 安装后“程序和功能”只显示一条 HLS Downloader 11.0.0（Bundle 条目；内嵌 MSI 条目被标为系统组件隐藏）。
- 卸载：在“程序和功能”点卸载 → Burn 维护页点“卸载”→“卸载完成”页点“关闭”。

### 2.3 卸载后检查（MSI 交互、EXE 交互、EXE 静默、MSI 静默四次结果相同）

| 检查项 | 结果 |
|---|---|
| 卸载登记（HKCU/HKLM Uninstall） | 已清除 |
| HLS 相关进程 | 无 |
| 开始菜单、桌面快捷方式 | 已清除 |
| `HKCU\Software\HLS Downloader` | 已清除 |
| Chrome/Edge/Firefox Native Messaging 登记 | HLS 登记已清除 |
| Burn Package Cache 里的 HLS 包 | 已清除 |
| PendingFileRenameOperations | 无 HLS 条目 |
| 安装目录 `%LOCALAPPDATA%\HLSDownloader` | **残留**：目录仍在，剩 `tray-close-hint.marker`（2 字节）、`window-geometry.properties`（45 字节）→ 缺陷 D1 |
| 用户数据 `%LOCALAPPDATA%\HLS Downloader\v7` | 保留 `data.db`、`-shm`、`-wal`、`logs\core.jsonl`、两个空 `.lock`（升级指南写明数据目录与安装目录分离；是否随卸载清除尚无产品决定，不计为缺陷） |

## 3. 升级基线（v10.1.0）

在 v10.1.0 界面里实际修改并保存的设置：默认保存位置 `C:\Users\Administrator\Downloads\eval`、媒体分类目录 `…\eval\media`、临时目录 `…\eval\cache`、按类型分开保存=开、监视剪贴板=开、同时下载任务数=1、全局限速=开 512 KiB/s、HTTP 分段 4 MiB、失败自动重试 2 次、主题=深色、减少动态效果=开、不使用代理的地址 `127.0.0.1,localhost`、User-Agent `EvalAgent/1.0`、Referer `http://127.0.0.1:8765/`。其余为默认值。

任务（下载源为本机 `127.0.0.1:8765` 的测试服务器，脚本见 `tools/server.py`）：

| 任务 | 类型 | 升级前状态 |
|---|---|---|
| t1-hls-done.mp4 | HLS | 已完成 |
| t2-http-done.zip | HTTP | 已完成 |
| t3-missing.mp4 | HTTP（404） | 失败，错误码 HTTP_404 |
| t4-paused.bin | HTTP 慢速 200 MB | 下载 1% 后手动暂停 |
| t5-not-started.bin | HTTP 慢速 | 勾选“添加后暂不开始”，未开始（界面显示已暂停） |
| t6-running.bin | HTTP 慢速 200 MB | 下载中（46%） |
| t7-queued.bin | HTTP 慢速 | 排队中（同时任务数为 1） |

“全部设置值”取自应用数据库 `settings` 表的全部 22 行；“任务列表”取自 `tasks`（运行状态快照）和 `task_specs`（任务定义）两张表的全部行。快照用 SQLite 在线备份接口只读导出（`tools/dump.py`），比对脚本为 `tools/diff.py`、`tools/tables.py`。

## 4. MSI 交互式升级对照（E1）

升级时 v10.1.0 正在运行、t6 正在下载。向导只有两页：欢迎页（文案说明“升级会自动退出旧程序，保留任务、设置和下载文件，并沿用原安装目录”）点“继续”→ 进度页；结束后窗口直接消失，没有完成页（观察项 O2）。日志显示检出旧产品 `{AA5E78EE-…}`、执行 `V7StopRunningApplications`、`MainEngineThread is returning 0`。升级后登记为 11.0.0，安装目录不变。

### MSI 交互式升级：设置（settings 表，共 22 项）

| 设置键 | 升级前 10.1.0 | 升级后 11.0.0 | 结果 |
|---|---|---|---|
| `auto_category_dirs` | `true` | `true` | 一致 |
| `auto_retry_failed_max` | `2` | `2` | 一致 |
| `browser_category_dirs` | `{"archive":"","media":"C:\\Users\\Administrator\\Downloads\\eval\\media","other":"","program":""}` | `{"archive":"","media":"C:\\Users\\Administrator\\Downloads\\eval\\media","other":"","program":""}` | 一致 |
| `clipboard_watch` | `true` | `true` | 一致 |
| `completion_sound_enabled` | `true` | `true` | 一致 |
| `default_concurrency` | `6` | `6` | 一致 |
| `default_referer` | `"http://127.0.0.1:8765/"` | `"http://127.0.0.1:8765/"` | 一致 |
| `default_user_agent` | `"EvalAgent/1.0"` | `"EvalAgent/1.0"` | 一致 |
| `download_dir` | `"C:\\Users\\Administrator\\Downloads\\eval"` | `"C:\\Users\\Administrator\\Downloads\\eval"` | 一致 |
| `download_progress_window_enabled` | `false` | `false` | 一致 |
| `download_speed_limit_enabled` | `true` | `true` | 一致 |
| `download_speed_limit_kib` | `512` | `512` | 一致 |
| `http_chunk_size_mb` | `4` | `4` | 一致 |
| `keep_temp_files` | `true` | `true` | 一致 |
| `legal_terms_accepted` | `true` | `true` | 一致 |
| `legal_terms_version` | `"2026-08-06-cn-1"` | `"2026-08-06-cn-1"` | 一致 |
| `proxy_bypass` | `"127.0.0.1,localhost"` | `"127.0.0.1,localhost"` | 一致 |
| `queue_max_active` | `1` | `1` | 一致 |
| `reduce_motion` | `true` | `true` | 一致 |
| `temp_dir` | `"C:\\Users\\Administrator\\Downloads\\eval\\cache"` | `"C:\\Users\\Administrator\\Downloads\\eval\\cache"` | 一致 |
| `theme_mode` | `"dark"` | `"dark"` | 一致 |
| `url_passwords_migrated_v1` | `"1"` | `"1"` | 一致 |

### MSI 交互式升级：任务（tasks / task_specs 表）

| 任务 | 文件名 | URL | 状态 前→后 | 已下载字节 前→后 | 总大小 | 错误码 前→后 | 队列位置 前→后 | spec_json | 结果 |
|---|---|---|---|---|---|---|---|---|---|
| task-1 | t1-hls-done.mp4 | http://127.0.0.1:8765/index.m3u8 | completed → completed | 173881 → 173881 | 173881 | None → None | 1 → 1 | 一致 | 完全一致 |
| task-2 | t2-http-done.zip | http://127.0.0.1:8765/sample.zip | completed → completed | 3000000 → 3000000 | 3000000 | None → None | 2 → 2 | 一致 | 完全一致 |
| task-3 | t3-missing.mp4 | http://127.0.0.1:8765/gone/t3-missing.mp4 | failed → failed | 0 → 0 | None | HTTP_404 → HTTP_404 | 3 → 3 | 一致 | 完全一致 |
| task-4 | t4-paused.bin | http://127.0.0.1:8765/slow/t4-paused.bin | paused → paused | 2621440 → 2621440 | 209715200 | None → None | 4 → 4 | 一致 | 完全一致 |
| task-5 | t5-not-started.bin | http://127.0.0.1:8765/slow/t5-not-started.bin | paused → paused | 0 → 0 | None | None → None | 5 → 5 | 一致 | 完全一致 |
| task-6 | t6-running.bin | http://127.0.0.1:8765/slow/t6-running.bin | downloading → paused | 96200026 → 96277850 | 209715200 | None → None | 6 → 6 | 一致 | 状态按预期变化（见说明） |
| task-7 | t7-queued.bin | http://127.0.0.1:8765/slow/t7-queued.bin | queued → queued | 0 → 0 | None | None → None | 7 → 7 | 一致 | 完全一致 |

user_version：7 → 7；各表行数：crawl_projects 0→0，credentials 0→0，event_checkpoints 1→1，handoffs 0→0，logs 72→76，media_tracks 0→0，settings 22→22，sqlite_sequence 1→1，task_ranges 0→0，task_specs 7→7，tasks 7→7

说明：t6 升级前是“下载中”，安装器结束旧程序后新版启动时它是“已暂停”，已下载字节数没有丢（升级后数值略大，是快照之后到程序被结束之间多下载的部分）。“启动时继续未完成的任务”这一设置是关闭的，所以不自动续传是预期行为。在 11.0.0 里手动点继续后 t6 从 46% 续传；再暂停 t6，排队的 t7 自动开始下载（`evidence/shots/E1-06`、`evidence/shots/E1-07`）。t6 的 `snapshot_json` 在 11.0.0 重写后不再带 `peer_count`、`seed_count`、`uploaded_bytes`、`upload_speed_bytes_per_sec` 四个 BT 字段，与 11.0.0 移除 BT 一致。

## 5. setup EXE 交互式升级对照（F2）

基线准备方式（如实说明）：MSI 路径测完后，把 11.0.0 用 `msiexec /x /qn` 卸掉，把用户数据库还原成第 3 节的升级前原始文件（`evidence/db/E0-pre-upgrade-v10.1.0/raw/`），再用 v10.1.0 setup EXE 交互式安装（F1）。也就是说这条路径的设置和任务没有在界面里重新手工建一遍，而是复用同一份 v10.1.0 数据；v10.1.0 启动后界面显示 7 个任务与设置均与第 3 节一致（`evidence/shots/F1-07`），随后手动把 t6 恢复为“下载中”，再拍快照并升级。

升级页面顺序：Burn 首页（勾选同意、点“安装”）→ 内嵌 MSI 欢迎页点“继续”→ 进度页 → Burn“安装完成”页。Burn 日志：检出旧 Bundle `{960d7cd6-…}` 10.1.0.0 与旧 MSI，`Apply complete, result: 0x0`，`Exit code: 0x0`。升级后只剩 11.0.0 的 Bundle 与 MSI 登记，Package Cache 里没有 10.1.0 的包。

### setup EXE 交互式升级：设置（settings 表，共 22 项）

| 设置键 | 升级前 10.1.0 | 升级后 11.0.0 | 结果 |
|---|---|---|---|
| `auto_category_dirs` | `true` | `true` | 一致 |
| `auto_retry_failed_max` | `2` | `2` | 一致 |
| `browser_category_dirs` | `{"archive":"","media":"C:\\Users\\Administrator\\Downloads\\eval\\media","other":"","program":""}` | `{"archive":"","media":"C:\\Users\\Administrator\\Downloads\\eval\\media","other":"","program":""}` | 一致 |
| `clipboard_watch` | `true` | `true` | 一致 |
| `completion_sound_enabled` | `true` | `true` | 一致 |
| `default_concurrency` | `6` | `6` | 一致 |
| `default_referer` | `"http://127.0.0.1:8765/"` | `"http://127.0.0.1:8765/"` | 一致 |
| `default_user_agent` | `"EvalAgent/1.0"` | `"EvalAgent/1.0"` | 一致 |
| `download_dir` | `"C:\\Users\\Administrator\\Downloads\\eval"` | `"C:\\Users\\Administrator\\Downloads\\eval"` | 一致 |
| `download_progress_window_enabled` | `false` | `false` | 一致 |
| `download_speed_limit_enabled` | `true` | `true` | 一致 |
| `download_speed_limit_kib` | `512` | `512` | 一致 |
| `http_chunk_size_mb` | `4` | `4` | 一致 |
| `keep_temp_files` | `true` | `true` | 一致 |
| `legal_terms_accepted` | `true` | `true` | 一致 |
| `legal_terms_version` | `"2026-08-06-cn-1"` | `"2026-08-06-cn-1"` | 一致 |
| `proxy_bypass` | `"127.0.0.1,localhost"` | `"127.0.0.1,localhost"` | 一致 |
| `queue_max_active` | `1` | `1` | 一致 |
| `reduce_motion` | `true` | `true` | 一致 |
| `temp_dir` | `"C:\\Users\\Administrator\\Downloads\\eval\\cache"` | `"C:\\Users\\Administrator\\Downloads\\eval\\cache"` | 一致 |
| `theme_mode` | `"dark"` | `"dark"` | 一致 |
| `url_passwords_migrated_v1` | `"1"` | `"1"` | 一致 |

### setup EXE 交互式升级：任务（tasks / task_specs 表）

| 任务 | 文件名 | URL | 状态 前→后 | 已下载字节 前→后 | 总大小 | 错误码 前→后 | 队列位置 前→后 | spec_json | 结果 |
|---|---|---|---|---|---|---|---|---|---|
| task-1 | t1-hls-done.mp4 | http://127.0.0.1:8765/index.m3u8 | completed → completed | 173881 → 173881 | 173881 | None → None | 1 → 1 | 一致 | 完全一致 |
| task-2 | t2-http-done.zip | http://127.0.0.1:8765/sample.zip | completed → completed | 3000000 → 3000000 | 3000000 | None → None | 2 → 2 | 一致 | 完全一致 |
| task-3 | t3-missing.mp4 | http://127.0.0.1:8765/gone/t3-missing.mp4 | failed → failed | 0 → 0 | None | HTTP_404 → HTTP_404 | 3 → 3 | 一致 | 完全一致 |
| task-4 | t4-paused.bin | http://127.0.0.1:8765/slow/t4-paused.bin | paused → paused | 2621440 → 2621440 | 209715200 | None → None | 4 → 4 | 一致 | 完全一致 |
| task-5 | t5-not-started.bin | http://127.0.0.1:8765/slow/t5-not-started.bin | paused → paused | 0 → 0 | None | None → None | 5 → 5 | 一致 | 完全一致 |
| task-6 | t6-running.bin | http://127.0.0.1:8765/slow/t6-running.bin | downloading → paused | 96408922 → 96505178 | 209715200 | None → None | 6 → 6 | 一致 | 状态按预期变化（见说明） |
| task-7 | t7-queued.bin | http://127.0.0.1:8765/slow/t7-queued.bin | queued → queued | 0 → 0 | None | None → None | 7 → 7 | 一致 | 完全一致 |

user_version：7 → 7；各表行数：crawl_projects 0→0，credentials 0→0，event_checkpoints 1→1，handoffs 0→0，logs 76→82，media_tracks 0→0，settings 22→22，sqlite_sequence 1→1，task_ranges 0→0，task_specs 7→7，tasks 7→7

说明同第 4 节（t6 由下载中变为已暂停，字节数保留）。

## 6. 缺陷与观察项

### D1 卸载后安装目录残留两个界面状态文件（严重程度：中；已在 main 修复，v11.0.0 资产未包含）
- 复现：安装 v11.0.0（MSI 或 setup EXE 均可）→ 启动一次再退出 → 卸载（交互或静默均可）→ 查看 `%LOCALAPPDATA%\HLSDownloader`。
- 预期：目录被删除。实际：目录仍在，剩 `tray-close-hint.marker` 与 `window-geometry.properties`。
- 四种卸载方式结果一致（`evidence/state-A2-*`、`evidence/state-B2-*`、`evidence/state-C2-*`、`evidence/state-F0-*`）。v11.0.0 的 MSI 卸载日志里没有 `V7SetUiStateDir` 动作（`evidence/logs/F0-reset-v11-msi-quiet-uninstall.log`）。
- 与 `docs/validation/v11.0.0-msi-smoke.md` 记录的是同一个问题；main 上的提交 4e8045e（PR #207）已加入卸载时删除这两个文件和目录的逻辑，发布于 v11.0.0 之后。本次没有另开 PR。该修复在正式包上的效果要等下一个版本的资产才能实测，本次**无法验证**。

### O2 MSI 交互式升级结束时没有完成页（严重程度：低；界面设计，未改）
- 复现：已装 10.1.0 → 双击 11.0.0 MSI → 欢迎页点“继续”→ 进度条走完后窗口直接关闭，没有任何“已完成”提示（`evidence/shots/E1-01`～`E1-03`）。
- 这是构建脚本有意为之（`scripts/build/set-v7-msi-rollback-order.ps1` 把 `ExitDialog` 的条件设为 `NOT JP_UPGRADABLE_FOUND`，注释为“升级只确认一次”）。用户看不到升级是否成功，是否加完成页属于界面决定，留给主人判断，没有开 PR。setup EXE 升级路径有 Burn 的“安装完成”页，不受影响。

### O3 setup EXE“选项”页的安装位置输入框是空的（严重程度：低；未改）
- 复现：运行 11.0.0 setup EXE → 首页点“选项”→ 安装位置为空（`evidence/shots/B1-02`）；实际默认装到 `%LOCALAPPDATA%\HLSDownloader`，真正的路径要到内嵌 MSI 的安装位置页才看得到。
- 若给它填默认值，Burn 会把该值作为 `INSTALLDIR` 传给 MSI，升级时可能覆盖“沿用原安装目录”的行为，不属于可以安全顺手修的问题，没有开 PR。

### O4 setup EXE 路径需要同意两次许可、走两层向导（严重程度：低；未改）
- Burn 首页勾选一次“我同意许可条款”，内嵌 MSI 许可页还要再勾选一次（`evidence/shots/B1-03`、`evidence/shots/B1-06`）。首次安装共 9 个页面。属界面流程设计。

### O5 其他
- 进度页有一瞬显示未替换的占位符：“正在复制新文件文件: [1]，目录: [9]，大小: [6]”（`evidence/shots/F2-03`）。严重程度：低，纯外观。
- 两个安装包未做数字签名。本次安装包是用 curl 下载的，没有网络标记，所以 SmartScreen 拦截情况**无法验证**。

## 7. 没有测到的范围（均为“无法验证”，不计通过）

- 非管理员账户、未提升权限下的安装与升级。
- Windows 10/11 桌面版（只有 Server 2022）。
- 自定义安装目录的安装与升级。
- 安装中途取消、失败回滚。
- 在设置页用界面逐页截图记录 v10.1.0 的全部设置（v10.1.0 只截了通用、下载、外观三张；全部设置值以数据库 22 行为准）。
- 浏览器扩展到桌面端的交接、便携 ZIP（不在本次负责范围）。

## 8. PR

本次没有开 PR：D1 已由 PR #207 在 main 修复；O2～O5 是界面或流程设计问题，不属于可安全顺手修复的缺陷，留给主人决定。
