# AGENTS.md

AI 助手与开发者的操作指南：开发、发布与踩坑记录。架构设计见 `docs/design.md`。

## 1. 项目速览

大结果（Dajieguo）：本地编程 Agent 桌面应用（Rust 2024 workspace，GPUI `gpui-kit =1.2.0`），支持 macOS、Windows、Linux（macOS 独有能力见第 6 节）。

| 目录 | 内容 |
| --- | --- |
| `crates/djg-core` | 纯逻辑引擎：会话、Agent 循环、工具管线、权限、压缩、定时任务规则（无 UI/网络依赖） |
| `crates/djg-plugins` | 默认实现：模型协议、工具、沙箱、存储、配置、调度器 |
| `crates/djg-app` | GPUI 桌面应用，可执行文件 `dajieguo` |
| `crates/djg-cli` | 命令行 `djg` |
| `crates/djg-computer` | 电脑操作协议（`proto`）与主程序客户端（`client`） |
| `crates/djg-computer-helper` | 辅助进程 `dajieguo-computer`（仅 macOS），独立小 App，见第 3 节 |
| `crates/djg-l10n` | 多语言内核：10 种语言、`t!` 宏、系统语言检测、`units`（时间与 Token 单位格式化） |
| `l10n/` | `<语言>.json`（简中原文→译文）、`inbox/`（临时待合并目录）、`plist/`（`.app` 系统弹窗文案） |
| `packaging/` | `macos/`（Info.plist 模板、Sparkle 公钥）、`windows/installer.nsi`、`linux/`（`.desktop`、`install.sh`）、`release-notes/<版本>.html`、许可清单配置 |
| `scripts/` | 版本、编译、打包、图标、l10n、开源检查；分 `macos/`、`linux/`（Docker）、`windows/`（打包与 `ci.sh`） |
| `.github/workflows/` | `ci.yml`（多平台检查与测试）、`windows.yml`（Win 打包与冒烟，可复用）、`release.yml`（推 `v*` tag 或手动发五平台 GitHub Release） |
| `docs/design.md` | 架构、数据布局、电脑操作与分发设计文档 |
| `account/` | 可选账号与同步服务 Worker（自托管模板），含 D1 迁移、DO 同步存储与本地集成测试 |

## 2. 日常开发

依赖：macOS + Xcode CLI 工具（Metal 编译器）、Rust ≥ 1.100；账号服务本地测试需 Node 22.6+ 与 `pnpm`；校验脚本需 `python3`；许可清单需 `cargo install cargo-about --locked`；发 Linux 需 Docker（Desktop/OrbStack）；发 Windows 需 `gh`（`brew install gh && gh auth login`）；Mac 上类型检查 Windows 需 `cargo install cargo-xwin --locked && rustup target add x86_64-pc-windows-msvc`。

```bash
cargo run -p djg-app                 # 桌面应用
cargo run -p djg-cli -- --help       # 命令行
cargo check -p <crate>               # 改完先编译，勿为验证打完整安装包
CARGO_TARGET_DIR=/tmp/djg-target-win cargo xwin check -p djg-app --target x86_64-pc-windows-msvc   # Mac 上检查 cfg(windows)（仅类型检查）
scripts/linux/build.sh --arch x64    # Docker 编译 Linux 版（--test 跑单测，产物 target/linux-<架构>/）
cargo clippy -p <crate>              # 新代码不留警告
rustfmt --edition 2024 <改过的文件>   # 行宽 120（rustfmt.toml），只格改过的文件
cargo test --workspace               # 单元测试（发布脚本会先跑）
scripts/cargo-test.sh --workspace    # 跑测试并自动按上限清理 target/（保留活跃与近期可复用缓存）
python3 -B scripts/smoke-scheduler.py target/debug/dajieguo --seconds 38   # 定时任务冒烟（先 cargo build -p djg-app，约 1.5 分钟）
python3 -B scripts/release_smoke.py [--no-build]   # 发布前四合一冒烟（离线模型、存储清理、无人值守示例、stdio SDK），全程临时目录
cargo run -p djg-plugins --example storage_bench -- --sessions 10000 --files 100000   # 大规模存储扫描基准（默认自清理临时数据）
```

约定：

- **注释、日志用中文，git 提交信息用英文**；`unsafe` 必须带 `// SAFETY:` 说明。一个功能一个提交；远端 `origin`（`https://github.com/dajieguo-dev/dajieguo.git`），分支 `main`。平时只本地提交，用户明确要求才 `git push origin main`；推前确认 `git ls-files` 无 `.env`、`.p8`、`.p12`、私钥。
- **用户可见文字一律走 `::djg_l10n::t!`**（`t!("原文")` → `&'static str`，`t!("共 {} 个", n)` / `t!("共 {n} 个"; n: n)` → `String`）。原文即键，润色会作废已有译文。改后跑 `python3 -B scripts/l10n.py check`（`l10n.py rewrite <文件>` 可批量包裹）；译文放 `l10n/inbox/<语言>-*.json` 再 `l10n.py merge`。缺译回退中文。`l10n/released.json` 已开放全部 10 种语言，`l10n.py check --released`（发布必过）与 `--ratchet`（基线已归零，只许为 0）均要求各语言 0 缺译。`l10n/en.json` 缩进 2 空格（其余 1 空格），直接改时保持原样（`merge` 会重排导致大 diff）；改原文须删 `en.json` 旧键。注释、日志、`expect(...)` 不要包 `t!`（日志写中文，panic 写英文）。
- **落盘格式只增不删**：配置/会话/定时任务 JSON 为 `snake_case`，只能新增字段。
- 耗时与 Token 展示统一走 `djg_l10n::units::{duration_ms, duration_secs, tokens}`（桌面端也可用 `kit::duration_ms` / `kit::tokens`），不另写 `{ms}ms`、`{:.1}K` 等格式；输入框回显与 JSON/CSV 导出保留精确数值。
- **不碰真实数据 `~/.dajieguo`**（含会话与 API Key）；开发测试用 `DAJIEGUO_HOME=/tmp/xxx`（`scripts/cargo-test.sh` 未设时自动用临时目录并在结束后删除）。
- **编译产物清理**：Cargo 1.101 新布局产物在 `target/<profile>/build/<包>/<哈希>/`，旧 `deps/`、`.fingerprint/` 与旧哈希单元目录 Cargo 不会及时回收，容易涨到近百 GB。用 `scripts/cargo-test.sh` 跑测试（结束自动调 `scripts/target_clean.py`，用 `cargo --message-format=json` 精确保护活跃单元及 build-script `out_dir`，另保留最近 `DJG_CLEAN_KEEP_HOURS`（默认 4）小时与每组最新 `keep_variants`（默认 2）个变体，60 分钟内改动为硬保护窗口；旧 `deps` 等遗留默认超 6 小时清除；`incremental` 子预算默认 8 GiB；总量上限 `DJG_TARGET_MAX_GB` 默认 30 GiB、超限时按 LRU 回收到 0.85 低水位）。手动预览/清理：`python3 -B scripts/target_clean.py --dry-run` / 去掉 `--dry-run`；`DJG_SKIP_CLEAN=1` 跳过收尾清理；`python3 -B scripts/test_target_clean.py` 跑清理器自身单测。勿用 `cargo clean` 清共享工作区。
- **禁用 `git stash`**。可能多助手并发改同一工作区：改前重读文件，勿回退他人改动，只提交自己的部分。
- **测试脚本/临时文件用完即删**，放 `/tmp`；除非用户要求，不主动写文档。
- **GitHub Actions 触发约定**：`ci.yml` 监听 `main` 的 `push`/`pull_request` 及手动触发；`release.yml` 监听 `v*` tag 推送及手动触发；`windows.yml` 仅手动触发及被 `release.yml` 通过 `workflow_call` 复用。不要添加 `schedule` 等定时触发器。
- **GitHub Actions 触发后必须定时复查最终结果**：推送 `main`、`v*` tag 或手动触发 `ci.yml` / `release.yml` / `windows.yml` 后，不得在看到 `queued`/`in_progress` 就结束；必须立即设置定时检查任务（用助手自身的定时器/周期任务，勿用 shell `sleep`）跟踪对应 `gh run view <id>`，直到全部 job 结束并核对最终结论；若任意 job 失败，拉取 `gh run view <id> --log-failed` 定位根因。
- **线上核对用匿名请求**（`curl`/`urllib` + 普通 UA），不用带登录态的浏览器会话。
- 不过度抽象，能直写就直写。
- 日志：主程序 `<数据目录>/logs/dajieguo.log`（终端启动兼输出 stderr）；辅助进程 `<数据目录>/computer/helper.log`（超 512 KiB 截断）。

## 3. 电脑操作与授权（高发问题区）

### 3.1 为什么是独立进程

macOS「屏幕录制」「辅助功能」授权**按发起进程记账**。截屏与鼠标操作由无 Dock 图标的独立辅助进程执行（随包放 `大结果.app/Contents/Helpers/`），主程序经 `<数据目录>/computer/helper.sock` 通信（协议见 `docs/design.md` 4.9）。

**不能直接从 `Contents/Helpers` 启动**（0.8.0 bug）：嵌在 `.app` 内的程序，**屏幕录制**会算到最外层 `.app`（「大结果」）头上，而**辅助功能**仍算自己，导致屏幕录制怎么勾都未授权。因此 `ComputerHost` 启动前把包内副本复制到 `~/Library/Application Support/Dajieguo/大结果 Computer.app` 再启动（`crates/djg-computer/src/client.rs` 的 `install_helper`，三处标识文件不一致自动重装）。运行副本须满足：**不在任何 `.app` 内**、**不在隐藏目录内**（`~/.dajieguo` 不行，LaunchServices 找不到）。排查授权归属：`/usr/bin/log show --last 5m --info --debug --predicate 'process == "tccd" AND eventMessage CONTAINS "kTCCServiceScreenCapture"'`（zsh 需写全路径），看 `from Sub:{…}` 是否为 `com.xwzy.dajieguo.computer`；辅助进程也会在 `helper.log` 记录自身位置，嵌在 `.app` 内会打警告。

**必须保持稳定（改动会导致重新授权或找不到辅助程序）：**
- Bundle ID：`com.xwzy.dajieguo.computer`
- 辅助程序 `.app` 名：`scripts/lib/common.sh` 与 `crates/djg-computer/src/proto.rs` 的 `HELPER_APP_NAME`（带 `.app`）必须一致；`Helper-Info.plist` 的 `CFBundleName`/`CFBundleDisplayName` 建议同步。改完须跑完整打包 `.app` 验证。
- 签名：必须与主程序用**同一个 Developer ID**（只接受同团队签名调用方）。

### 3.2 开发模式与安装包模式

- **安装包**：复制到包外后经 `open -g -a` 由 LaunchServices 启动（`DAJIEGUO_COMPUTER_HELPER` 可指到其他 `.app`，原样启动不复制）。设置页「辅助程序」显示副本路径。
- **`cargo run`**：无 `.app`，直接起旁边的 `dajieguo-computer`，授权记在**宿主 App**（终端/编辑器）头上。且 `cargo run -p djg-app` **不会重编辅助程序**，改 `djg-computer-helper` 后须先 `cargo build -p djg-computer-helper`（根目录 `cargo build` 全编）。
- **本机试完整授权**：`scripts/macos/build.sh && scripts/macos/package.sh --app-only --out /tmp/djg-app`（无凭据则 ad-hoc 签名）。**注意**：与正式版同 Bundle ID，共用系统授权记录，且会覆盖 `~/Library/Application Support/Dajieguo/` 副本（正式版下次启动会换回）；加 `HOME=/tmp/xxx DAJIEGUO_HOME=/tmp/yyy` 可隔离副本位置（授权仍共用）。
- 屏幕录制授权后需重启辅助进程生效，主程序在用户回到窗口时自动重启一次（`awaiting_restart`）。

### 3.3 授权拖拽小窗（`crates/djg-computer-helper/src/assist.rs`）

点「授权…」后，`server.rs` 在 `perms::open_settings` 之后调用 `assist::show(permission)`（线程安全，GCD 转主线程），在系统设置窗口旁浮出带 App 图标的小窗供拖入授权列表。

- 图标来源：自身在 `.app` 内即用自己；开发时沿父进程向上找最外层 `.app`。显示系统本地化名（`displayNameAtPath`）。
- 实现：`define_class!` 写 `NSImageView` 子类，`mouseDragged` 调 `beginDraggingSession` 拖 file-url；`mouseDownCanMoveWindow` 须返回 `false`（否则变成挪窗口）。不用 GPUI 原生拖拽是避免嵌套事件循环重入且无法自动验证。
- 摆放：`CGWindowListCopyWindowInfo` 找系统设置主窗口（无需授权），优先下方→上方→压底部；每 0.4s 跟随，用户拖过则不再移回。
- 收起：授权成功、连续 8 次查不到系统设置、点「完成」、或 10 分钟超时。高度按说明文字行数动态计算（10 语言长度差异大）。
- 新增 `AppKit` 类须在 `crates/djg-computer-helper/Cargo.toml` 添加 `objc2-app-kit` / `objc2-foundation` feature。

**界面验证（勿动真实授权、勿发系统输入事件）：**
1. 拷 `dajieguo-computer` 进 `/tmp` 临时 `.app`，用 `Helper-Info.plist` 改 Bundle ID（如 `com.xwzy.dajieguo.assisttest`）和名字，`codesign --sign -`。
2. `open -n -a <临时.app> --env DAJIEGUO_HOME=/tmp/... --stdout ... --stderr ...` 启动（命令行直起的子进程会随命令结束被杀）。
3. 加**临时钩子**直调 `assist::show`，用 `CGWindowListCreateImage` 截**自己的窗口**（免授权）；用完删除钩子和 `/tmp` 文件。
4. 勿在测试中调 `request_permission` / `perms::request`（会弹窗并写入系统授权记录）。真实拖拽仍需人工测一次。

## 4. 发布新版本

> 维护者发布说明。

五个目标：`macos-arm64`、`macos-x64`、`windows-x64`、`linux-x64`、`linux-arm64`。三平台并行（macOS 约 12 min 等公证；Windows 在 GitHub Actions 约 20–30 min；Linux 在 Docker，跨架构模拟较慢）。**放到后台跑并轮询输出**；推送发布提交后可先 `gh workflow run windows.yml --ref main` 预热 Windows 编译。

```bash
scripts/version.sh set 0.8.0         # 唯一版本源：改根 Cargo.toml 并同步 Cargo.lock（也支持 bump patch|minor|major）
# 写好 packaging/release-notes/0.8.0.html（更新窗口与 GitHub Release 说明都会使用）
python3 -B scripts/l10n.py check
git add Cargo.toml Cargo.lock packaging/release-notes/0.8.0.html && git commit -m "Dajieguo 0.8.0"
git push origin main                 # Windows CI 编译的是推上去的提交（推前扫密钥）
# 推送 v<版本> tag 触发 .github/workflows/release.yml 自动构建 5 平台并发布 GitHub Release
git tag v0.8.0 && git push origin v0.8.0
```

GitHub Actions 发版（`.github/workflows/release.yml`）可选 Secrets：
- macOS 签名与公证（齐全且存在 `packaging/release-notes/<版本>.html` 时自动启用 `--sparkle`；缺失则自动降级为 ad-hoc 签名打 `.dmg`）：`APPLE_CERTIFICATE`、`APPLE_CERTIFICATE_PASSWORD`、`APPLE_SIGNING_IDENTITY`（可选），以及公证凭据二选一：`APPLE_API_KEY` + `APPLE_API_ISSUER` + `APPLE_API_KEY_BASE64`，或 `APPLE_ID` + `APPLE_PASSWORD` + `APPLE_TEAM_ID`。
- Sparkle 更新源签名（可选）：`SPARKLE_PRIVATE_KEY`（通过 stdin 传给 `sign_update --ed-key-file -`，不落盘）；配置后 `release.yml` 会同时生成并上传 `appcast-arm64.xml` / `appcast-x64.xml`；各平台 `<target>.json` 由 `scripts/generate-release-feeds.py` 自动生成并上传至 GitHub Release。
- Cloudflare 域名转发与代理：`packaging/release-proxy/`（`dajieguo-releases` Worker）使用 `cd packaging/release-proxy && cf build && cf deploy` 部署，将 `dajieguo.dev/releases/*`、`dajieguo.dev/download/*`（及 `www.`）和 `download.dajieguo.dev/*` 转发到 GitHub Releases（安装包由 Worker 服务端拉取流式回传 `200`/`206`，不 302 跳 GitHub），未发布到 GitHub 的旧版本/元数据自动回退原 `dajieguo-site` 与 R2。
- 推送带预发布后缀的 tag（如 `v0.8.0-rc.1`）会自动标记为 GitHub Pre-release；也可手动触发 `release.yml` 并选择 `draft` / `prerelease`。

各平台构建与打包约定：
- Windows：`scripts/windows/ci.sh`（须为 `origin/main` 最新提交；复用同提交成功运行或触发等待，下载 `windows-x64`）
- Linux：`scripts/linux/build.sh`（首个架构顺带跑单测）+ `scripts/linux/package.sh`（tar.gz、deb）
- macOS：`scripts/macos/build.sh`（`--locked`）+ `scripts/macos/package.sh --sparkle`（双架构并行签名/公证/dmg/zip）

要点：
- **仅接受 `X.Y.Z` 稳定版本号**；拒绝同版本不同内容或版本回退；出问题只能发新版。
- **Apple 凭据仅通过环境变量传递，永不打印值**（检查用 `env | rg '^APPLE_' | sed 's/=.*/=<hidden>/'`）：`APPLE_SIGNING_IDENTITY`（未设取钥匙串首个 Developer ID Application）、`APPLE_CERTIFICATE`/`APPLE_CERTIFICATE_PASSWORD`（CI）；公证按顺序取第一组齐全：`APPLE_NOTARY_PROFILE`，或 `APPLE_API_KEY` + `APPLE_API_ISSUER` + `APPLE_API_KEY_PATH`/`APPLE_API_KEY_BASE64`，或 `APPLE_ID` + `APPLE_PASSWORD` + `APPLE_TEAM_ID`。证书/私钥/API Key 已在 `.gitignore`。
- **Sparkle EdDSA 私钥**在发布机登录钥匙串（账号 `com.xwzy.dajieguo`），公钥在 `packaging/macos/sparkle-public-key.txt`。丢失则无法给老用户推更新，用 `bin/generate_keys --account com.xwzy.dajieguo -x <文件>`（`scripts/macos/sparkle.sh` 下载）备份到密码管理器。
- **最低系统版本**：macOS 主程序 11 / 辅助程序 13（ScreenCaptureKit），在 `scripts/lib/common.sh` 的 `MACOS_MIN_VERSION`/`HELPER_MIN_VERSION` 统一设定，别处勿改；Windows 64 位 Win10+（安装程序检查）；Linux glibc ≥ 2.35，**必须在 `scripts/linux/Dockerfile`（Ubuntu 22.04）编译**。
- **Windows 仅能在 GitHub Actions 编译**（GPUI 需 Windows SDK 的 `fxc.exe`）：`.github/workflows/windows.yml`。排查用 `gh run list --workflow windows.yml`、`gh run view <id> --log-failed`；发布前看一眼 `windows-smoke` 产物截图/日志；测试失败勿用 `continue-on-error` 绕过。**`crates/djg-app/build.rs` 勿再嵌 manifest**（GPUI 已内置，重复报 `CVT1100`），只嵌图标与版本信息。
- **Windows/Linux 无代码签名**：Windows 有 SmartScreen 提示，官网提供指引与 SHA-256；以后加签名须同步改文案。应用内不下载安装更新，靠 `releases/<目标>.json` 提示，须与下载页同步发布。
- **命名**：`PACKAGE_NAME`（`Dajieguo`）保持 ASCII（用于 URL）；`APP_NAME`（`大结果`）和 `大结果 Computer.app` 可中文，系统名由 `scripts/l10n.py plist` 写入 `InfoPlist.strings`。登录启动项按 Bundle ID（`open -g -b`）。0.8.0 从 `Dajieguo.app` 改为 `大结果.app`，自动更新后须确认 `/Applications` 无残留两份。
- **发布后核对**：推 `v*` tag 触发 `release.yml` 后必须设置定时任务跟踪直至五平台构建完成并生成 GitHub Release（`gh release view v<版本>`）；确认发布成功后再用匿名请求抽查 `https://dajieguo.dev/releases/<目标>.json`、`/download/<目标>`（deb 为 `/download/linux-<架构>-deb`）返回 `200`/`206` 且响应不含跳往 GitHub 的 `Location`。

## 5. 官网（dajieguo.dev）

十语言纯静态官网由维护者在独立私有仓库中维护与部署，不包含在本开源仓库内。

## 6. 注意事项清单

- **凭据**（Apple 证书/API Key、Sparkle 私钥、模型 API Key）永不进仓库、日志、提交或聊天。
- **版本号**仅用 `scripts/version.sh` 修改，改完确认 `cargo build --locked` 通过。
- **依赖变更**后重新生成许可清单（发布自动跑 `scripts/licenses.sh`，需 `cargo-about`）。
- **配置分片与账号同步**：`config.toml` 在首次 `update` 时自动拆到 `config/{models,agent,security,app,ui}.toml` 并把旧文件改名为 `config.toml.v1.bak`（以 `config/.version` 为迁移提交标记；内存里 `Config` 仍是单一聚合结构、顶级键与字段名不变；跨分片读写必须持 `config.lock`，热重载拿不到锁跳过本轮不无锁混读）。账号同步为**可选**（不登录全功能可用），代码在 `crates/djg-plugins/src/sync/`，同步开关/游标/`cloud_epoch`/`deferred`/影子快照/可选自托管 `server_url` 存 `<数据目录>/sync/state.json`（0600，不进 `Config`）；权限规则、沙箱模式、MCP 命令/确认、电脑操作、本机路径与窗口状态永不进同步。API Key 默认不同步，密钥同步是独立开关并用 Argon2id + XChaCha20-Poly1305 做端到端加密（口令不存服务端、不可找回；云端密钥包不可绕过原口令覆盖，换口令须先删云端同步数据；删除云端数据后其他设备进入待配对且不自动重传）。账号 Worker 在 `account/`（独立于维护者私有官网仓库）：生产部署时 `wrangler.toml` 的 `database_id` 必须换成真实 D1 ID、`DEV_AUTH_ENABLED` 必须保持 `"0"`，并配置 secret `SESSION_SECRET`（≥32 字符，刷新令牌用 AES-GCM 加密存 D1）；邮箱验证码登录必须另配 `RESEND_API_KEY`（否则服务端关闭邮箱入口、只显示已配置的登录方式），GitHub 登录需 `GITHUB_CLIENT_ID`/`GITHUB_CLIENT_SECRET` 且只接受 GitHub verified 邮箱。`wrangler dev` 联调时用 `--var DEV_AUTH_ENABLED:1` 本地开启测试码回显，客户端用 `DAJIEGUO_ACCOUNT_URL=http://127.0.0.1:端口` 指向本地服务（非回环地址强制 HTTPS）。本地 D1 测试建议用独立 `--persist-to /tmp/...` 目录先 `wrangler d1 migrations apply` 再 `wrangler dev`，改迁移结构时不要复用旧的本地库。真实联调测试用 `DAJIEGUO_ACCOUNT_URL=... cargo test -p djg-plugins --test sync_live`（不设环境变量自动跳过，勿连生产，全程用临时 `DAJIEGUO_HOME`）。
- **图标变更**：改 `assets/icons/icon.svg` 后跑 `scripts/gen-icons.sh`（需 `brew install librsvg`），生成物（`.icns`/`.ico`/png）一起提交；如需同步官网图标，显式传入 `--site-dir <官网目录>`。
- **三平台差异**：电脑操作、后台常驻（`Model::stays_in_background`，Win/Linux 关窗即退出）、登录启动项、Sparkle 自动更新仅 macOS 有。命令沙箱在 macOS 用 Seatbelt，Linux 用 Bubblewrap（`bwrap`，需宿主机可用），Windows 暂无。无沙箱环境下**定时任务不能执行命令**（`permission/mod.rs` 的 `decide_bash`：无人值守且在沙箱外即拒绝）；改动须同步设置页与 `docs/design.md` 4.4 / 4.10（维护者另行同步官网文案）。快捷键绑定写 `secondary-`，文案写 macOS 形式（⌘⇧E），由 `djg_l10n::shortcut` 自动转换（未过 `t!` 需自调）；系统术语（访达/废纸篓等）集中 `kit.rs`。Windows `bash` 工具用 Git Bash（退回 PowerShell），终端标签用 PowerShell。动了 `cfg(windows)` / `cfg(not(target_os = "macos"))` 须三平台检查：`cargo check`、`cargo xwin check`、`scripts/linux/build.sh`。
- **系统弹窗文案与授权说明**在 `l10n/plist/`，打包时由 `scripts/l10n.py plist` 写入 `.app`。
- **并发文件锁**：本机遇到 `Blocking waiting for file lock` 等待即可，勿杀他人进程。
- **命令沙箱**（`crates/djg-plugins/src/sandbox.rs`）：整盘可读 + 敏感目录禁读 + 只写工作区/临时/常用缓存。**勿收紧为读白名单**（会导致 git/cargo/curl 失败）；需保护路径加到 `sensitive_paths`。回归测试：`沙箱内可以读工作区之外但读不到凭据`。
- **原生办公工具与预览**：`office_read`/`office_write`/`office_edit`/`office_convert` 与 `web_search` 只在办公模式 `available()`（用纯 Rust `office_oxide` + `calamine` + `pdf-extract`，不调外部 Office/Python/bash）。二进制写入默认 `overwrite=false`、覆盖前先 `office_read`（核对字节摘要）、无文本恢复点（开「没有恢复点就不写」会拒绝）；本地库不重算公式缓存值，模型汇报合计前须自行核对。应用内预览是 Markdown/表格文本级还原（非像素级原版式），复杂文件提供 `cx.open_with_system` 与「让 AI 修改」。改办公默认目录或 `set_app_mode` 的单测必须先把 `workspace.default_dir` 指到 `/tmp`，**勿在测试中往真实 `~/Documents/大结果` 建目录**。
- **全自动模式语义**：允许的操作自动执行，超权限直接拒绝，全程无需审批（沙箱、禁止规则与定时任务边界仍生效）。改权限逻辑须同步 `PermissionMode::description()`、设置页提示与 `docs/design.md` 4.4（维护者另行同步官网文案）。
- **设计变更**同步更新 `docs/design.md`。
