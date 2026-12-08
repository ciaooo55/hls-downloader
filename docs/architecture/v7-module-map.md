# HLS Downloader 原生模块与功能衔接

当前产品模块的入口与职责如下；验证来源见[当前验证表](../validation/current-evidence.json)。

| 板块 | 主要实现 | 当前行为 |
| --- | --- | --- |
| 任务与持久状态 | `native_shell/src/core_service.rs`、`store.rs`、`contract.rs` | Rust Core 持有任务、设置和凭据；桌面及插件通过 IPC 发命令、读事件 |
| 下载与恢复 | `download_worker/{task_intake,scheduling,worker,execution,http_transfer}.rs`、`http_engine/`、`media/{hls,dash}/` | HTTP、HLS、DASH、FTP/FTPS、SFTP；暂停/续传、重试、计划、校验和、请求刷新 |
| 下载缓存 | `download_worker/publication.rs` | 成品发布和字幕处理后按保留临时文件设置清理；失败/暂停保留续传数据；删除任务按操作处理缓存和成品 |
| 主工作台 | `native_ui/src/workbench/`、`native_ui/ui/workbench.slint` | 新建、批量、抓取、队列、搜索筛选、详情、选择操作和错误反馈；设置通过 Core 持久化 |
| 内置播放器 | `native_ui/src/media_controller.rs`、`native_ui/ui/media.slint`；Core player 会话与媒体服务 | 独立、可缩放的播放窗口，关闭只停播、下载继续；时间轴、缓冲、音量、倍速、音轨/字幕、全屏；下载中播放，完成后原会话切换成品 |
| 浏览器插件 | `extension/entrypoints`、`extension/lib` | 媒体发现、清晰度选择、下载接管、复制、字幕会话控制及推送；字幕服务和密钥在主程序设置，实际传输交给 Core |
| Native Messaging | `native_clients/src/native_host/`、`native_host_registration.rs` | 浏览器与 Core 之间的有界消息及精确 Host 注册 |
| 确认/进度/完成窗口 | `native_ui/src/presenter/` | 独立提示窗口，通过同一 Core 获取任务和发送操作 |
| 字幕 | Core 字幕链路、插件字幕入口 | 音频预取和翻译状态；本轮没有上传音频或重新验收真实云端服务 |
| 投屏与 TVBox | Core 媒体推送和控制链路 | 独立控制用途；实体设备仍在本轮验收排除范围 |
| 安装与交付 | MSI、`scripts` 的打包及生命周期工具 | 安装可选路径；新配置默认 Windows Known Folder Downloads，支持被用户迁移的下载文件夹；未签名包手动升级 |

主窗口关闭和传输生命周期由不同进程负责，关闭播放器不会删除任务。任务删除、删除任务及文件、筛选清理的范围不同，操作按界面确认执行。安装目录大小主要来自 FFmpeg、libmpv 等原生依赖，不等同于常驻内存。

当前 canonical 功能合同为 `config/release/feature-parity.json`，发布门禁读取其中的 `release_ready`。其中历史 verified 记录只说明所列版本与场景已有证据，不能继承为当前源码及成品的全功能认证。当前二进制、逐项实测和未完成项以本轮记录与交付来源文件为准。

实现按具体职责划分，大型实现的单元测试放在所属模块的 `tests.rs`。缩略图与桌面字幕复用 `crates/client/src/cached_ipc.rs`；只读请求可在缓存连接失效后重试，写请求丢失回执时不会自动重发。HLS AES 和文件摘要调用 RustCrypto/AES、SHA 和 MD5 库，不维护手写算法。浏览器入口复用 NativeBridge 的错误分类，Cookie 读取、发送状态计时和页面样式分别由 `browserCookieAccess.ts`、`sendResetTracker.ts`、`contentStyle.ts` 负责。

当前工作台任务行与检视面板分别位于 `task_row.slint`、`task_inspector.slint`；BT 功能已移除，站点代理合同使用显式 inherit/direct/system/manual 模式。
