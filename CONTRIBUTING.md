# Contributing · 参与贡献

English and Chinese are welcome in discussions. Please keep code comments and logs in Chinese, and git commit subjects in English. For sensitive issues, use [private reporting](SECURITY.md).

欢迎中英文讨论。代码注释与日志用中文，git 提交信息用英文。敏感问题请[私下报告](SECURITY.md)。

## Start small · 第一次贡献

| Area / 方向 | A useful first patch / 可独立完成的小改动 | Check / 验证 |
| --- | --- | --- |
| Engine / 引擎 | Add an edge case for turn completion in [turns.rs](crates/djg-core/tests/turns.rs). 补一个结束状态的边界用例。 | `cargo test --locked -p djg-core --test turns` |
| Providers / 模型 | Add a synthetic stream fixture to [provider_replay.rs](crates/djg-plugins/tests/provider_replay.rs). 用虚构数据补流式协议回放。 | `cargo test --locked -p djg-plugins --test provider_replay` |
| Localization / 翻译 | Improve an English string in [l10n/en.json](l10n/en.json) while keeping placeholders intact. 校对译文并保持占位符一致。 | `python3 -B scripts/l10n.py check --released` |
| CLI / 命令行 | Improve a help message and its translation. 改进帮助和对应译文。 | `cargo test --locked -p djg-cli` |

For broad changes describe the user task, constraints and acceptance test first. See [architecture](docs/design.md) for module boundaries and [AGENTS.md](AGENTS.md) for project conventions. Keep one change per commit.

较大功能先在 Issue 说明使用场景、约束和验收方式。模块边界见[设计文档](docs/design.md)，具体约定见 [AGENTS.md](AGENTS.md)。一个功能一个提交。

## Build locally · 本地构建

Use stable Rust ≥ 1.100 with Cargo. CI uses 1.101.0. Python 3 runs repository and localization checks. The optional account Worker needs Node 22.6+ and pnpm. No signing credentials or production services are needed.

使用 Rust 1.100 或更新版，CI 采用 1.101.0。仓库检查与多语言校验使用 Python 3。可选账号服务需要 Node 22.6+ 和 pnpm。本地开发无需签名凭据或生产服务。

- **macOS** · Xcode command line tools, plus the Metal compiler for the GUI. 桌面端还需 Metal 编译器。
- **Linux** · See the [Ubuntu build dependencies](scripts/linux/Dockerfile). With Docker, run `bash scripts/linux/build.sh --arch x64 --test`. ARM64 可改用 `--arch arm64`。
- **Windows** · Use MSVC Build Tools and Windows SDK. The GUI requires `fxc.exe`. Windows 原生编译需要 MSVC 与 Windows SDK。

Run from the project root with a fresh data directory. Keep the same terminal for later tests. Use the CLI demo to avoid account, model and OS permission prompts.

在仓库根目录运行，用同一终端继续测试，勿使用真实数据。离线示例无需账号、模型密钥和系统授权。

```sh
export DAJIEGUO_HOME="$(mktemp -d)"
cargo run --locked -p djg-cli -- demo
cargo test --locked -p djg-core
```

PowerShell

```powershell
$env:DAJIEGUO_HOME = Join-Path ([System.IO.Path]::GetTempPath()) ([guid]::NewGuid().ToString())
cargo run --locked -p djg-cli -- demo
cargo test --locked -p djg-core
```

To try the desktop app use `cargo run --locked -p djg-app`. On macOS build the optional helper separately with `cargo build --locked -p djg-computer-helper`. Do not request real OS permissions in tests. Remove only your own temporary data after exiting.

桌面端用 `cargo run --locked -p djg-app`，macOS 电脑操作辅助程序需单独编译。测试中不要请求真实系统授权。退出后只清理本次创建的临时目录。

## Before a PR · 提交前

- Run relevant tests, `cargo fmt --all -- --check` and `cargo clippy --locked -p djg-cli --all-targets -- -D warnings` (replace the package as needed). Include results and untested platforms in the PR. CI runs automatically on pushes and pull requests to `main`.
- Keep saved formats additive. Wrap user-facing Rust text with `::djg_l10n::t!`, update [English](l10n/en.json), and run `python3 -B scripts/l10n.py check --released`. Only languages listed in [l10n/released.json](l10n/released.json) (`zh-CN`, `en`) are required to pass the gate; the other 8 locales still have incomplete translations and community contributions are welcome via `l10n/inbox/<language>-<topic>.json`. Keep placeholders intact.
- For full checks run `cargo test --workspace --locked` and `python3 -B scripts/check-open-source.py`. The optional Worker has its own [local test instructions](account/README.md).

提交前请运行 `cargo fmt --all -- --check` 检查整体格式（本地可用 `rustfmt --edition 2024 <文件>` 格式化自己修改的文件），并运行对应包的测试和 Clippy，说明未覆盖的平台。落盘字段只增不删。用户可见文案走翻译宏，同步英文并检查占位符。目前仅 [l10n/released.json](l10n/released.json) 中的语言（`zh-CN`、`en`）是 `--released` 门禁必填；其余 8 种语言仍有缺译，欢迎通过 `l10n/inbox/<语言>-<主题>.json` 补齐。CI 会在向 `main` 推送或发起 PR 时自动运行。请遵守[社区准则](CODE_OF_CONDUCT.md)。

## Before publishing · 公开前复核

Use a full, clean clone with Gitleaks 8.24.3 on PATH. Run `python3 -B scripts/check-open-source.py --history`. This checks local refs only. Review screenshots, public contact details and repository settings separately. Synthetic key fixtures in tests are assembled by concatenation to avoid false positives; [.gitleaksignore](.gitleaksignore) is kept only for verified historical exceptions if ever needed.

If you distribute signed builds from a third-party fork, replace `APP_ID`, `HELPER_ID`, and `HOMEPAGE` in [scripts/lib/common.sh](scripts/lib/common.sh), the bundle identifiers under `packaging/macos/`, and [packaging/macos/sparkle-public-key.txt](packaging/macos/sparkle-public-key.txt) with your own values.

在干净的完整仓库执行上述命令，扫描本地全部引用。单独核对截图、联系邮箱与仓库可见性。测试中的虚构密钥样例已通过拼接构造以避免误报，[.gitleaksignore](.gitleaksignore) 仅留作未来确有需要的已核对历史豁免记录。检查脚本不会发布或修改仓库可见性。

第三方 Fork 如需自行签名分发，请先将 [scripts/lib/common.sh](scripts/lib/common.sh) 中的 `APP_ID`、`HELPER_ID`、`HOMEPAGE`，`packaging/macos/` 下的 Bundle ID，以及 [packaging/macos/sparkle-public-key.txt](packaging/macos/sparkle-public-key.txt) 替换为自己的标识与公钥。
