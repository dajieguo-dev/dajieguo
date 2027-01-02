# v0.25.7 真实旧版数据夹具

本目录全部文件由 `v0.25.7` tag（commit `a14143d29ca90a5df669686d20e7844c0d442d678ec75f1f7bbc9f6a2fbfd106`）真实代码生成：

- `config.toml`：标准分节 v1 TOML 配置（`max_steps=37`、`custom_instructions`、`checkpoint_days=23`、`archived_days=45` 等非默认项与本地 mock provider），经 v0.25.7 `ConfigStore` 验证原样读取；
- `sessions/*.jsonl` 与 `.meta.json`：由真实 `djg 0.25.7 run` / `djg 0.25.7 run --resume` 两轮会话落盘（模型为仅监听 `127.0.0.1` 的本地 SSE mock，无任何凭据、不外发任何数据）；
- `schedules.json`：由 v0.25.7 `Scheduler::upsert` 落盘后，以 v0.25.7 `Task` / `RunRecord` serde 类型写入一条 `Running` 中断现场与一条未审阅 `Auto` 高权限规则，字段名全部由类型序列化产生；
- `workbench/state.sqlite3`：由 v0.25.7 `boot_at` 初始化的真实工作台库（复制主文件与 WAL 后执行 `wal_checkpoint(TRUNCATE)` 合并为单文件，`PRAGMA integrity_check` 为 `ok`）；
- 不含任何 `.lock`、日志或凭据；文件 SHA-256 与生成命令见 `provenance.json`。

CI 中由 `crates/djg-plugins/tests/upgrade_from_release.rs` 离线回放迁移与追加校验。

注：本仓库本地曾因清理非代码规划文档重写历史，重写后的对应提交为 `7102010e53a258ea7ac78e4df3439138064a146dc0a84e5a014323b010331a03`；Rust 源码与上述公开上游提交完全一致。
