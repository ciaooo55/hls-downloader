# 正式发布就绪边界

## 三种状态分开核对

- `config/release/feature-parity.json` 是当前源码的 canonical 功能合同。状态、排除项和版本以受测提交中的实际内容为准。
- 包内 provenance 描述具体交付物。r12 是 `unsigned-prerelease`，自身 `release_ready=false`，不等于 canonical 的状态。
- 验收报告只证明列明的提交、产物哈希、环境和场景。候选构建成功或历史报告不能替代最终提交证据。

`BUILD-PROVENANCE.json` 是不可回写的构建时快照，新生成文件用 `record_scope=build_snapshot` 明确这一点。包内的 `pending` 只描述打包当时尚未执行的验收，`release_ready=false` 表示未通过正式发布门禁；两者都不能直接解释为最终候选验收失败。后续结果由外部交付清单及报告记录，以安装包 SHA256 绑定。不能为了让状态看起来一致而修改已验收包，再把旧验收结果套到新哈希。

正式构建调用脚本检查 canonical completeness、readiness、残留 gap、干净工作树和同提交发布证据；不能只修改元数据或文字绕过。当前范围及排除项见 [验证状态](../validation/v7-verification.md)。

## 冻结与发布

正式发布以最终冻结的 `main` SHA 为单位。后续任何提交都会产生新的待验证 SHA，包括文档提交；旧 SHA 的 CI 不能直接套用。

流水线要求同 SHA 的 CI、安全工作流和手动候选构建成功，再在 GitHub hosted 独立 Windows runner 上产生 candidate 绑定的 browser、performance、browser_media_push、installer 和 rollback 五项证据。构建正式包前复查远端 main 未移动。canonical readiness 表示允许进入这套冻结门禁，不能替代实际门禁结果。

真实 Edge/Firefox、独立 MSI 生命周期环境及发布权限由 hosted 流程核验。真实投屏/TVBox 与付费云字幕质量按既有用户决定排除，并明确记录未执行；Firefox 扩展从 [Mozilla 附加组件网站](https://addons.mozilla.org/zh-CN/firefox/addon/hls_downloader/) 安装，Chrome / Edge 扩展从 [GitHub Releases](https://github.com/ciaooo55/hls-downloader/releases/latest) 单独下载。不能用模拟设备或直接 Core 调用冒充真实链路。详见 [runner 合同](../releases/v7-release-runner.md)。

## 信任与授权

Windows 包按用户要求不签名，手动安装；自动更新的签名和 signer 信任检查保持启用。网络元数据不能增加受信签名者。

正式流程只为同一冻结提交创建或续用可核对的 annotated tag/draft，逐项核对上传字节数和 SHA-256。只有显式授权并启用发布输入才公开发布。文档整理、候选验收或 metadata readiness 均不构成发布授权。

历史源码直接从 Git 读取；不为发布建立额外分支或源码副本。
