# 当前验证状态

> **当前版本状态**：当前源码已冻结用于原生 Windows x64 版 [11.0.0](../releases/v11.0.0.md) 正式发布（`config/release/feature-parity.json` 中 `release_ready=true`，`audit_state=v11_0_0_release_ready`）；最新已发布正式版为 [10.1.0](../releases/v10.1.0.md)（发布提交 `45ac123458d3470bfd393f5bd2857e1b4b159109`）。正式成品身份与同源验收范围以对应发布的 `ARTIFACT-MANIFEST.json`、`RELEASE-EVIDENCE.json` 与 [当前验证索引](current-evidence.json) 为准。

Windows 安装包未签名，更新需手动安装；Firefox 正式版永久安装需要 Mozilla 签名。真实投屏设备、云字幕质量和物理多显示器切换仍按既有排除边界处理，不计为已实机验证。

## 已发布正式版验收索引

- **10.1.0**：[当前验证索引](current-evidence.json)记录最新已发布正式版 [10.1.0](../releases/v10.1.0.md)（提交 `45ac123458d3470bfd393f5bd2857e1b4b159109`）的同源候选构建、CI、安全扫描、浏览器接管、安装器（含 10.0.0 → 10.1.0 MSI 升级与强制回滚）、原生桌面与 30 分钟长稳压测以及正式发布记录。
- **10.0.0**：历史正式版 [10.0.0](../releases/v10.0.0.md)（提交 `ab8fc816e26f95814b3e6170210008f9e20a859c`）的验收索引保留在 `docs/validation/current-evidence.json` 的提交历史与 `v10.0.0` 发布附件中。
- **7.0.9 / 7.0.10**：历史 7.0.x 正式版说明保留在 [7.0.9](../releases/v7.0.9.md) 与 [7.0.10](../releases/v7.0.10.md)，逐项规范功能映射见[原生功能映射](native-feature-mapping.md)。

更早版本的发布与验收记录可通过 Git 标签与 `docs/validation/current-evidence.json` 的提交历史查看。
