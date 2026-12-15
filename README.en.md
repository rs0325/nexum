# Nexum

**English** | [日本語](README.md)

`v1.5` | **MIT License** | Windows / macOS / Linux

Nexum is a lightweight, fast-starting multi-AI agent orchestration application.
It consists of a single-binary Rust background daemon (**`nexumd`**), a thin **Tauri v2** desktop shell, and a **single React UI** shared between desktop and mobile PWA.

## Architecture Overview

Agent execution, SSH/SFTP, exclusive leasing, and persistent storage are isolated from the GUI process. Clients (the Tauri v2 desktop shell and mobile PWA) connect to a single `nexumd` daemon.

```mermaid
flowchart LR
  subgraph Clients["Client Layer (apps/web: Vite + React)"]
    Desktop["Tauri v2 Shell (nexum-desktop)\nOS WebView + System Tray"]
    Mobile["Mobile / Remote PC (PWA)\nTailscale HTTPS Recommended"]
  end

  subgraph Daemon["nexumd (Rust Background Daemon)"]
    RPC["HTTP / JSON-RPC / WebSocket\n(seq_id sync / Binary PTY)"]
    Auth["Two-Layer Auth & Web Push\n(Loopback / QR + Passkey / VAPID)"]
    Core["Orchestrator / Attention Inbox\n(nexum-core)"]
    Lease["Lease Engine\n(nexum-lease)"]
    Drivers["AgentDriver Layer\n(nexum-drivers / nexum-harness)"]
    Storage["Storage\n(nexum-storage: SQLite / PostgreSQL)"]
  end

  Desktop <-->|"127.0.0.1 Token + WS"| RPC
  Mobile <-->|"HTTPS + __Host- Cookie + WS"| RPC
  RPC --> Auth --> Core
  Core <--> Lease
  Core <--> Drivers
  Core <--> Storage
  Lease <--> Storage
  Drivers --> Remote["SSH / SFTP / Cloud Tunnels\n(nexum-remote / nexum-db-inspector)"]
```

### Workspace Layout (12 Crates + Shared Types + Single Web UI)

| Path | Responsibility |
| :--- | :--- |
| `crates/nexum-contracts` | Single source of truth for RPC, event, lease, harness, and PWA contract types (TS codegen source) |
| `crates/nexum-core` | Session orchestration core, Attention Inbox, config/brand loader, `AgentDriver` / `SessionImporter` traits |
| `crates/nexum-storage` | `sqlx` persistence (SQLite WAL + FTS5 default / PostgreSQL shared ledger mode), migrations `0001`–`0010` and PG `0001` |
| `crates/nexum-drivers` | External agent drivers (4 ACP drivers + Claude Code CLI + Mock), `portable-pty` manager, Git worktree manager |
| `crates/nexum-harness` | Built-in 7-axis customizable harness (`genai` SSE, `rmcp` MCP client, 6 hooks, stage DAG runner) |
| `crates/nexum-lease` | `host + os_user + scope` exclusive lease engine, `lease_epoch` fencing, wait queue, secret-masked audit logs |
| `crates/nexum-remote` | `russh` / `russh-sftp` transport, port forwarding, `ProxyJump` / `ProxyCommand` / GCP IAP / AWS SSM connectors |
| `crates/nexum-db-inspector` | Target workspace DB inspector (SQLite / PostgreSQL / MySQL) and `sqlparser` fail-closed approval-gated DB MCP |
| `crates/nexum-importer` | Local conversation discovery and read-only import for 12 tools (zero-copy read-only WAL MVCC for large SQLite and snapshot fallback) |
| `crates/nexum-extensions` | **Fork Boundary #3**: extension registration point for extra `AgentDriver` / `CloudConnector` / `SessionImporter` (`registry.rs`) |
| `crates/nexumd` | Background daemon (HTTP / JSON-RPC / WS / PWA hosting / QR + Passkey auth / self-contained VAPID Web Push) |
| `crates/nexum-desktop` | Thin Tauri v2 desktop shell (custom integrated titlebar, close-behavior prompt, 2-stage tray residency, `--data-dir` isolated launch, auto daemon launch) |
| `packages/rpc-types` | Auto-generated TypeScript types from `nexum-contracts` (do not edit manually) |
| `apps/web` | Single React + Vite UI shared by desktop and mobile PWA (**Fork Boundary #4**: `src/extensions/`) |

See [docs/architecture.md](docs/architecture.md) for full architectural details (in Japanese).

## Key Features (v1.5)

1. **External Agent Integration, PTY & Git Worktrees**
   - Connects external agents (`codex-acp`, `gemini --acp`, `opencode acp`, `agy --acp`, Claude Code CLI `stream-json`) behind the unified `AgentDriver` contract ([presets/drivers/external-agents.toml](presets/drivers/external-agents.toml)).
   - Enforces 5 standard session permission modes (`approval_required`, `auto_edit`, `auto`, `full_access`, `plan`) consistently across UI, RPC, Claude CLI, ACP drivers, and the built-in harness.
   - Includes session-scoped `portable-pty` + `@xterm/xterm` terminals, Git worktree isolation for parallel agent work, and a high-contrast Diff viewer with `+/-` markers, accent bars, and file change badges.
2. **Built-in 7-Axis Customizable Harness (`nexum-harness`)**
   - In-process Rust harness built on `genai` SSE normalization and `rmcp` MCP client.
   - 7 axes: `[prompt]` composition & Prompt Inspector / `[context]` compaction & scratch offload / `[tools]` native tools & MCP allow/deny / `[policy]` approval rules & budget circuit breaker / `[hooks]` 6 `stdio JSON` lifecycle hooks / `[models]` role-based routing / `[workflow]` stage DAG execution.
3. **Remote SSH/SFTP, Cloud Connectors & Exclusive Lease Engine**
   - Async SSH/SFTP via `russh` / `russh-sftp` supporting standard SSH, Tailscale, `ProxyJump` / `ProxyCommand`, GCP IAP (`gcloud`), AWS SSM (`aws` + `session-manager-plugin`), and Colab Enterprise presets.
   - Exclusive leasing keyed by `host + os_user + scope` with `lease_epoch` fencing, wait queue, disconnect grace period, forced revocation, and audit logging. Switchable from SQLite to PostgreSQL shared ledger mode for multi-machine teams.
4. **Workspace DB Inspector & Approval-Gated Built-in DB MCP**
   - Connects to target workspace databases (PostgreSQL / MySQL / SQLite) and exposes `nexum_db_schema` / `nexum_db_query` MCP tools.
   - Uses `sqlparser` fail-closed static classification to route mutating, DDL, and multi-statement queries through a SHA-256 approval gate in the Attention Inbox.
5. **Attention Inbox & 3 Instant Views**
   - Centralizes tool approvals, clarification questions, lease conflicts, secret inputs, and stage/budget gates in the **Attention Inbox**, prioritized by downstream block count and wait time.
   - Instantly switches between **Workspace Dock** (tabless flat-projection resizable split view up to 4 panes with zero unmounting), **Workflow Canvas** (`@xyflow/react` 4-scope DAG with node open actions, connected-component `Ctrl+drag`, model/uptime badges, and lease state), and **Triage Inbox** (collapsible list pane with pending-count restore button and one-key responses) over a single normalized state store.
6. **Mobile Remote PWA & Self-Contained Web Push**
   - Responsive PWA (`/manifest.webmanifest`, `/sw.js`), recommended over **Tailscale HTTPS (`tailscale serve`)**.
   - Protected by 60-second single-use QR pairing, pure-Rust WebAuthn Passkeys, `__Host-` HttpOnly cookies, and instant device revocation (WS `4401` disconnect).
   - Self-contained ECDSA P-256 **VAPID Web Push** (RFC 8291/8292 with `410 Gone` cleanup) plus optional webhook delivery (Discord / Slack / ntfy).
7. **Zero-Friction Direct Session Handover from Other Tools**
   - Auto-detects conversations from 12 tools (T3 Code, Antigravity, Claude Code, Codex, Gemini CLI, OpenCode, Cursor, GitHub Copilot Chat, Cline, Roo Code, Continue, Aider), reading in-use large SQLite databases (up to 16 GiB) non-destructively via zero-copy read-only WAL MVCC and safe snapshot fallbacks without locking or modifying originals.
   - Guarantees per-source discovery quotas and performs on-demand per-tool discovery when selecting tool chips so older conversations are never crowded out by high-volume logs from other tools.
   - Auto-assigns each conversation to a workspace from its working folder (creating one when unregistered), then continues it with one click or as a multi-select batch so you can keep typing right away, even with zero workspaces.
   - Conversation log folders/files and fallback folders can be picked with native OS dialogs (or a web folder browser in browsers and the remote PWA).
8. **Silent Auto-Update Checks & One-Click Signed Updates**
   - Silently checks for updates 5 seconds after desktop launch, every 4 hours, and on foreground resume without disturbing offline users, surfacing a top-bar "Update to vX.Y" button and mobile navigation indicator when an update is available.
   - Checks, downloads, verifies Ed25519 (Minisign) signatures, gracefully shuts down `nexumd`, installs, and restarts in one click from the desktop UI, with automatic stale-daemon replacement on startup.
   - Update endpoints and public keys are strictly isolated in Fork Boundary #1 (`branding/brand.toml`), paired with deterministic `latest.json` and `.sig` release artifacts.
9. **Per-Agent Resource Monitor (Task Manager)**
   - Tracks real-time CPU/memory usage and descendant process trees per agent session, automatically masks secrets in command-line arguments, and supports safe process termination.
10. **Zero-Downtime Updates with Detached Workers**
    - Agent sessions and local terminals run in the detached `nexum-worker`, so active work keeps running while `nexumd` is switched during an update.
    - The update dialog shows how many agents and terminals will keep running, and terminal screens are restored automatically after reconnecting.
11. **Acronym & Term Assist (700-Term Built-in Glossary, 4-Scope Hierarchy & Zero-Token Resolution)**
    - Resolves acronyms in agent output at zero token cost from the 700-term built-in (Japanese/English) glossary, 4-scope (`global` / `project` / `workspace` / `session`) custom glossaries with drag-selection registration and cross-scope import, and in-conversation definitions, displayed in a viewport-clamped popover that avoids clipping at screen edges.
    - Unknown meanings are researched by an optional dedicated agent only on explicit click, sending a minimal excerpt and caching the result (only the selected auth layer is used; no automatic fallback to metered APIs).
12. **T3-Style Left Sidebar, Logical Projects, Scratch Sessions, Right Inspector & In-App File Viewer / Integrated Browser**
    - Features a single-row 40px custom titlebar and a redesigned left sidebar with top session search, cross-workspace logical projects, workspace-free (Scratch) session creation backed by an isolated scratch workspace, and active/completed tabs.
    - Splits the collapsible right inspector pane into **Shared** (Open Views) and **This Session** (Worktrees, session-scoped Terminals, session-scoped Subagents/Tasks), with smooth collapsible animations across the Sidebar, Right Pane, Chat thought/tool/work-progress cards, and Inbox list pane.
    - Adds an in-app file viewer (breadcrumbs, external editor split dropdown `Ctrl+O`, line numbers/preview toggle, lazy-loaded Prism syntax highlighting, right file tree), integrated browser (rendered in a native child WebView on desktop), URL/file context menus, and desktop native `DragDrop` attachment staging.
    - File viewers and browsers are kept as multiple "open views" that can be minimized, restored in one click from the right pane, and switched from an in-view sidebar. The left sidebar highlights the active and split-open sessions in sync with the Dock pane layout.
13. **GitHub-Style Rich Previews, Enhanced Prompt Composer & Unified Settings Modal**
    - On-screen errors pass through a shared sanitizer and show only translated messages, never internal codes, paths, or diagnostics.
    - Renders GFM Markdown, lazy-loaded Mermaid diagrams, CSV tables, and sandboxed HTML+CSS previews, alongside default-collapsed work-progress summaries, context usage `%` + SVG mini-gauge, and model + reasoning level badges across 5 UI surfaces.
    - Supports live Markdown auto-formatting ⇔ Raw prompt switching, attachment staging, `@` file search, `$` skill completion, `/` slash commands, standalone modals (Usage/Limits with used `%` donut gauges prioritizing official CLI local telemetry and falling back to editable per-provider 5h/weekly reference limits without mixing context window usage, GitHub, Harness Settings with refined vertical navigation separating group headings from active tabs, and vertical-tab Remote Tools), and a 10-category vertical-tab unified settings modal (including a 24-action keyboard shortcut recorder with configurable `composer.submit` and `canvas.dragConnected`, background/Canvas dot options, crisp-text prompt & agent card opacity sliders `0%–100%`, Web Audio sounds, close behavior, and App Info).

## Two-Layer Authentication Policy

- **Built-in Harness (`AuthLayer::ApiKeyOrIam`)**: Connects directly using OS keyring API keys or cloud IAM credentials.
- **Subscription CLI (`AuthLayer::PlanCli`)**: Strictly isolated to official CLI authentication.
- **No Silent Fallback**: When subscription CLI authentication fails, Nexum never silently falls back to metered API billing.

## Installation (Windows / macOS / Linux)

### 1. Prebuilt Releases

Download platform archives from GitHub Releases:

| OS | Desktop Bundle (Tauri v2 + `nexumd`) | Headless Daemon |
| :--- | :--- | :--- |
| **Windows (x64)** | MSI / NSIS installer | `nexumd.exe` standalone binary |
| **macOS (Apple Silicon / Intel)** | DMG / `.app` bundle | `nexumd` standalone binary |
| **Linux (x64)** | AppImage / `.deb` | `nexumd` standalone binary |

Release archives bundle `THIRD_PARTY_NOTICES.html` with full third-party dependency licenses and notices.

### 2. Build from Source

#### Prerequisites

- **Rust** (stable toolchain with `rustfmt` and `clippy`)
- **Node.js** (24+ recommended)
- **pnpm** (can be enabled via `corepack enable`)
- **OS-specific system dependencies**:
  - **Windows**: Visual Studio Build Tools (MSVC) and WebView2 Runtime
  - **macOS**: Xcode Command Line Tools (`xcode-select --install`)
  - **Linux (Debian / Ubuntu)**:
    ```bash
    sudo apt-get update
    sudo apt-get install -y \
      build-essential pkg-config libssl-dev \
      libwebkit2gtk-4.1-dev libayatana-appindicator3-dev \
      librsvg2-dev libgtk-3-dev patchelf
    ```

#### Build Commands

```bash
# Build the Web frontend
pnpm install --frozen-lockfile
pnpm --dir apps/web build

# Build daemon and desktop shell (Release)
cargo build --release -p nexumd -p nexum-desktop
```

## Quick Start

### Desktop Launch

Launching `nexum-desktop` automatically starts the sibling `nexumd` binary in the background with a custom integrated titlebar. Closing the window prompts you to choose and persist the close behavior (hide to tray, quit UI only while keeping `nexumd` running, or quit everything). When hidden to tray, it enters Stage 1 (instant resume) and transitions to Stage 2 (WebView released while keeping `nexumd` resident) after the idle timeout or via the tray menu. Passing `--data-dir <path>` (or `NEXUM_DATA_DIR`) launches an isolated instance with its own database, settings, and WebView profile.

Note: In `v1.5`, headless/CLI operation uses the `nexumd` binary directly (`cli_name = "nexum"` is declared in `branding/brand.toml`).

### Headless Daemon (`nexumd`)

```bash
nexumd \
  --host 127.0.0.1 \
  --port 47820 \
  --data-dir /path/to/nexum-data \
  --web-dist-dir apps/web/dist
```

CLI options:

| Option | Description |
| :--- | :--- |
| `--host <addr>` | Listen address (default: `127.0.0.1`) |
| `--port <u16>` | Listen port (default: `47820`) |
| `--data-dir <path>` | Directory for SQLite DB, auth tokens, and local state |
| `--web-dist-dir <path>` | Static directory serving the Web UI / PWA (e.g., `apps/web/dist`) |
| `--remote-origin <url>` | Allowed HTTPS origin(s) for remote access (comma-separated) |
| `-h`, `--help` | Show usage help |

Key HTTP endpoints:

- `GET /health`: Health check
- `POST /api/rpc`: JSON-RPC 2.0 endpoint
- `GET /ws`, `GET /ws/pty/{pty_id}`: Event stream / binary PTY stream
- `GET /manifest.webmanifest`, `GET /sw.js`: PWA manifest / Service Worker
- `GET /notices`, `GET /third-party-notices.html`: Third-party license notices (also viewable under **App Info** in the Web UI settings modal)

### Mobile Remote Access (Tailscale HTTPS Recommended)

1. Expose local `nexumd` over HTTPS using `tailscale serve`.
2. Start `nexumd` with `--remote-origin https://<your-host>.<tailnet>.ts.net` and `--web-dist-dir apps/web/dist`.
3. Open Remote Settings in the desktop UI to display the 60-second single-use QR code, scan it on your phone, and register a WebAuthn Passkey.
4. Add the page to your Home Screen (iOS Safari / Android Chrome) to enable PWA installation and VAPID Web Push notifications.

## Forking & Custom Branding

Nexum isolates frequently customized extension points to **4 fork boundaries**, keeping upstream rebases conflict-free:

1. `branding/` (`brand.toml`, `theme.css`)
2. `presets/` (harnesses, providers, external agents, cloud connector templates)
3. `crates/nexum-extensions/src/registry.rs` (custom `AgentDriver` / `CloudConnector` / `SessionImporter`)
4. `apps/web/src/extensions/` (custom Dock panels / Canvas nodes)

See [docs/forking-guide.md](docs/forking-guide.md) for step-by-step instructions and upstream sync workflows (in Japanese).

## Development & Verification Commands

```bash
# Verify SimVer consistency
node scripts/check-simver.mjs

# Export shared contract types and check zero diff
cargo run -p nexum-contracts --bin export-types
git diff --exit-code packages/rpc-types

# Rust formatting, linting, tests, and license audit
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
cargo deny check licenses

# Generate / verify third-party notices HTML
node scripts/generate-third-party-notices.mjs --check

# Web typecheck, tests, build, and initial bundle budget check
pnpm --dir apps/web typecheck
pnpm --dir apps/web test
pnpm --dir apps/web build
node apps/web/scripts/check-bundle-size.mjs

# Fork boundary smoke test
node scripts/test-fork-smoke.mjs
```

See [docs/benchmarks/m0-startup.md](docs/benchmarks/m0-startup.md) for startup latency and memory benchmark baselines.

## License & Documentation

- This repository's own source code is **100% pure MIT License** ([LICENSE](LICENSE)).
- Full third-party dependency license texts and notices are available in `THIRD_PARTY_NOTICES.html`, at `nexumd` `/notices` (`/third-party-notices.html`), and under **App Info / Third-Party Licenses** in the Web UI settings modal.
- [CHANGELOG.md](CHANGELOG.md): Release history (`0.1`–`1.5`)
- [CONTRIBUTING.md](CONTRIBUTING.md): Contributor setup, conventions, and verification workflow
- [docs/forking-guide.md](docs/forking-guide.md): Customizing the 4 fork boundaries
- [docs/architecture.md](docs/architecture.md): Architecture design specification
