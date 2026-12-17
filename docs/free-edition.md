# Windows 免费版高级工具指南

HLS Downloader 完全免费开源，无需注册产品账号、开通会员或输入激活码。网站自身的登录态、Cookie、Referer 与自定义请求头通过站点规则或单任务请求上下文在本地安全管理。

## 命令行工具（CLI）

安装版与便携版的 `app/resources/HLSDownloaderCli.exe` 提供完整的无界面命令行入口。首次调用会自动在后台启动同目录的 Rust Core（不弹出主界面窗口），后续调用复用同一个 Core 实例，任务队列、断点状态与全局设置与桌面工作台实时共享。

```powershell
$cli = 'C:\Program Files\HLSDownloader\app\resources\HLSDownloaderCli.exe'
& $cli --help
& $cli --json add 'https://example.com/file.zip' --dir 'D:\下载 文件' --name '文件.zip' --paused
& $cli --json add '.\tasks.json' --paused
& $cli --json list
& $cli show task-1
& $cli resume task-1
& $cli pause task-1
& $cli retry task-1
& $cli queue stop default
& $cli queue start default
& $cli export --format json --output '.\tasks.json'
& $cli import '.\tasks.json'
& $cli remove task-1
```

请将示例路径与任务 ID 替换为实际值。常用行为约定：

- `add URL|FILE` 支持远程链接或本地任务列表文件；`--paused` 原子创建暂停态任务（对导入的 JSON 列表同样生效），不指定时直接交由目标队列调度下载；流媒体任务可通过 `--variant` 指定清晰度变体。
- `remove` 默认仅移除任务记录并保留已下载成品文件；显式传入 `--delete-files` 时才会一并删除本地成品。
- `export` 支持 `json`、`csv`、`urls` 三种格式，目标文件已存在时拒绝覆盖以防误删；`import` 兼容工作台导出的任务列表文件。
- 标准输出仅打印结果（加 `--json` 输出结构化 JSON），诊断信息输出至标准错误。退出码：`0` 成功、`2` 参数错误、`3` 无法连接或启动 Core、`4` 业务拒绝或操作失败、`5` 本地文件读写错误。`add` 返回成功代表任务已被 Core 接收，可通过 `show` 或 `list` 查询完成状态。

包含 Cookie、令牌或预签名 URL 的敏感请求上下文建议通过文件或标准输入传入，避免留在命令行历史中：

```powershell
Get-Content -Raw -Encoding UTF8 '.\request-context.json' | & $cli --json add --context - --paused
```

上下文 JSON 支持 `url`、`headers`、`request_method`、`body_path`、`preferred_variant_id`（上限 1 MiB）。常规任务列表查询默认隐去完整敏感请求头；导出的任务文件包含资源 URL，请妥善保管。

## 浏览器接管与恢复

- **直连加速与流媒体合流**：普通 HTTP/HTTPS 文件链接、HLS（`.m3u8`）、DASH（`.mpd`）以及音视频分离双轨流（如 `.m4s`）由浏览器扩展通过 Native Messaging 直接移交 Rust Core，享受多线程分段加速、动态慢尾段切分、断点续传（含过期签名链接刷新续传）与 FFmpeg 无损 `.mp4` 封装。
- **一次性响应保全**：一次性 `POST` 表单下载与网页生成的 `Blob` / `data:` 导出文件由浏览器完成数据接收后移交桌面端导入，避免重复提交请求；导入或确认取消时始终保留原文件以防数据丢失。
- **灵活控制**：支持确认弹窗与一键“静默快速下载”两种接管方式；按住 `Alt` 点击链接、关闭自动接管开关或命中站点排除规则时，下载将保留在浏览器中正常进行。
