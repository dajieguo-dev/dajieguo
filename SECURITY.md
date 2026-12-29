# Security · 安全反馈

Please email [feedback@dajieguo.dev](mailto:feedback@dajieguo.dev) with **[Security]** in the subject. Keep details out of public issues, pull requests and screenshots. For an ordinary bug, use a bug report instead.

请将安全问题私下发至 [feedback@dajieguo.dev](mailto:feedback@dajieguo.dev)，标题加 **[Security]**。请勿在公开 Issue、PR 或截图中披露细节。普通故障请使用问题模板。

- Include version, OS, affected feature, expected boundary, observed impact and minimal steps using disposable data. Mention the permission mode and sandbox availability where relevant.
- Share only reviewed, sanitized details. The JSON on stdout from `djg doctor` omits paths, service addresses and credentials. Do not attach stderr, `djg config` output, raw logs, session exports, account codes or key files.
- Report the affected build even if you cannot test the latest release. Include a contact for follow-up. Coordinate disclosure timing privately with the maintainer.

请提供版本、系统、受影响的功能、预期边界、实际影响，以及用虚构数据复现的最少步骤。涉及权限时说明模式和沙箱状态。可附人工核对后的 `djg doctor` 标准输出。不要附标准错误、`djg config` 输出、原始日志、导出会话、授权码或密钥文件。即使无法测试最新版，也可报告当前版本并留下联系方式，私下协商披露时间。

See the [privacy guide](https://dajieguo.dev/en/privacy) and [隐私说明](https://dajieguo.dev/privacy) for data flows.
