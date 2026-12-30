<p align="center">
  <img src="assets/icons/png/icon-128.png" width="76" alt="Dajieguo icon">
</p>

<h1 align="center">Dajieguo · 大结果</h1>

<p align="center">
  <strong>Native Rust + GPUI local AI workbench for coding and documents.</strong><br>
  Desktop app and CLI sharing one event-sourced engine — review every diff, undo safely, keep full control.<br>
  <em>“Dajieguo” (大结果) means “Big Result”.</em>
</p>

<p align="center">
  <a href="README.zh-CN.md">简体中文</a> ·
  <a href="https://dajieguo.dev/en/download">Download</a> ·
  <a href="https://dajieguo.dev/updates/">Release Notes</a> ·
  <a href="examples/README.md">Examples</a> ·
  <a href="CONTRIBUTING.md">Contributing</a> ·
  <a href="SECURITY.md">Security</a>
</p>

<p align="center">
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-MIT-blue?style=flat-square" alt="MIT License"></a>
  <a href="https://github.com/dajieguo-dev/dajieguo/actions/workflows/ci.yml"><img src="https://github.com/dajieguo-dev/dajieguo/actions/workflows/ci.yml/badge.svg" alt="CI"></a>
  <img src="https://img.shields.io/badge/Rust_2024-GPUI-orange?style=flat-square" alt="Rust 2024 and GPUI">
  <img src="https://img.shields.io/badge/platform-macOS_%7C_Linux_%7C_Windows-lightgrey?style=flat-square" alt="macOS, Linux, and Windows">
  <img src="https://img.shields.io/badge/privacy-local--first_%C2%B7_no_telemetry-success?style=flat-square" alt="Local-first, no telemetry">
</p>

<p align="center">
  <img src="docs/assets/readme-hero.webp" width="860" alt="Dajieguo workbench illustration: diff review, safe undo, terminal prompt, and native Office and PDF support.">
</p>

---

## Why Dajieguo?

Most AI coding tools force you to choose between a heavy Electron wrapper, a terminal-only CLI, or an opaque cloud service. Dajieguo gives you a fast, inspectable native workbench built in pure Rust.

<table>
  <tr>
    <td width="33%" align="center"><img src="docs/assets/feature-permissions.webp" alt="Review diffs, checkpoints, and rollback"></td>
    <td width="33%" align="center"><img src="docs/assets/feature-office.webp" alt="Pure Rust native Office and PDF engine"></td>
    <td width="33%" align="center"><img src="docs/assets/feature-local.webp" alt="Local-first privacy, multi-model support, and cost ledger"></td>
  </tr>
  <tr>
    <td align="center"><strong>Review &amp; Undo</strong><br><sub>Four permission modes and checkpoints</sub></td>
    <td align="center"><strong>Native Office &amp; PDF</strong><br><sub>Pure Rust, no Office or Python needed</sub></td>
    <td align="center"><strong>Local-First &amp; Multi-Model</strong><br><sub>No telemetry, budget caps, any provider</sub></td>
  </tr>
</table>

- **Native Rust + GPUI Desktop & Shared CLI (`djg`)** — GPU-accelerated desktop app with a file tree, diff reviewer, built-in `alacritty_terminal` terminal, and `wry` WebView browser. The desktop app and headless CLI share the same event-sourced engine, session history, tool permissions, and checkpoints. Zero Electron or Node.js runtime.
- **Review Before Landing, Undo Without Fear** — Four permission modes (`Plan`, `Ask`, `AutoEdit`, `Auto`), file-level checkpoints with pre-write restore forecasts, whole-turn diff review with batch rollback, isolated **Git worktrees**, and **multi-folder workspaces** (link up to 32 directories with dedicated `workspace.md` memory).
- **Prompt Cache Defense & Local SQLite Cost Ledger** — Track requests and enforce atomic budget caps in a local SQLite (`i128`) ledger. Two-stage compaction (zero-cost local micro-compaction before structured summarization) and four tool modes (`Full`, `Code`, `Minimal` 4-tool Pi mode, and `Chat` 0-tool) keep context lean and reduce wasted tool-schema tokens.
- **Pure Rust Native Office & PDF Suite** — Switch to Work mode to read, create, and edit `.docx`, `.xlsx`, and `.pptx` files and read `.pdf` documents natively in Rust—no Microsoft Office, LibreOffice, or Python required.
- **Bring Your Own Model & Hardened MCP** — Native adapters for **OpenAI Chat**, **OpenAI Responses**, **Anthropic**, and **Gemini** protocols (DeepSeek, OpenAI, Anthropic, Gemini, OpenRouter, Ollama, LM Studio, and compatible endpoints). MCP is disabled by default and guarded with SHA-256 startup verification, tool-description hash pinning against rug-pull/poisoning, and threshold-based lazy loading.
- **Local-First, Optional Zero-Knowledge Sync** — 100% functional locally with no account and no telemetry. An optional self-hostable Cloudflare Worker (`account/`) syncs non-sensitive configs across devices; API keys stay local by default and use client-side **Argon2id + XChaCha20-Poly1305** E2EE when enabled. Permission rules, sandbox settings, MCP commands, computer control, and local paths never sync.

---

## Try a Real Edit in 30 Seconds (No API Key Required)

**Desktop** — [Download for macOS, Windows, or Linux](https://dajieguo.dev/en/download), then open **Settings → About → Offline demo**. Send the example request, deny the first edit, retry and allow it once, then restore the file.

**From source (CLI)** — With Rust 1.100+ and a [native build toolchain](CONTRIBUTING.md), run from the repository root:

```sh
cargo run --locked -p djg-cli -- demo
```

The first build downloads dependencies. The demo itself runs completely offline in an isolated temporary directory: a scripted model requests an edit, the real permission engine denies the first attempt and allows the second, and the CLI restores the checkpoint, compares every byte, and cleans up. It never touches your normal workspace or settings.

<p align="center">
  <img src="docs/assets/approval-en.gif" width="760" alt="Web simulation of approving an edit to message.txt: denying leaves the file unchanged, allowing fixes a typo, and Restore brings the original text back.">
</p>
<p align="center">
  <sub><em>Interactive web simulation: deny leaves the file untouched, allow once applies the edit, and Restore rolls back from the checkpoint.</em></sub>
</p>

---

## Quick Start & Common Workflows

Install the CLI locally from this repository:

```sh
cargo install --locked --path crates/djg-cli
```

Common commands:

```sh
# Read-only review of staged Git changes
djg exec review --staged

# Narrow tool permissions for a single run (allowlists never bypass approvals)
djg run --allow-tool read --allow-tool glob --allow-tool grep "Trace the CLI entry point"
djg run --deny-tool bash --confirm-tool edit "Fix the typo in README.md"

# Create an independent multi-folder workspace with its own workspace.md memory
djg workspace create --name shop ../api ../docs

# Inspect default Rust plugins and sanitized host diagnostics (no paths or keys)
djg plugins
djg plugins list
djg doctor
```

| Workflow | How to use it |
| --- | --- |
| **Multi-folder workspaces** | In the sidebar, use **Workspaces → Manage workspaces**, or use `djg workspace`. Link API, frontend, and docs folders for file tree and `@` completion; each workspace keeps its own `workspaces/<project-id>/workspace.md`. |
| **Side-by-side model comparison** | Compare multiple models on the same prompt without polluting your main session, then inspect usage in the cost center. |
| **Isolated Git worktrees** | Run parallel tasks in separate Git worktrees and inspect diffs before merging changes back. |
| **Cost center & budgets** | Set spending caps backed by the local SQLite request ledger and review per-request usage and estimated pricing. |
| **Work mode (Office & PDF)** | Switch to Work mode to edit Word, Excel, and PowerPoint files or read PDFs. Always keep originals of binary documents. |
| **Skills Hub & symlink sync** | Manage reusable skills and symlink-sync them cleanly across AI tools, with on-demand `skill_search` discovery. |
| **Composable Rust plugins** | Open **Settings → Plugin Center** to review and enable Codex, DSH or Pi workflows. Switch installed workflows from the tool menu. Updates take effect next turn. Inspect the default plugin graph with `djg plugins`, or replace/remove named plugins in Rust. See the [plugin development guide (中文)](docs/plugin-development.md) and [community Rust plugins](https://github.com/dajieguo-dev/dajieguo-plugins). |

---

## Platform Support & Security Boundaries

| Capability | macOS (11+) | Linux (glibc ≥ 2.35) | Windows (10+ x64) |
| --- | :---: | :---: | :---: |
| GPUI Desktop (`dajieguo`) & CLI (`djg`) | ✅ | ✅ | ✅ |
| OS Command Sandbox | Seatbelt (`sandbox-exec`) | Bubblewrap (`bwrap`, check `djg doctor`) | None (unattended scheduled `bash` blocked) |
| Pure Rust Office & PDF Suite | ✅ | ✅ | ✅ |
| Native Computer Control | macOS 13+ (`djg-computer-helper`) | — | — |
| App Updates | Sparkle (EdDSA) | In-app release-feed notice | In-app release-feed notice |

**Know the boundaries:**

- **Local storage ≠ local inference.** Sessions and ledgers stay on your machine, but prompts and read context are sent to your chosen model endpoint, and enabled MCP tools receive their arguments. Read the [privacy guide](https://dajieguo.dev/en/privacy).
- **Command isolation depends on the host.** Check sandbox availability with `djg doctor`. Whenever no OS sandbox is available, unattended scheduled tasks refuse to run shell commands.
- **Checkpoints cover supported file edits.** Shell commands, external services, and binary Office documents can produce side effects that checkpoints cannot undo. Work on a disposable branch for experiments and keep originals of binary files.
- **Optional sync stays narrow.** Signing in is never required. Folder paths are sent to the selected model; `workspace.md` notes are sent only when memory is enabled and permitted for that provider.

---

## Architecture (7-Crate Rust Workspace)

| Path | Responsibility |
| --- | --- |
| [`crates/djg-core`](crates/djg-core) | Pure engine: event-sourced sessions, turn/step loop, tool pipeline, compaction, permissions, and scheduling rules (zero UI or network dependencies). |
| [`crates/djg-plugins`](crates/djg-plugins) | Default plugins: 4 LLM protocols, built-in tools, Seatbelt/Bubblewrap sandbox, checkpoints, SQLite workbench & cost ledger, pure-Rust Office suite, and E2EE sync. |
| [`crates/djg-app`](crates/djg-app) | Native GPUI desktop workbench (`dajieguo`). |
| [`crates/djg-cli`](crates/djg-cli) | Headless CLI (`djg`) sharing the same engine and sessions. |
| [`crates/djg-computer`](crates/djg-computer) & [`crates/djg-computer-helper`](crates/djg-computer-helper) | Computer-control protocol/client and standalone signed macOS helper app. |
| [`crates/djg-l10n`](crates/djg-l10n) | 10-language compile-time `t!` macro, locale detection, and unit formatting. |
| [`account/`](account/README.md) | Optional self-hostable Cloudflare Worker + D1 + Durable Objects sync service. |

For deeper module boundaries and event invariants, see [docs/design.md](docs/design.md) (Chinese).

---

## Contributing, Security & License

- **Contribute** — Start with [CONTRIBUTING.md](CONTRIBUTING.md) and explore [examples/README.md](examples/README.md).
- **Community** — Please follow the [Code of Conduct](CODE_OF_CONDUCT.md).
- **Security** — Report sensitive issues privately via [SECURITY.md](SECURITY.md).
- **Changelog** — See [CHANGELOG.md](CHANGELOG.md) for recent changes.
- **License** — [MIT](LICENSE) · [Third-party credits and licenses](NOTICE)
