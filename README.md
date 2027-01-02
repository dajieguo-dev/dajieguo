<p align="center">
  <img src="assets/icons/png/icon-128.png" width="76" alt="Dajieguo icon">
</p>

<h1 align="center">Dajieguo · 大结果</h1>

<p align="center">
  <strong>Local-first Rust agent runtime and native workbench for long-horizon, unattended task delivery.</strong><br>
  Configure scope, rules, sandbox and budgets once — the agent works inside that framework on its own and hands back results.<br>
  <em>“Dajieguo” (大结果) means “Big Result”.</em>
</p>

<p align="center">
  <a href="README.zh-CN.md">简体中文</a> ·
  <a href="https://dajieguo.dev/en/download">Download</a> ·
  <a href="https://dajieguo.dev/updates/">Release Notes</a> ·
  <a href="docs/design.md#unattended-verification">Design (中文)</a> ·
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
  <img src="docs/assets/readme-hero.webp" width="880" alt="Unattended delivery pipeline: from a task brief through planning, code iteration and automated test verification to deliverables and cost, running overnight under boundary rails.">
</p>

---

## Built for Unattended, Long-Running Delivery

Many coding agents are designed around constant human check-ins, so long tasks stall the moment you step away. Dajieguo flips the workflow: **define the rules before launch, let the agent execute autonomously within them, and judge the outcome by deliverables, evidence and spend.** That is our north-star direction on the [unattended verification design](docs/design.md#unattended-verification) (Chinese): maximizing the share of tasks completed with zero human intervention and verified independently.

<table>
  <tr>
    <td width="33%" align="center"><img src="docs/assets/feature-autonomy.webp" alt="Autonomous loop running for many hours toward a finish goal"></td>
    <td width="33%" align="center"><img src="docs/assets/feature-guardrails.webp" alt="Sandbox perimeter with budget, step limits and tool boundaries blocking an out-of-scope action"></td>
    <td width="33%" align="center"><img src="docs/assets/feature-verification.webp" alt="Deliverables checked by independent verification alongside a cost receipt"></td>
  </tr>
  <tr>
    <td align="center"><strong>Runs Long, Stays Autonomous</strong><br><sub>Iterates for hours without pausing for input</sub></td>
    <td align="center"><strong>Guardrails Set Up Front</strong><br><sub>In-scope runs; out-of-scope is refused instantly</sub></td>
    <td align="center"><strong>Evidence &amp; Spend</strong><br><sub>Deliverables, checks and ledger cost — not self-claims</sub></td>
  </tr>
</table>

- **Auto mode never waits on a person** — `--mode auto` executes permitted operations immediately and refuses out-of-policy actions on the spot: no blocking questions, no simulated user consent, no automatic permission widening. If a compliant alternative exists, the agent takes it; otherwise it stops cleanly with the reason.
- **Bounded for long horizons** — An event-sourced Rust loop with hard runtime limits: `max_steps`, `turn_timeout_secs`, `idle_timeout_secs`, `max_model_requests`, `session_token_budget`, and bounded subagent depth/count (`subagent_max_depth`, `subagent_max_count`) inherited down the task tree. Reusable **Harness Profiles** (`minimal`, `reviewer`, `plan-execute-verify`, or your own JSON profile) bundle driver choice, tool rules and step/concurrency caps, with `--preview-profile` to inspect effective rules before spending a single token; `plan-execute-verify` is a confirmation and step/concurrency preset only and attaches no independent verifier (pair it with host `VerificationSpec` or CLI verification flags, otherwise the verification grade stays unverified).
- **Lean context & local cost ledger** — Two-stage compaction (zero-cost local micro-compaction before structured summarization), a default effective context soft cap to protect prompt-cache TTLs, and four tool modes (`Full`, `Code`, `Minimal` 4-tool Pi mode, `Chat` 0-tool) cut wasted tool-schema tokens. Atomic spending caps live in a local SQLite (`i128`) ledger — over budget means no model request.
- **Isolated workspaces & sandboxes** — Seatbelt on macOS and Bubblewrap on Linux for OS command sandboxing, isolated **Git worktrees**, **multi-folder workspaces** (link up to 32 directories with dedicated `workspace.md` memory), and file-level checkpoints for supported edits to audit and restore afterward. Interactive `plan` / `ask` / `auto_edit` modes remain available if you explicitly choose step-by-step driving.
- **Pure Rust Office & PDF Suite** — Switch to Work mode to read, create, and edit `.docx`, `.xlsx`, and `.pptx` files and read `.pdf` documents natively in Rust — no Microsoft Office, LibreOffice, or Python runtime required.
- **Bring Your Own Model & Hardened MCP** — Native adapters for **OpenAI Chat**, **OpenAI Responses**, **Anthropic**, and **Gemini** protocols (DeepSeek, OpenRouter, Ollama, LM Studio, and compatible endpoints). MCP is disabled by default and guarded with SHA-256 startup verification, tool-description hash pinning against poisoning, and threshold-based lazy loading.
- **Local-First, Optional Zero-Knowledge Sync** — Core features need no account and send no telemetry. An optional self-hostable Cloudflare Worker (`account/`) syncs non-sensitive configs; API keys stay local by default and use client-side **Argon2id + XChaCha20-Poly1305** E2EE when enabled. Permission rules, sandbox settings, MCP commands, computer control, and local paths never sync.

---

## Get started

1. Install and open the [desktop app](https://dajieguo.dev/download). Choose the offline demo to try file edits and recovery without an API key.
2. To work on a real project, connect a model service and select **Test connection**. This sends a short request to the selected model and may incur a small charge.
3. Open a disposable project and start with a small fix. Review the change and run the project's tests before merging.

### Run the offline demo from source

With Rust 1.100+ and a [native build toolchain](CONTRIBUTING.md), run from the repository root:

```sh
cargo run --locked -p djg-cli -- demo --auto
```

The first build downloads dependencies. The demo itself runs offline in a temporary directory with a scripted model and real file operations on a `message.txt` file. In our runs it finishes in a couple of seconds:

1. **Writable workspace** — the file is fixed automatically with zero human questions.
2. **Checkpoint restore** — the original content is restored from the checkpoint and verified byte-for-byte.
3. **Read-only sandbox** — the exact same write is refused by policy and the file stays untouched.

Any human-input request causes the demo to fail, and it never touches your real workspace or settings.

---

## Run Unattended from CLI or Your Own Programs

Install the CLI from this repository:

```sh
cargo install --locked --path crates/djg-cli
```

Common unattended commands:

```sh
# Headless task with explicit mode, sandbox and lean toolset
djg run --mode auto --sandbox workspace-write --tools code \
  "Fix the shipping fee boundary bug and run the tests"

# Preview effective profile & tool rules without starting a model or editing config
djg run --profile plan-execute-verify --preview-profile

# Narrow tools for a run (applies to this run and child agents; deny rules win)
djg run --mode auto --sandbox read-only \
  --allow-tool read --allow-tool glob --allow-tool grep \
  "Trace the CLI entry point"

# Script / CI automation: non-interactive one-shot run with JSON Lines events
djg exec run --mode auto --sandbox workspace-write --json \
  "Update the changelog entry for the next release"

# Read-only staged-change review (plan mode + read-only sandbox)
djg exec review --staged

# JSON-RPC 2.0 client host over stdio (no network port by default; preview)
djg serve --stdio

# Check sandbox availability and sanitized host diagnostics (no paths or keys)
djg doctor
```

| Workflow | How to use it |
| --- | --- |
| **Embeddable Rust SDK & standalone examples** | Embed the agent runtime via `djg-sdk` (minimal default features pull no GPUI, Office or desktop control). Run the offline standalone shipping example with `cargo run --manifest-path examples/unattended-shipping/Cargo.toml`, or copy a pinned-commit Cargo setup from [examples/README.md](examples/README.md). |
| **Multi-folder workspaces** | In the sidebar use **Workspaces → Manage workspaces**, or `djg workspace` from the terminal. Link API, frontend and docs folders with dedicated `workspaces/<project-id>/workspace.md` memory, and start runs with `djg run --workspace ID`. |
| **Isolated Git worktrees** | Run parallel autonomous tasks in separate Git worktrees and merge results back after inspection. |
| **Cost center & budgets** | Set spending caps backed by the local SQLite request ledger and inspect per-request usage and estimated cost. |
| **Work mode (Office & PDF)** | Read, write and edit Word, Excel and PowerPoint files or read PDFs in pure Rust. Always keep originals of binary documents. |
| **Skills Hub & symlink sync** | Manage reusable skills and symlink-sync them cleanly across AI tools, with on-demand `skill_search` discovery. |
| **Composable Rust plugins** | Open **Settings → Plugin Center** to inspect the bundled `evidence`, `no-exec`, `tdd` and `concise` add-ons. Use `djg plugins list` for add-ons and `djg plugins` for the host dependency graph. See the [plugin guide (中文)](docs/plugin-development.md) and [community plugins](https://github.com/dajieguo-dev/dajieguo-plugins). |

> **Status note:** Items marked *preview* above — the Rust SDK, stdio server, Harness Profiles and the run monitor — are post-[v0.24.0](packaging/release-notes/0.24.0.html) development-branch additions. Defaults of existing desktop and CLI runs are unchanged. End-to-end unattended delivery with independent verification is our active engineering focus; see [docs/design.md#unattended-verification](docs/design.md#unattended-verification) (Chinese) and [docs/design.md#runtime-preview](docs/design.md#runtime-preview) (Chinese) for current guarantees and preview limits.

---

## Platform Support & Boundaries

| Capability | macOS (11+) | Linux (glibc ≥ 2.35) | Windows (10+ x64) |
| --- | :---: | :---: | :---: |
| GPUI Desktop (`dajieguo`) & CLI (`djg`) | ✅ | ✅ | ✅ |
| OS Command Sandbox | Seatbelt (`sandbox-exec`) | Bubblewrap (`bwrap`, check `djg doctor`) | None (unattended scheduled `bash` blocked) |
| Pure Rust Office & PDF Suite | ✅ | ✅ | ✅ |
| Scheduled tasks after closing the window | Available when background operation is enabled | Closing the window quits | Closing the window quits |
| Separate Chrome / Edge automation (experimental) | Requires an installed browser | Requires an installed browser | — |
| Native Computer Control | macOS 13+ (`djg-computer-helper`) | — | — |
| App Updates | Sparkle (EdDSA) | In-app release-feed notice | In-app release-feed notice |

**Know the boundaries:**

- **Local storage ≠ local inference.** Sessions and ledgers stay on your machine, but prompts and read context are sent to your chosen model endpoint, and enabled MCP tools receive their arguments. Read the [privacy guide](https://dajieguo.dev/en/privacy).
- **Tool lists ≠ OS isolation.** Allowlists filter tool names, not what a shell command can reach. Combine tool rules with an OS sandbox. Check sandbox availability with `djg doctor`; scheduled shell commands require a working sandbox. Commands are blocked when the sandbox is unavailable, a saved task selects full access, or the command requests escalation.
- **Side effects and recovery.** Checkpoints cover supported file edits. Shell commands, external services and binary Office documents can produce side effects checkpoints cannot undo — isolate long runs in disposable worktrees/branches and keep originals of binary files.
- **Verification is evidence, not magic.** A model reporting success is not a passing test. Independent verification and result-status separation are part of our roadmap and preview tooling; always confirm critical deliverables with your own tests.
- **Optional sync stays narrow.** Signing in is never required. Folder paths are sent to the selected model; `workspace.md` notes are sent only when memory is enabled and permitted for that provider.

---

## Architecture

| Path | Responsibility |
| --- | --- |
| [`crates/djg-protocol`](crates/djg-protocol) | Independently versioned driver and client protocol messages (preview). |
| [`crates/djg-sdk`](crates/djg-sdk) | Embeddable Rust SDK: in-memory sessions, run control, limits and diagnostics (preview). |
| [`crates/djg-core`](crates/djg-core) | Pure engine: event-sourced sessions, turn/step loop, tool pipeline, compaction, permissions, profiles, and scheduling rules (zero UI or network dependencies). |
| [`crates/djg-plugins`](crates/djg-plugins) | Default plugins: 4 LLM protocols, built-in tools, Seatbelt/Bubblewrap sandbox, checkpoints, SQLite workbench & cost ledger, pure-Rust Office suite, and E2EE sync. |
| [`crates/djg-app`](crates/djg-app) | Native GPUI desktop workbench (`dajieguo`). |
| [`crates/djg-cli`](crates/djg-cli) | CLI (`djg`) sharing the same engine: interactive runs, headless `run`/`exec`, `demo --auto`, and `serve` stdio host. |
| [`crates/djg-computer`](crates/djg-computer) & [`crates/djg-computer-helper`](crates/djg-computer-helper) | Computer-control protocol/client and standalone signed macOS helper app. |
| [`crates/djg-l10n`](crates/djg-l10n) | 10-language compile-time `t!` macro, locale detection, and unit formatting. |
| [`account/`](account/README.md) | Optional self-hostable Cloudflare Worker + D1 + Durable Objects sync service. |

For deeper module boundaries and event invariants, see [docs/design.md](docs/design.md) (Chinese).

---

## Contributing, Security & License

- **Contribute** — Start with [CONTRIBUTING.md](CONTRIBUTING.md), explore [examples/README.md](examples/README.md) and check the [unattended verification design](docs/design.md#unattended-verification).
- **Community** — Please follow the [Code of Conduct](CODE_OF_CONDUCT.md).
- **Security** — Report sensitive issues privately via [SECURITY.md](SECURITY.md).
- **Changelog** — See [CHANGELOG.md](CHANGELOG.md) for recent changes.
- **License** — [MIT](LICENSE) · [Third-party credits and licenses](NOTICE)
