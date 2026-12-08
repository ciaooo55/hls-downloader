# 前端审查交接说明

日期：2026-12-04。本说明对应源码包中的当前工作树，包含尚未提交的改动；不能用远端仓库或历史安装包代替这个快照。

本文保留 12 月 4 日交接快照。12 月 8 日已整合 R4 界面，当前采用的风格、设置分组、动作与验证边界见 [R4 整合状态](r4-integration-20261208.md)；下文的问题清单和截图应按历史快照理解。

## 产品目标

这是一款以文件、HLS/DASH 流媒体下载为主的 Windows 下载器。用户看到网页视频后，可以下载，再从同一任务按需播放、边下边看或投屏。播放与投屏是下载的辅助能力。当前不做 BT，也不应把主界面扩展成媒体中心。

## 先确认实际技术结构

- 桌面界面使用 Rust + Slint 1.17.1，没有嵌入 WebView。构建选择 winit、软件渲染和 Fluent 控件风格，见 [Cargo 配置](../../../native_ui/Cargo.toml) 与 [构建入口](../../../native_ui/build.rs)。
- 桌面工作台通过 `hls-client` 的本地 IPC 调 Core。下载、SQLite、断点和媒体业务由 Core 持有，UI 不直接执行下载或读写业务数据库。
- 浏览器扩展是另一个前端，使用 WXT + TypeScript，通过 Native Messaging → Native Host → Core 交接资源；不能把扩展和 Slint 桌面混为同一套网页界面。
- Slint 可以实现现代界面。当前观感首先受到信息组织、排版、视觉层级与交互设计影响，尚无证据说明必须通过更换框架或增加 GPU 渲染才能解决。

## 当前仍存在的主要问题

以下区分视觉评估与代码结构问题，不把主观观感直接当作功能缺陷。

| 问题 | 当前证据 | 对用户或维护的影响 | 建议改法 |
| --- | --- | --- | --- |
| 视觉强调过多，下载信息的主次不够清楚 | [任务行](../../../native_ui/ui/task_row.slint) 的宽布局同时显示图标底板、协议徽标、进度条、百分比和状态胶囊；导航也重复强调计数 | 文件名、速度和需要处理的问题没有形成足够明确的阅读顺序，整体仍有控件堆叠感。这是视觉评估，不是渲染器能力限制 | 以文件名为第一层、当前进度/速度为第二层；协议等辅助信息降级，减少重复状态和装饰容器 |
| 字号与密度尚未形成统一规则 | 任务行有 11、12、13.5、14px；[导航计数](../../../native_ui/ui/workbench_components.slint) 的紧凑模式只有 8px；[工作台](../../../native_ui/ui/workbench.slint) 的宽/窄行高为 68/88px | 小字、计数与较大的行容器并存；紧凑侧栏的 `99+` 计数容易干扰图标辨识。当前截图中可以观察到这些现象 | 统一正文、辅助文字、标题、图标和间距规则；按中文长文件名与实际 DPI 校验可读性，减少每行非必要内容，直接改现有令牌和组件 |
| 工作台控制器职责仍集中，拆文件没有完成状态归属的拆分 | [Workbench](../../../native_ui/src/workbench.rs) 仍有 1522 行，并同时保存新建窗口、设置、详情、队列、资源工具、媒体、投屏及多类请求状态；子文件继续在同一个对象上实现方法 | 修改一个窗口流程仍可能牵动公共绑定、请求响应和其他窗口状态，维护成本高。行数仅用于定位，不是单独的缺陷判据 | 让新建下载、设置、任务详情等各自拥有草稿和待处理请求；工作台保留任务列表、选择与装配职责，沿用现有 IPC 和组件，避免增加多层框架 |
| 动作身份与显示文案混用 | [动作分发](../../../native_ui/src/workbench/actions.rs) 同时匹配 `task:cast`、`task:push_tvbox`、`投屏到电视`、`TVBox 推送`；[菜单生成](../../../native_ui/src/workbench/rendering.rs) 与布局层分别组织动作 | 显示文案变化可能影响行为；任务入口与工具入口的选择规则分散，容易出现菜单与实际动作不一致 | 使用稳定动作标识，显示文案只用于展示；明确传入当前任务或允许选择其他来源的上下文。两个入口目前有真实语义区别，不能把它们直接当成无用兼容删除 |

[workbench.slint](../../../native_ui/ui/workbench.slint) 当前仍为 1179 行，[hot.slint](../../../native_ui/ui/hot.slint) 为 1210 行。下一步拆分应依据独立状态和交互职责，不能只把大文件机械切碎。

浏览器扩展的后台、页面入口和 popup 仍分别约 3770、2881、2029 行，资源关联、接管裁决、提示和通道状态较集中。这需要单独审查，但不能据此解释桌面窗口的视觉问题。入口见 [background.ts](../../../extension/entrypoints/background.ts)、[content.ts](../../../extension/entrypoints/content.ts)、[popup](../../../extension/entrypoints/popup/main.ts)。

## 已经做过的调整

不要把下面这些已经修掉的问题继续作为当前缺陷报告：

- 已删除 BT 引擎、协议、设置和桌面/扩展入口，聚焦普通文件与流媒体下载。
- 已拆出 [任务行](../../../native_ui/ui/task_row.slint) 与 [任务检视](../../../native_ui/ui/task_inspector.slint) 组件，列表仍使用稳定任务 ID 和增量更新。
- 顶栏已收拢为创建、粘贴、搜索和菜单；批量操作在选中后显示，全局开始/暂停位于工具菜单。
- 窄列表已经改成双行布局；侧栏收起阈值调整到 800px，最小窗口为 560×360。
- 设置已分为下载、浏览器、播放与投屏、高级四类。[新建下载](../../../native_ui/ui/task_editor.slint) 已有高级选项折叠，清晰度也只在存在候选时显示。
- 实际截图发现的进度条起点、标题过早省略和品牌文字挤压已经修正。

这些调整解决了局部布局和入口问题，还没有完成整套视觉规则与主要使用流程的统一设计。

## 应优先评审的使用流程

1. 从网页或桌面粘贴链接，确认保存位置；识别到流媒体时再选择清晰度和音轨。
2. 下载中快速找到文件名、速度、剩余进度和暂停操作；失败时看见原因及可执行的重试。
3. 视频任务按需播放或投屏；关闭会话不影响下载，下载完成后仍能继续观看。
4. 完成后直接打开文件或目录；连接分段、协议详情和诊断日志按需展开。

需要重点检查动作入口、选择状态、忙碌状态、失败反馈和窗口切换的一致性。这里列的是评审任务，不代表这些流程已经发现新的确定性故障。

## 性能结论的边界

当前显式选择软件渲染，不等于 Slint 只支持软件渲染。排版、图标、主题和清晰的层级可以先用现有实现完成。

没有同源码、同场景的软件/GPU 渲染对照数据，也没有本次运行时 CPU、内存或滚动帧率的完整测量。不能声称换 GPU 一定更快、更省内存，也不能把界面不好看直接解释成性能妥协。

此前约 41MB 的 Slint 生成 Rust 文件和编译器内存不足属于构建问题，不是应用运行内存的测量结果。评审者如果认为运行性能是主要问题，应提供实际页面、任务量、DPI、操作与测量结果。

## 源码与实际截图入口

- 桌面入口：[hot_main.rs](../../../native_ui/src/hot_main.rs)、[workbench.rs](../../../native_ui/src/workbench.rs)。
- 布局与基础控件：[workbench.slint](../../../native_ui/ui/workbench.slint)、[theme.slint](../../../native_ui/ui/theme.slint)、[workbench_components.slint](../../../native_ui/ui/workbench_components.slint)。
- 业务状态映射：[rendering.rs](../../../native_ui/src/workbench/rendering.rs)、[responses.rs](../../../native_ui/src/workbench/responses.rs)、[task_list.rs](../../../native_ui/src/task_list.rs)。
- 当前生产 Slint 组件的隔离夹具截图：[宽窗口](images/download-first-iterations/workbench-wide.png)、[窄窗口](images/download-first-iterations/workbench-compact.png)、[设置](images/download-first-iterations/settings.png)。任务数与速度是示例数据，不是性能证据。
- [模块图](module-map.md)、[此前评估](README.md)、[改造与验证记录](iterations.md)。HTML 效果稿属于设计方案，不是实际程序截图。

## 给审查者的构建说明

需要 Windows x64、Rust MSVC 工具链和 Visual Studio C++ Build Tools。构建扩展另需 Node.js 与 `pnpm`，准确版本与依赖以源码包内的清单和锁文件为准。

在解压后的项目根目录，可先做桌面代码检查：

```powershell
cargo check --locked -p hls-native-ui --tests
```

需要观察生产组件的夹具窗口时：

```powershell
$env:CARGO_INCREMENTAL = '0'
cargo build --locked --jobs 1 -p hls-native-ui --bin hls-downloader-presenter
& ./.tool-cache/build-cache/cargo-target/debug/hls-downloader-presenter.exe --visual-fixture workbench
```

夹具默认约 20 秒退出，`HLS_V7_PRESENTER_FIXTURE_SECONDS` 可设为 1～600 秒；可增加 `--dark` 观察深色。夹具用于布局观察，不代表完整业务验收。

完整业务运行还需要同版本 Core 以及播放器、合流等外部组件。源码包不附第三方运行库、依赖下载目录、编译缓存或正式安装程序。不要直接运行正式 Core 去读取现有用户任务库。

## 希望审查者给出的结果

请围绕当前源码和上述实际截图，指出具体页面、控件或调用路径的问题，并给出简明的布局/交互修改建议。若建议换框架或改渲染器，请说明现有实现无法满足的具体需求与测量依据；不要仅以“看起来旧”推断技术栈必须重写。
