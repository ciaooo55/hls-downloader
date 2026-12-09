# R4 整合状态

日期：2026-12-08。本文对应本地主工作树的整合结果；[R4 审查](r4-review-20261208.md)记录的是整合前的交付包，[前端交接](frontend-review-handoff.md)和[五轮记录](iterations.md)保留较早快照的事实。

## 当前实现

- 沿用 R4 的 Cupertino 控件风格、统一主题令牌和精简任务行，桌面仍使用 Rust + Slint 1.17.1、winit 与软件渲染。主窗口、确认、进度、完成、设置和辅助窗口共用现有主题与控件。
- 设置分为通用、下载、计划、浏览器、媒体、高级六组。新建、搜索和任务检视在工作台提供入口，设置与全局操作位于更多菜单；粘贴保留 Ctrl+V。
- 更多菜单的全部开始/暂停作用于全部任务，选中操作仅作用于选中行。Core 提供的可用动作继续决定哪些任务可以执行；普通开始不会重新下载已完成任务。
- 本次会话中观察到的失败任务保留错误原因、重试、关闭提示和查看任务入口。历史失败记录不会因为收到快照就弹窗。用户关闭失败提示后，其他下载仍可显示。
- 通用 → 通知中的“完成后打开保存位置”通过 Core 设置持久化，再由完成事件触发打开目录；它独立于完成弹窗和电源动作。
- 保留本地已有的下载恢复、浏览器移交、普通字幕、播放与投屏，以及 TVBox、云字幕翻译、抓站和 ZIP 预览入口。完整 R4 源码包中的功能裁剪没有作为界面整合的默认范围。

## 收敛时确认的问题

系统窗口的 `"page:" + item.page` 分别产生 `page:browser`、`page:notices`、`page:updates`、`page:about`，均有 Rust 分发分支。此前的动作连通检查没有展开这种循环表达式，属于静态提取器遗漏；当前提取器已支持该形式，无需改变产品导航。

失败浮窗存在一个独立的时序回归：下载失败事件先到、暂停请求的错误回执后到时，`clear_pause_pin` 会删除所有非活动记录，连带丢掉刚保留的失败原因。现改为只移除暂停记录，并扩展已有回归，确定性覆盖两种事件先后顺序及失败原因保留。

## 完整差异收敛

随后按完整 R4 源码逐项比较剩余差异，补齐此前未合并的改进：

| 范围 | 当前处理 |
| --- | --- |
| 任务状态 | Core 的队列占用、合法动作、进度合并与持久化统一使用协议状态分类，覆盖 processing/remuxing/finalizing；加载及更新任务参数时同步连接上限 |
| 通知 | 采用 `ToastLevel`，提示级别只表示语气；电源倒计时结束继续使用独立事件 |
| 数据提交 | 创建任务、显式代理、快速接收交接在同一事务内提交；删除创建后再单独写代理的接口 |
| 退出与成品 | 退出等待检查点并提交关闭状态，失败时撤销退出门禁；成品写库失败仍将运行态收束，保留下次恢复所需数据 |
| 查询与 IPC | 单任务查询只答复请求方；禁止 IPC 客户端写内部进度；清空完成任务统一由协调器处理文件与挂载清理 |
| 媒体服务 | 本地播放与投屏共享同一套成功初始化缓存策略，瞬时启动失败不再永久缓存 |
| 共同基础代码 | HTTP Authority 直接依赖 `http`；FTP/SFTP 使用 `percent-encoding`，FTP 保留现有严格转义检查；复用 Win32 字符串转换与操作系统随机数源 |
| 投屏解析 | HTTP 头、分块完成判断与有界解码归到公共 LAN 模块，DLNA 和 TVBox 共用；SSDP 直接启动，删除恒真开关 |
| 缓存策略 | 临时文件设置读取集中处理，默认按设置清理；锁或设置读取失败时保留数据 |
| 扩展资源 | 仅对网页暴露实际使用的浮层图标和字幕 AudioWorklet，并采用 R4 的动态资源地址策略 |
| 遗留清理 | 删除无调用的粘贴图标、BT 夹具、内部进度注入比较脚本，更新其调用者；保留隔离任务准备和播放器故障检查 |
| 文档 | 对齐设计、模块入口与脚本说明；12 月 4 日索引和界面证据明确保留为历史快照 |

TVBox、云字幕、抓站、ZIP 预览、浏览器 POST/Blob 移交及其凭据/会话约束继续保留，没有用 R4 完整 ZIP 覆盖本地。现有大协调器未为行数另建抽象或框架。

源码收敛后才进入最终验证。下述 11 项用例和截图属于此前 UI 整合阶段；最终 Core 合并的验证结果单独记录，不能直接继承。

## 最终验证

全部源码、配置和调用者收敛后实际执行：

- `cargo check --offline --locked --workspace --tests --jobs 1`：通过，覆盖所有 workspace 成员及其测试目标。
- 78 项相关 Core 回归通过，覆盖状态/动作/队列、事务与凭据回滚、单任务只读查询、内部进度 IPC 限制、退出检查点、成品清理、计划暂停、FTP/SFTP 和公共投屏响应解析。首轮一项断言仍写死旧的 TVBox 错误前缀，改为检查拒绝未知编码的原因后单独通过；已通过用例没有重复执行。
- `cargo test --offline --locked --jobs 1 -p hls-protocol --lib`：15 项通过。
- 扩展 `pnpm run typecheck` 和 `pnpm run build`：通过，生成 Chrome/Firefox 两套产物；清单只对网页开放实际使用的 `icon-32.png` 与 `subtitle-pcm.js`，启用动态地址。
- 本轮改动的 Python 维护脚本通过语法解析，`git diff --check` 通过。

首轮编译暴露的一处存储测试旧参数调用已修正。生产代码没有为旧测试恢复重复接口或内部进度写入通道。

没有运行全仓行为测试、重新构建 UI 可执行文件、生成发布安装包或新增实体投屏/原生视频验收。以下开发 UI 程序与截图来自完整 Core 收敛前的界面阶段；当前合并结果以源码和本节最终检查为准。

## 先前界面阶段的验证

此前步骤已执行工作区编译检查、客户端和扩展回归；这些历史结果不能代替最终源码的行为检查。本次检查沿着系统导航、全部/选中操作、完成设置和失败浮窗的实际调用链进行。针对最后的修改，只运行浮窗与动作连通的现有定向用例：

```powershell
cargo test --offline --locked --jobs 1 -p hls-native-ui --bin hls-downloader-presenter -- progress_hud_ failed_task_hud_ slint_actions_reach_rust_dispatchers --test-threads=1
```

实际结果：11 项通过、0 项失败，208 项无关用例未执行；用例执行耗时约 2.4 秒。

当前开发界面程序已构建成功，截图功能通过开发专用 feature 启用，没有构建发布安装包：

```powershell
$env:CARGO_INCREMENTAL = '0'
cargo rustc --offline --locked --jobs 1 -p hls-native-ui --bin hls-downloader-presenter --features visual-fixtures -- -C codegen-units=256
```

从该程序生成并逐张查看了以下画面。截图使用生产 Slint 组件、Rust 夹具和隔离示例数据；没有连接现有 Core 或读取真实任务库。

| 画面 | 夹具参数 | 逻辑尺寸 | 离屏缩放 |
| --- | --- | --- | --- |
| [宽工作台，浅色](images/r4-integration/workbench-wide-light.png) | `workbench` | 1100×720 | 100% |
| [窄工作台，深色](images/r4-integration/workbench-compact-dark-125.png) | `workbench --dark` | 560×480 | 125% |
| [下载设置，浅色](images/r4-integration/settings-download-light.png) | `settings` | 960×680 | 100% |
| [任务失败，浅色](images/r4-integration/progress-failed-light-150.png) | `progress-failed` | 380×176 | 150% |

宽/窄任务行的中文名称和操作入口没有明显重叠，失败原因、重试、关闭和查看任务按钮完整可见。失败夹具使用真正的 Failed 快照和正式 UI 映射，不用操作报错文本模拟任务失败。设置图只包含示例字段，确认常规高度下的字段、侧栏和保存按钮布局，不证明全部设置字段的滚动与交互均已验收。

复现时以项目根目录为工作目录，使用 `--visual-fixture <夹具参数>`；通过 `HLS_V7_RENDER_PNG` 设置输出位置、`HLS_V7_RENDER_SIZE` 设置逻辑尺寸、`HLS_V7_RENDER_SCALE` 设置缩放。`HLS_V7_DATA_DIR` 应指向项目内的临时目录，`HLS_V7_PIPE` 设置为一个独立且不存在的管道名；移除当前截图进程中的 `HLS_V7_CORE_TCP` / `HLS_V7_CORE_BIND`，避免回退连接现有 Core。

离屏模块实际输出同名 `.ppm`，本次使用现有 Pillow 12.3.0 转为 PNG；重现转换可运行：

```powershell
python -c "from PIL import Image; import sys; Image.open(sys.argv[1]).save(sys.argv[2])" <输入.ppm> <输出.png>
```

`artifacts/validation/download-first-iterations/` 仍对应 12 月 4 日版本。离屏缩放检查不代替 Windows 桌面 DPI 切换、播放器原生视频宿主或实体投屏验收；本次没有新增这些验收数据，也没有当前运行性能测量。

源码修改保留在当前工作树，未提交、推送或发布。R4 输入保留于 `.tool-cache/reviews/r4-20261208/` 供差异复核，Cargo 构建缓存沿用 `.tool-cache/build-cache/`。

本轮临时 profile、验证目录和转换用 PPM 已清理，保留上述 4 张 PNG；构建和界面夹具进程均已退出。

完整 Core 收敛后的临时验证目录 `.tool-cache/validation/r4-final-integration/` 也已清理，构建和回归进程均已退出。标准 Cargo 缓存及 `extension/.output/{chrome-mv3,firefox-mv3}/` 构建产物保留；暂存区为空，未创建提交。

## GitHub 同步交付

上述“未提交”描述记录验证结束时的状态。随后按用户要求将本轮源码、配置与文档统一提交到 `wip/download-first-r4-integration`，通过 PR 同步 GitHub。工作区缓存、解包的 R4 输入和扩展构建产物仍按现有忽略规则保留在本地。报告引用的 7 张界面截图已归入本目录 `images/`，随文档一起交付；旧 `artifacts/` 路径只用于说明历史生成位置。

PR #197 的远端检查补充：按 CI 规定完成 workspace Rust 格式统一；`serde_json` 锁定版本由 1.0.151 更新至 1.0.157，修复 RustSec RUSTSEC-2026-0659、RUSTSEC-2026-0649、RUSTSEC-2026-0650。没有放宽依赖审计策略，其他锁定依赖不变。远端 CI 结果与本地验证分别记录，不能以已推送代替检查通过。

完整 Core 回归暴露的缓存发布竞态已修复：播放线程提交字节优先级时持有成品发布状态锁，`complete_download` 等待在途写入后才允许调用方清理缓存，避免 Windows 删除目录时出现残留文件。其余失败用例已对齐明确的手动代理模式、curl 配置统一从 stdin 读取、无验证器断点仅同进程复用、直播过期分片跳过且不记为下载成功的当前合同。6 项失败用例定向复核全部通过；没有恢复旧代理推断或放宽断点身份校验。

CI 后续静态检查要求也已本地复核：Core 的 `cargo clippy --all-targets -- -D warnings`（沿用 CI 原有结构性例外）和协议/客户端/Native Clients 的全部目标 Clippy 均通过。直接简化手工后缀截取、多余泛型借用、`map_or` 和 BT 裁剪后的单元素测试循环，没有新增 lint 忽略。

`18183b5` 的 Native presenter 远端任务中，219 项测试和程序构建均已通过，最后由三条 Clippy 诊断导致任务失败；`test` 是上游任务的汇总门禁，没有独立测试失败。本轮将窗口恢复返回的嵌套元组改为具名结构，移除电源提示的多余借用，并以 `is_multiple_of(4)` 表达原有刷新周期，未改变窗口几何和计时行为。

修复后本地执行 `cargo clippy --offline --locked --jobs 1 -p hls-native-ui --bin hls-downloader-presenter -- -D warnings -A clippy::while_let_loop` 通过，沿用 CI 的原有例外，没有新增 lint 忽略。workspace 格式检查和差异检查通过；没有重复运行已通过的桌面全套测试。

`529abc29` 的 Rust Core 任务继续执行到协议边界测试后发现一条旧断言：`legal_accepted` 已声明为可省略字段，测试仍要求缺失时报错。现让最小设置响应省略该字段，验证解码后为 `false`，并保留其余必填字段的拒绝检查；生产协议不变。`cargo test --offline --locked --jobs 1 -p hls-protocol --test wire_contract_boundaries` 的 18 项测试全部通过，workspace 格式检查和差异检查通过。

`e808c5c6` 的远端测试、客户端构建与依赖边界检查通过，后续 Rust 1.98.1 Clippy 要求定长分包使用 `as_chunks`。TS 时间戳扫描已改用 `as_chunks::<TS_PACKET>().0`，仍只处理完整的 188 字节包并忽略尾部不足一包的数据。此前本地 Clippy 为 1.97.1，本轮验证改用 CI 同版的 1.98.1。

本地 `cargo +1.98.1 fmt --all -- --check`、Core 的全部目标 Clippy（保留 CI 原有三项结构性例外），以及协议、客户端、Native Clients 的全部目标 Clippy 均通过。未新增 lint 忽略，未重复运行远端已经通过的测试套件。
