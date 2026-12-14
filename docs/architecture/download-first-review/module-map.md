# 当前模块、依赖与调用链

本说明对应 2026-12-04 本地工作树。路径为仓库内实际路径，括号列出主要子模块。完整文件、声明与引用见 [source-index.csv](source-index.csv)。

后续 R4 合并状态见 [当前整合记录](r4-integration-20261208.md)。源码索引保留 12 月 4 日快照，不能用其行号和摘要核对当前版本。现在任务状态统一定义于 `crates/protocol/src/task_status.rs`；提示级别使用 `ToastLevel`；任务、交接和显式代理共用 CoreStore 的事务提交边界。

## 先理解五个工程

| 工程 | 是什么 | 直接项目依赖 | 谁调用、拥有何种状态 |
| --- | --- | --- | --- |
| `crates/protocol` | 任务、命令、事件、IPC 的共享数据合同 | 无其他项目 crate；serde/serde_json | Core 与所有原生客户端共同使用；不拥有运行中的任务 |
| `crates/client` | IPC 连接、启动定位、Windows 辅助 | protocol | UI/Host/CLI/Updater 以及 Core 的基础设施调用；没有下载引擎或业务数据库 |
| `native_shell` | 后台 Core、下载协议、持久化与媒体业务 | client、protocol | 唯一任务与业务状态所有者；创建 worker、读写 SQLite、管理缓存和成品 |
| `native_clients` | 启动器、Native Host、CLI、更新器入口 | client | 代理用户/浏览器/安装操作；通过 IPC 调 Core |
| `native_ui` | Slint 主窗口、确认/进度/完成窗口及辅助窗口 | client | 只拥有界面模型、选择、草稿、待处理请求与窗口状态；不独立执行下载 |

`extension` 是浏览器内的 WXT/TypeScript 工程，通过 Native Messaging 调 Host，不能直接读 Core 的 SQLite。

## 实际进程如何协作

```mermaid
flowchart TB
    Browser[浏览器：扩展后台 / 页面脚本 / popup] -->|Native Messaging| Host[HLSDownloaderNativeHost.exe]
    Launcher[HLSDownloader.exe 启动器] --> UI[HLSDownloaderPresenter.exe：Slint 窗口]
    CLI[HLSDownloaderCli.exe] -->|本地 IPC| Core[HLSDownloaderEngine.exe：Core]
    UI -->|本地 IPC| Core
    Host -->|本地 IPC| Core
    Core --> DB[(SQLite + DPAPI 凭据)]
    Core --> Workers[下载 worker]
    Workers --> Disk[任务缓存 / 断点 / 最终文件]
    Core -->|按需启动 --player-process| Player[播放子进程：libmpv]
    Core --> Local[本地媒体 HTTP 服务]
    Player --> Local
    Receiver[DLNA / Chromecast / TVBox] -->|拉取媒体| Local
    Core -->|需要更新时启动| Updater[HLSDownloaderUpdater.exe]
```

图中使用安装/便携包的文件名；直接 Cargo 构建的 Core、UI 文件名分别为 `hls-downloader-engine.exe`、`hls-downloader-presenter.exe`，不能把 Cargo 输出目录当作完整安装布局。

播放子进程由同一 Core 可执行文件的 `--player-process` 入口运行，和下载 Core 不是同一个进程。关闭主窗口不等于关闭 Core；关闭播放器停止播放。更新器在需要安装时运行，不是永久占用一个进程。

## 底层实际怎样传输和保存状态

普通 HTTP 文件不是交给 FFmpeg 下载。Rust 构造 `Job`，管理范围调度、文件偏移写入、恢复与完成发布；实际网络连接由下面的传输路径完成。

| 当前条件 | 实际路径 | 为什么不能当成三套完整下载器 |
| --- | --- | --- |
| 明文 HTTP，且直连 | `tcp_transport.rs::http_get` | 是小型 HTTP 传输适配器；上层范围调度、控制和落盘仍共享 |
| Windows HTTPS，或普通系统/手动代理 | `winhttp.rs::get` | 调 Windows WinHTTP 处理 TLS 与该类代理；不是另起一套任务状态和恢复 |
| SOCKS 或代理 URL 含认证信息 | `curl_transport` → 随包 curl-impersonate 子进程 | 当前 WinHTTP 路由不接受这两类输入，属于实际支持需求 |
| 站点被普通路径拒绝，或当前 origin 已记录适合 curl 的结果 | `fetch` / `fetch_browser_first` → 受控 curl 尝试 | 两个入口的触发条件有差别：普通路径针对 403，browser 入口还处理特定 429/503 和 TLS 错误；不能理解成任何失败都无限重试 |

重定向由 `redirects.rs` 逐跳控制，重新校验目的地、代理和 origin，处理跨站秘密与请求方法；不能把“调用成熟 HTTP 库”误解成删除这些业务约束。上述路线也没有证明手写 TCP 一定比成熟库更快；是否进一步合并，应以当前语义与实际收益决定。

Core 按队列启动任务 worker。普通多连接文件由范围 worker 领取工作；HLS/DASH 由协议层选择轨道与分片，共用 HTTP 获取。UI 使用工作队列和 IPC 收发状态，不在 Slint 事件回调里执行这些传输。

持久状态有三个不同目的：SQLite 保存任务/设置/交接及业务事件；checkpoint 与文件同步记录可安全恢复的字节或分片；进程内的控制/范围缓存减少热路径文件读取。它们不能仅因都“保存进度”就合成同一份对象。成品发布之后，UI 展示的是 Core 记录的实际路径。

## 下载任务完整调用链

### 手工创建一个普通文件下载

1. `native_ui/ui/task_editor.slint` 收集输入；`workbench/editor.rs` 构造当前 `TaskSpec`。
2. `workbench/worker.rs` 通过有界工作队列调用 `hls_client::CoreIpcClient`。阻塞 IPC 不在 UI 事件回调里直接完成。
3. `core_server.rs::dispatch` 分发请求；`download_worker.rs::CoreCoordinator::dispatch` 处理业务意图。
4. `download_worker/task_intake.rs` 展开输入、应用当前默认配置/站点规则、检查路径和显式覆盖；网络/凭据输入经专用模块处理。
5. `PersistentCore` 与 `CoreRuntime` 生成任务变化，经过持久化边界提交并发布事件。
6. `download_worker/scheduling.rs` 按队列、并发、暂停/删除/退出状态安排 worker；`worker.rs` 拥有执行边界与退出清理，`execution.rs` 选择实际传输后端。
7. HTTP 下载经 `http_transfer.rs` 构造 `Job`，调用 `http_engine::run_job_report`；接入代理、限速、连接预算、可信断点。
8. `publication.rs` 校验大小/摘要、按配置扫描、处理同名冲突、发布成品并记录真实路径，最后提交完成状态。
9. Core 事件通过客户端连接回到 UI；TaskList 与行模型更新，显示完成/失败与可执行操作。

### 浏览器发现视频或接管下载

1. `hooks.content.ts` 观察 MAIN-world 的 fetch/XHR/媒体证据；`content.ts` 关联媒体元素与页面操作。
2. `background.ts` 结合 webRequest、RequestChainStore、点击意图与资源目录，判断候选归属，不只检查 URL 后缀。
3. NativeBridge 为交接请求排队并使用业务 ID；Host 校验输入、保存授权请求上下文，向 Core 提交 `AdmitHandoff`。
4. Core 保存 handoff；通过现有 Presenter 呈现确认，或在当前快捷下载规则允许时进入同一任务构造/调度入口。
5. 插件按持久回执、任务就绪及浏览器数据保全条件决定是否取消/清理浏览器下载。回执丢失通过原业务 ID 查状态。
6. POST/Blob 等无法安全重新发起的输入可以交接浏览器已接收文件，而不是假装任何 URL 都能由 Core 重放。

### HLS / DASH 流媒体下载

1. 获取有界清单；HLS 选择主/子清单、视频/音轨、密钥、init 与分片；DASH 用 XML、Representation、Period 和 Timeline 得到需要的轨道与片段。
2. 分片继续使用共享 HTTP 获取与策略，不通过 UI 再发一遍网络请求。HLS AES-128 调用 AES 库并保留流式 CBC 输出与最终 padding 校验。
3. 已可信落盘的片段进入 checkpoint 和播放就绪索引，先写字节、同步，再标记可复用；存在一个文件不等于该文件可信完成。
4. Rust 控制分片选择、恢复、并发与直播刷新；FFmpeg 使用本地输入做合流/重封装，不接管浏览器原始凭据下载。
5. 最终文件经过同一 publication 边界。普通字幕文件由字幕侧车处理；在线云翻译是另一套可选会话。

### 边下边看与投屏

1. `download_worker/media_source.rs::mount_task_url` 选择成品文件、可信 growing file 或连续就绪的分片播放清单。
2. `playback.rs::MediaServer` 提供有 token、范围读取和边下边读能力的本地入口。
3. 本机播放走 `player_session.rs` → Player → 独立 libmpv 子进程；投屏走 `cast_session.rs` → 接收端协议和局域网媒体 URL。
4. 下载完成时尝试将本机播放切到成品；仍在读取旧片段的接收端需要保留相应缓存。
5. 停止/替换/删除按会话代数、任务归属和挂载归属清理。播放失败或关闭不应取消下载。

## Core：模块职责与依赖

下表路径相对于 `native_shell/src/`。

| 模块 | 实现内容 / 主要入口 | 当前调用与依赖 |
| --- | --- | --- |
| `bin/hls_downloader_engine.rs` | Core 启动、实例、托盘、关闭与播放子进程入口 | 调 CoreServer、tray、startup；属于应用装配 |
| `core_server.rs` | IPC 请求分发、服务生命周期、事件等待、字幕服务接入 | 调 Coordinator；启动队列/剪贴板监听及抓站线程 |
| `core_service.rs` | PersistentCore、持久命令边界、事件提交、PresenterBridge | 调 CoreRuntime、CoreStore、进度 writer；关键终态不能只改内存 |
| `core_service/recovery.rs` | 启动与异常恢复共用的状态加载、持锁异常后的内存重建 | 等待进度写线程后读取已提交行；保留既有通知与 PresenterBridge，不写回中断的内存状态 |
| `core_runtime.rs` | TaskSpec/TaskSnapshot 内存状态机、动作合法性、事件序号 | 不执行网络传输；由持久化层调用 |
| `store.rs` | SQLite schema、任务/设置/交接/凭据/抓站持久化 | rusqlite；由 Core 持有，周期 writer 使用受控的第二个连接 |
| `download_worker.rs` | CoreCoordinator、业务命令路由及跨业务装配 | 目前聚合任务、媒体、更新、交接等多项职责，是重构主边界 |
| `download_worker/task_intake.rs` | 下载输入展开、默认值、显式覆盖、校验与建任务 | 调分类、link_file、站点规则、凭据和 Core 提交 |
| `download_worker/handoff.rs` | 浏览器确认、快捷接收、请求刷新与交接归属 | 调当前任务构造；不能再维护第二套 TaskSpec 默认构造 |
| `download_worker/scheduling.rs` | 启动恢复、队列许可、并发限制与线程启动 | 注册后交给 worker 生命周期；线程创建失败会撤销登记并还原未启动状态 |
| `download_worker/worker.rs` | 捕获任务 unwind、失败上报、自动重排与退出清理 | `WorkerRegistration` 统一释放任务限速、活动登记与防休眠；在重排前按 `core → active` 锁顺序退休，内部异常不自动重试 |
| `download_worker/execution.rs` | 按任务类型路由、媒体/FTP/SFTP/本地输入执行 | 调各后端、进度与 publication |
| `download_worker/http_transfer.rs` | 文件与双轨 HTTP Job、已保存前缀和子线程协调 | 调 http_engine、media::merge；不是独立 HTTP 实现 |
| `download_worker/progress.rs` | 采样、媒体进度观察、失败归类与完成动作相关计算 | 与 relay、状态机/队列及文件事实协作 |
| `download_worker/publication.rs` | 大小/摘要、扫描、成品冲突与原子发布、真实输出路径、缓存删除 | 调 output_path、checksum、媒体会话与状态提交 |
| `download_worker/paths.rs` | 每任务目录、payload、控制与进度路径 | 调路径校验与文件名规则；只有当前下载路径，不保留种子选择文件 |
| `download_worker/settings.rs` | 当前设置与校验、缓存、写入及公开键 | 依赖 CoreStore；不是 UI 自己的配置文件 |
| `download_worker/networking.rs` | 站点规则、代理来源、凭据 hydration 与限速策略 | 调 site_rules、net_policy、credential replay |
| `download_worker/media_source.rs` | 下载任务到实际可用媒体源的选择与挂载 | 调 checkpoint/preview、MediaServer；删除中的任务禁止新挂载 |
| `download_worker/player_session.rs` | 本机播放会话、控制、mount 与播放事件 | 调 Player、MediaServer、thumbnail；目前依赖 Coordinator 发事件 |
| `download_worker/cast_session.rs` | 投屏操作串行化、来源挂载、会话控制、缓存释放 | 调 cast、MediaServer；按任务归属响应删除 |
| `download_worker/resource_commands.rs` | 探测、网页链接/资源等命令 | 调 recognize、harvest 等；归档预览使用独立 IPC 请求 |
| `download_worker/task_actions.rs` | 打开、复制、拖出成品、限速、任务辅助动作 | 调文件/窗口平台能力与 Core 事件 |
| `download_worker/updates.rs` | 更新查询、安装包下载和提交安装 | 调 updater 与签名验证；不应成为下载调度内部能力 |
| `http_engine.rs` | HTTP Job、探测、镜像选择、文件/流媒体下载入口 | 共享调度、传输适配器、策略与正文读取 |
| `http_engine/range_scheduler.rs` | 范围领取、安全动态分流、自适应连接和播放字节优先级 | 由 ranges 使用，不依赖 UI |
| `http_engine/ranges.rs` | worker 循环、206 校验、范围正文写入、有限重试 | 调 scheduler、checkpoints 与传输适配器 |
| `http_engine/checkpoints.rs` | 当前资源身份、可信范围合并与持久化 | 调原子替换、range_cache；恢复合同不能随意删 |
| `http_engine/{tcp_transport,winhttp,curl_transport}.rs` | TCP HTTP、Windows WinHTTP、浏览器指纹 curl-impersonate 适配 | 共享 Job/响应合同；不同路径确有当前用途，但请求语义应集中 |
| `http_engine/{parsing,redirects,response_body,metadata,network_scope}.rs` | URL/头部、跳转、正文 framing、有界元数据、网络访问范围 | 是传输基础能力；优先减少通用解析重复，保留 origin/代理/范围约束 |
| `media/hls.rs` 与子目录 | playlist、音轨/字幕、密钥/init、时间线、直播刷新与 HLS checkpoint | 依赖共享 identity/checkpoint/transfer；HTTP 获取 → AES/分片发布 → 本地合流 |
| `media/dash.rs` 与子目录 | XML manifest、Representation、Period、Timeline、直播、分片、预览与字幕 | roxmltree + HTTP + 本地合流；共享基础能力直接依赖 media 公共模块，不再调用 HLS 内部 |
| `media/{identity,checkpoint,transfer}.rs` | 稳定 URL 身份、原子状态写入/分片组提交、流式分片落盘与重试判断 | HLS/DASH 均向下依赖；协议清单和 checkpoint schema 留在各自协议模块；原子文件替换直接复用 atomic_replace |
| `media/{mod,merge,subtitles,preview}.rs` | URI/访问 query、FFmpeg 封装、WebVTT/SRT、片段就绪和播放优先级 | 被 HLS/DASH 和媒体服务共同使用 |
| `ftp_engine.rs` | FTP/FTPS 控制、数据连接、SIZE/MDTM/REST 恢复及多连接能力 | 当前 Windows TLS/代理基础设施；header 的“单流”描述已不足以覆盖文件内容 |
| `sftp_engine.rs`、`sftp_live.rs` | SFTP 输入、STAT/seek 断点、主机密钥与真实 SSH 会话 | 使用 russh/russh-sftp/Tokio；不是调用旧 Python 引擎 |
| `net_policy.rs`、`proxy_tunnel.rs` | 连接预算、共享退避、限速、允许主机、代理/系统代理与 FTP/SSH 隧道 | 被实际传输复用；不能简单按“兼容分支”删除 |
| `credentials.rs`、`url_credentials.rs` | 敏感请求头判定、授权 replay 的 origin 范围、URL 密码脱敏/恢复与持久引用 | 调 client 的 DPAPI；UI 和 LAN 接收端不直接拿原站凭据 |
| `output_path.rs`、`atomic_replace.rs` | 路径约束、文件名/内容类型、重名策略、原子文件移动 | 下载发布及字幕/缓存写入使用 |
| `checksum.rs`、`crypto_lite.rs` | 文件摘要、HLS 流式 AES-CBC 输出 | SHA/AES/MD5/hex 库；不是继续维护手写底层轮算法 |
| `task_control.rs`、`range_cache.rs` | 热路径控制令牌/进度文件镜像、可信范围的内存视图 | 与当前磁盘恢复格式配合，减少反复打开小文件 |
| `progress_relay.rs`、`progress_writer.rs`、`progress_facts.rs` | 合并采样、锁外周期写库、锁外采集文件事实 | 与关键状态同步提交职责不同，不是可直接合并删除的三份重复实现 |
| `playback.rs`、`media_proxy.rs` | 本地/局域网 Range 与 growing/分片媒体服务；受授权的远端媒体代理 | 给 libmpv/接收端提供数据；代理只允许已登记资源，不是任意开放代理 |
| `player.rs`、`player_thumbnail.rs` | libmpv 子进程管理与 IPC、按需 FFmpeg 缩略图 | Player 实例在 Core 侧，视频宿主与控制界面在 UI 侧 |
| `cast.rs` 与子目录 | LAN 路由、SSDP/DLNA、mDNS、Chromecast protobuf/TLS、TVBox、接收端会话 | 协议与设备基础设施；由媒体会话层调用 |
| `recognize.rs`、`harvest.rs`、`link_file.rs`、`metalink.rs` | 类型/清单探测、单页链接、文件导入、镜像输入展开 | 最终转入同一 TaskSpec/普通任务入口 |
| `crawl.rs` | 持久抓站项目、页面发现、资源同步、重写离线引用 | 复用普通 Core 下载任务，但产品职责超出普通视频下载，应隔离为可选工具 |
| `task_export.rs`、`duplicate.rs`、`category.rs`、`site_rules.rs` | 导入导出、去重、分类目录、站点设置匹配 | 任务管理基础，不能各自启动不同传输路径 |
| `subtitle_translate.rs`、`subtitle_audio_source.rs` | 可选云端实时翻译与受控音频窗口解码 | Tokio/WebSocket/FFmpeg；与普通媒体字幕文件下载分开 |
| `zip_preview.rs`、`av_scan.rs`、`motw.rs` | ZIP 目录预览、完成前扫描、下载来源标记 | 当前下载附属策略；默认路径与高级选项应清晰 |
| `updater.rs`、`native_host_registration.rs`、`startup.rs`、`win_reg.rs` | 查询更新、组件注册、启动设置和注册表 | 应用平台服务，非下载算法 |
| `clipboard.rs`、`power_action.rs`、`sleep_inhibit.rs`、`job_object.rs`、`connection_parts.rs`、`local_time.rs` | 剪贴板观察、电源操作、防休眠、子进程收束、连接图、时间换算 | 平台/展示辅助；必须按实际调用保留，清理仅测试 wrapper 或过时注释 |

## 客户端、协议与平台支持

下表 `protocol/`、`client/` 分别指 `crates/protocol/`、`crates/client/`；`native_host/` 指 `native_clients/src/native_host/`。

| 路径 | 内容 | 依赖与调用 |
| --- | --- | --- |
| `protocol/src/{contract,ipc,crawl_contract}.rs` | 任务/资源/状态/动作与 IPC 请求响应、抓站数据 | 各层共享；无数据库和引擎依赖；当前合同不含 BT 字段或命令 |
| `client/src/core_ipc.rs`（子模块 `pipe` / `server` / `client`） | 有界 JSON 帧、Windows 命名管道与测试 loopback TCP、分页与事件恢复 | 调 protocol；长连接和超时属于当前运输合同 |
| `client/src/cached_ipc.rs` | 缩略图/字幕复用连接，只读失效可重试 | UI 调用；写操作回执不明时不自动重放 |
| `client/src/{core_spawn,instance,profile_paths}.rs` | 定位组件、启动、实例/启动锁、当前数据目录、主动退出标记 | 启动器、UI、Host、Core 共用 |
| `client/src/{credential_vault,url_credentials}.rs` | DPAPI blob、密码安全表示 | Core 与 Host 的凭据通道使用；不在 UI 暴露明文 |
| `client/src/{request_validation,media_ext}.rs` | 当前输入、URL/方法/文件名、资源 key、媒体分类 | 各原生入口共享；不要再复制一份规则 |
| `client/src/{file_transfer,window_util,tray,runtime_log}.rs` | 文件剪贴板/OLE、HWND、托盘、日志 | 原生客户端与 Core 平台集成；无业务数据库 |
| `client/src/update_install.rs` | 安装器身份/签名、升级进程和结果报告 | 独立 updater 与 Core 更新业务调用 |
| `native_clients/src/bin/*` | 桌面启动器、CLI、Native Host、Updater 四个入口 | 全部依赖 client；不是四个下载引擎 |
| `native_clients/src/native_host/{mod,framing,transport}.rs` | 会话与 Native Messaging 帧、Core 连接/启动 | 浏览器调用；远端 Core 是生产状态所有者 |
| `native_host/{resources,handoffs,media_push,backend}.rs` | 资源解析/请求凭据、持久交接、媒体推送、Core 调用适配 | 复用 protocol/client；Local backend 只在 Core 测试夹具中编译 |

## 桌面界面与交互

Rust 路径相对于 `native_ui/src/`，`ui/` 路径相对于 `native_ui/`。

| 模块 | 职责 | 状态和调用 |
| --- | --- | --- |
| `hot_main.rs` | Slint 类型、启动装配、驻留 Presenter、事件循环与主窗口协调 | 当前仍是中心入口；它不直接使用 SQLite |
| `presenter/{offers,handoff_state,duplicates,confirmation,confirmation_commands}.rs` | 交接列表、去重、确认窗口、确认动作 | 操作已存在的 Core handoff，不启动第二个下载器 |
| `presenter/{hud,events,completion,window}.rs` | 进度 HUD、事件反应、完成窗口与窗口行为 | 使用同一任务快照与 Core 命令 |
| `presenter/{settings,settings_runtime,format,fixtures}.rs` | Presenter 设置/当前显示状态、格式化、视觉夹具 | fixtures 是开发能力，不是业务状态来源 |
| `workbench.rs`、`task_list.rs` | 主窗口控制器、任务/选择/过滤/版本模型 | Core 状态只读映射；稳定 ID 与事件版本防回退 |
| `workbench/{actions,editor,responses}.rs` | 用户动作、新建/编辑、异步 IPC 回应 | 构造结构化 Core 请求；不在 UI 回调内执行网络传输 |
| `workbench/{rendering,details,dialogs,clipboard,worker}.rs` | 行/导航/菜单、详情、辅助窗口、粘贴、IPC 队列 | 仍共享 Workbench 状态；拆文件后下一步应明确组件所有者 |
| `settings_editor.rs`、`site_rules.rs`、`queue_editor.rs` | 设置与规则草稿、队列编辑/验证 | 通过 IPC 保存，不另写用户配置数据库 |
| `resource_tools.rs` | 网页资源/抓站/ZIP 预览工具窗口 | 复用资源列表；已删除种子选择状态和任务 ID 参数 |
| `cast_tools.rs`、`media_controller.rs` | 接收端选择/控制、本机播放器窗口与会话同步 | 调 Core 媒体命令、会话代数与独立有界队列 |
| `player_subtitles.rs`、`service_settings.rs` | 桌面云翻译的预取/暂停归属与服务设置 | 通过 Core，不从 UI 直接重放原站认证媒体 |
| `system_tools.rs`、`system_tools/{extension_install,extension_archive}.rs` | 浏览器组件安装、通知、更新/说明、扩展目录发布 | 调平台能力与 Core；通用 ZIP 处理应减少自有格式维护 |
| `activation.rs`、`native_window.rs`、`file_dialogs.rs` | 窗口显示意图、DWM/原生句柄/DPI、系统文件对话框 | 这些平台差异不是旧产品版本兼容 |
| `table_layout.rs`、`target_check.rs`、`wildcard.rs`、`speed_stats.rs`、`theme.rs`、`core_feedback.rs` | 列宽、保存前检查、批量 URL、速度摘要、主题和错误反馈 | 多为纯计算/显示适配；复用现有入口 |
| `offscreen.rs`、`wiring_tests.rs` | 软件渲染夹具与动作连通性检查 | 用于开发验证；不能把截图/源码扫描等同真实设备行为 |
| `ui/theme.slint`、`workbench_components.slint`、`dialog_components.slint` | 主题与共享基础控件、图标、焦点与状态样式 | 所有窗口应该沿用这套组件；已删除无引用的 media-tint/archive-tint 旧别名 |
| `ui/workbench.slint`、`task_row.slint`、`task_inspector.slint` | 工作台装配、独立任务行与按需详情 | 窄窗口双行、宽窗口表格；同一稳定任务模型与增量更新；行只通过显式回调请求操作 |
| `hot.slint` | 确认/进度/完成页面 | 沿用同一主题及共享控件 |
| 其他 `ui/*.slint` | 设置、规则、队列、新建、详情、媒体、投屏、资源与系统窗口 | 与相应 Rust 控制器一一衔接 |

## 浏览器扩展

`entrypoints/` 路径相对于 `extension/`，其余库文件相对于 `extension/lib/`。

| 模块 | 实现与职责 | 主要调用方向 |
| --- | --- | --- |
| `entrypoints/background.ts` | 浏览器事件装配、资源/下载裁决、交接、状态和提示 | 调下面多数库，是当前最大聚合点 |
| `entrypoints/hooks.content.ts` | 页面主环境 fetch/XHR、清单/MSE 证据观察 | 有界证据 → content/background；不是全站内容抓取器 |
| `entrypoints/content.ts` | 页面媒体关联、浮动入口、页面链接收集、操作反馈 | 调资源/overlay/发送状态库，并向 background 发意图 |
| `entrypoints/takeover.content.ts` | 普通下载链接/点击意图拦截与浏览器回退 | 调 clickIntent/directLink；下载裁决在后台 |
| `entrypoints/popup/*` | 工具栏资源列表、清晰度/下载/媒体动作与主程序启动 | 调后台消息和共享资源/发送状态，不直接用原生管道 |
| `entrypoints/subtitle-pcm.ts` | 音频 PCM worklet | 仅可选字幕音频链路使用 |
| `requestChain.ts` | 请求/响应/重定向与可重放上下文关联 | background 使用；凭据应保持请求与 origin 归属 |
| `resources.ts` | 资源类型、归属、身份、合并、排序、接管规则 | 被后台/页面/popup 共同使用；当前职责过宽，应分清模型、身份与业务判定 |
| `siteManifest.ts`、`manifestSniff.ts` | 站点 JSON/视频 ID、HLS/DASH 证据识别与 MIME | 向统一资源模型提供观察结果 |
| `hlsManifest.ts`、`hlsInspection.ts`、`dashInspection.ts`、`manifestInspection.ts`、`inspectionCache.ts`、`boundedResponse.ts` | 扩展侧清晰度与媒体元数据检查、有界读取/缓存 | 是显示/候选识别，不是 Core 完整下载与恢复引擎的第二份实现 |
| `browserCookies.ts`、`browserCookieAccess.ts`、`urlQuery.ts` | Cookie 规则/分区/访问、原始访问 query | 授权后向 Host 提交必要上下文；同一分区解析服务预检查与实际读取 |
| `clickIntent.ts`、`clickIntentStore.ts`、`directLink.ts`、`directResponse.ts`、`fileTakeover.ts` | 用户下载意图、普通文件响应与是否可加速 | 不把所有媒体/脚本请求都当成下载 |
| `takeover.ts`、`pausedHandoffFollowups.ts`、`handoffSuppression.ts`、`takeoverSettingsSync.ts` | 接管状态、浏览器保全、重启跟进、抑制及设置同步 | 处理当前浏览器/桌面双端责任；不是可随意删掉的旧版本兼容 |
| `nativeBridge.ts`、`browserClient.ts`、`storeIdentity.ts` | Native Messaging 队列/超时/连接、客户端身份与扩展身份 | Host 是唯一原生入口；明确未发送与回执不明的区别 |
| `desktopLaunch.ts`、`productCopy.ts`、`version.ts` | 当前桌面启动回执、用户文案、版本比较 | popup/后台使用；不要让生产代码为测试 mock 缺失导出而保留降级实现 |
| `mediaOverlay.ts`、`mediaPush.ts`、`popupFilter.ts`、`harvestLinks.ts`、`selectionLinks.ts`、`contextMenuActions.ts` | 页面几何/悬浮行为、投屏资源、列表筛选、页面链接与菜单规则 | 复用资源目录与后台动作，避免多个入口自己构造下载请求 |
| `downloadConfirmation.ts`、`downloadSendState.ts`、`sendResetTracker.ts`、`asyncDeadline.ts` | 等待确认、按钮状态、过期计时、超时界限 | 页面/popup 共用；业务状态与临时视觉状态分开 |
| `domPatch.ts`、`contentStyle.ts`、`theme.ts`、`format.ts` | DOM 增量更新、样式、主题与格式化 | 不应该读取原生任务持久状态 |
| `sessionListStore.ts`、`blobSourceStore.ts`、`blobOwnership.ts`、`hlsWorkerOwnership.ts` | 存储并发、Blob 来源与 ArrayBuffer 归属 | 防止响应体或 worker 消息的唯一数据被提前销毁 |
| `browserCapabilities.ts`、`sniffCommand.ts` | 当前 Chrome/Firefox API 差异与嗅探消息分发 | 当前平台支持合同，不是虚构未来兼容 |
| `subtitle*.ts` | 可选字幕设置、音频、页面/popup 控件、预取与背景会话 | 通过后台/Core 服务调用，不能混进下载接管的唯一必经链 |

## 构建、配置、测试与历史

- 根 Cargo.lock 与扩展 pnpm-lock.yaml 固定实际依赖；Cargo workspace 是原生实现唯一构建图。
- `config/release/third-party-components.json` 固定 FFmpeg、libmpv、Vulkan loader 与 curl-impersonate 的版本/获取和分发路径。
- `scripts/build/`、`install/`、`release/`、`validation/`、`visual/` 分别负责构建、安装、发布与证据。它们不是常驻产品模块；维护数量多不直接等于运行开销大。
- `tests.rs`、`*.test.ts` 与集成测试中存在模拟 Core/浏览器/设备。测试夹具应验证生产路径，不应让只在夹具中存在的实现进入生产。
- `docs/releases/`、Git 中历史分析和 `artifacts/` 的验收快照均不能替代当前源码说明；本地 IDM 参考目录不属于本项目构建和交付物。

完整索引的“声明/引用”来自结构扫描，辅助导航，不是自动证明函数无用或模块无耦合。删除候选仍应核对实际调用、当前配置和持久数据合同。

## 当前异常边界的限制

任务执行期间的 unwind 会转为固定 `WORKER_PANIC` 错误，不把 panic payload 复制进任务错误，也不自动反复重排。退出登记具有一次性语义：旧 worker 已退休之后析构，不能移除相同 task ID 的新 worker。

若异常发生在持有 Core 状态锁期间，协调器及成品发布收尾共用的取锁入口会等待已提交进度写入，再从 SQLite 重建任务、参数和待处理交接。重建成功后解除毒化标记，沿用现有通知与窗口通道；事件序号检查会要求过期客户端重新读取快照。未提交的内存进度不写回数据库，任务文件与断点仍保留。异常任务随后按失败处理并释放队列，已发布成品则继续记录完成状态。

数据库读取失败时保持锁不可用，返回恢复错误；不能把解除毒化标记当成任意异常的通用修复。其他活跃传输仍可能因异常窗口内的取锁失败而结束，需要按任务错误重试。本批不承诺进程终止、内存不足或任意外部服务故障都能自动恢复。

站点规则当前代理模式为 `inherit/direct/system/manual`；只有 manual 模式携带代理地址。UI 不按旧代理 URL 猜测模式，Core 使用同一个规则解析结果处理任务及探测。
