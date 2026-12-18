# 当前验证状态

> **当前版本状态**：最新已发布正式版为原生 Windows x64 版 [11.0.4](../releases/v11.0.4.md)（发布提交 `fb850ce508c027f2a058a5a571fbe9907f0c0404`）。正式成品身份与同源验收范围以该发布的 `ARTIFACT-MANIFEST.json`、`RELEASE-EVIDENCE.json` 与 [当前验证索引](current-evidence.json) 为准。

Windows 安装包未签名，更新需手动安装；Firefox 正式版永久安装需要 Mozilla 签名。真实电视与实体投屏设备、物理扬声器、在线字幕翻译和物理多显示器切换未计为实机验证；音频输出仅通过虚拟声卡确认。

## 已发布正式版验收索引

- **11.0.4** 的[当前验证索引](current-evidence.json)包含单 EXE 自定义目录覆盖安装、失败回滚、浏览器接管、原生桌面和 30 分钟持续下载。
- **11.0.3** 首次桌面验收在 DASH 暂停字节断言失败后[取消](https://github.com/ciaooo55/hls-downloader/actions/runs/50125579771)，同一候选包[完整复测通过](https://github.com/ciaooo55/hls-downloader/actions/runs/50129883138)。
- **11.0.2** 的历史索引记录了 [11.0.2](../releases/v11.0.2.md) 的同源候选构建、CI、安全扫描、浏览器接管、安装器（含候选 MSI 从 11.0.1 升级与强制回滚）、原生桌面与 30 分钟长稳压测以及正式发布记录。
  - **发布后 Windows 正式包复核**：5 个包的 SHA-256 与 `SHA256SUMS.txt` 一致，MSI 安装成功，Native Messaging 冷启动 59 ms。Chrome 和 Firefox 扩展弹窗冒烟通过；Chrome、Edge 和 Firefox 均通过真实 Native Host 和 Core 完成下载接管；Edge 和 Firefox 媒体识别通过。测试机已清理；本次复核不含正式 MSI 升级或卸载无残留验收。
- **11.0.1**：历史 [11.0.1](../releases/v11.0.1.md) 的同源验收索引见 `current-evidence.json` 的提交历史。
- **11.0.0**：历史 [11.0.0](../releases/v11.0.0.md) 的同源验收索引见 `current-evidence.json` 的提交历史；当时发布后用正式 MSI 做的 Windows 冒烟验收见 [11.0.0 正式 MSI 冒烟验收](v11.0.0-msi-smoke.md)。
- **10.1.0**：历史正式版 [10.1.0](../releases/v10.1.0.md)（提交 `45ac123458d3470bfd393f5bd2857e1b4b159109`）的验收索引保留在 `docs/validation/current-evidence.json` 的提交历史与 `v10.1.0` 发布附件中。
- **10.0.0**：历史正式版 [10.0.0](../releases/v10.0.0.md)（提交 `ab8fc816e26f95814b3e6170210008f9e20a859c`）的验收索引保留在 `docs/validation/current-evidence.json` 的提交历史与 `v10.0.0` 发布附件中。
- **7.0.9 / 7.0.10**：历史 7.0.x 正式版说明保留在 [7.0.9](../releases/v7.0.9.md) 与 [7.0.10](../releases/v7.0.10.md)，逐项规范功能映射见[原生功能映射](native-feature-mapping.md)。

更早版本的发布与验收记录可通过 Git 标签与 `docs/validation/current-evidence.json` 的提交历史查看。
