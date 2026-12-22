# Nexum

**English** | [日本語](README.md)

`v1.6` | **MIT License** | Windows / macOS / Linux

## What is Nexum?

Nexum is an open-source (pure MIT licensed) AI agent workbench that lets you manage and operate multiple AI coding agents side by side in a single desktop app.

You can switch between the official CLIs of Claude Code, Codex, Gemini CLI, Antigravity, and OpenCode, as well as Nexum's built-in harness, all from the same screen. Approval requests and questions are gathered in one place, and you can keep working from multiple PCs or your smartphone.

## Key Features

- **Run multiple agents in parallel**
  View and operate several sessions at once in up to four split panes. Separate work branches with Git worktrees, or start a conversation right away with a "No workspace (Scratch)" session that does not need a folder.
- **Manage provider connections in one place**
  Open "Settings → Providers" to check installed CLI versions, sign-in status, and API key setup at a glance. The model picker only lists models from providers you can actually use.
- **Connect your PCs as a group (PC Group)**
  Bring your own PCs together into one group with an invite code or QR code. Open sessions running on another PC from the sidebar and send instructions, approve requests, and review files and diffs right there.
- **Inbox for approvals and questions, plus the Workflow Canvas**
  Approval requests and questions from every agent are collected in the Inbox, sorted by priority, and answerable with a single key. The Workflow Canvas visualizes how your agents and workflows fit together.
- **Secure remote control from your phone or other devices**
  With Tailscale HTTPS and Passkey authentication, you can check progress, answer questions, and receive notifications from your phone's browser (as a PWA you can add to your home screen).
- **More handy features**
  - Usage dashboard for token usage, cost, and plan limits
  - Glossary assist that explains abbreviations and technical terms in agent output (700 built-in terms, plus your own entries)
  - Session handover that reads past conversations from 12 other AI tools so you can continue where you left off
  - Uninterrupted recovery that keeps agents and terminals running while the app updates
  - File viewer, integrated browser, diff viewer, and per-agent resource monitor

## How Nexum Differs from Other Agent Managers

- **Vendor neutral**: Not tied to a single vendor — use multiple official CLIs and the built-in harness from the same screen.
- **Strict separation of flat-rate plans and pay-as-you-go billing**: Official CLI subscription sign-in and pay-as-you-go API keys are kept strictly apart. If a subscription sign-in fails, Nexum never silently falls back to a pay-as-you-go API.
- **Works across PCs and phones**: The PC Group feature for linking your own PCs coexists with the remote PWA for your phone.
- **100% pure MIT license**: All of Nexum's own source code is MIT licensed, so you can use it with confidence, from personal projects to in-house custom forks.

## Supported Platforms

| OS | Packages |
| :--- | :--- |
| **Windows** (x64) | Installer (`.exe`) / Portable (`.zip`) |
| **macOS** (Apple Silicon / Intel) | Disk image (`.dmg`) |
| **Linux** (x64) | `.deb` package / Portable (`.tar.gz`) |

A headless build containing only the resident daemon `nexumd` is also provided for each OS, for servers without a display.

## Installation

1. Open [GitHub Releases](https://github.com/rs0325/nexum/releases) and download the file for your OS from the latest release.
2. Install it for your OS.
   - **Windows**: Run the installer (`.exe`). To use it without installing, extract the portable `.zip`.
   - **macOS**: Open the `.dmg` and drag the app into the Applications folder. If macOS shows an unidentified developer warning on the first launch, allow it via `System Settings → Privacy & Security → Open Anyway` (GUI only, no terminal commands required). Subsequent launches and in-app auto-updates open directly.
   - **Linux**: Install the `.deb` package, or extract the portable `.tar.gz`.
3. To use external agents such as Claude Code or Codex, install each official CLI separately and sign in.

Once installed, the app checks for updates automatically; when a new version is available you can update in one click from the button at the top of the window.

To build from source, see [CONTRIBUTING.md](CONTRIBUTING.md).

## Getting Started

1. **Check your connections**
   Launch the app, click the gear icon at the top right, and open "Settings → Providers" to check the sign-in status of the CLIs you want to use and your API key setup.
2. **Start a conversation**
   Register a project folder, or start right away with a "No workspace (Scratch)" session.
3. **Send instructions and work in parallel**
   Choose a model and a permission mode (Approval required / Auto-approve edits / Auto / Full access / Plan only (read-only)) and send your instructions. Split panes as needed and use worktrees and the Inbox to work in parallel.
4. **Use multiple PCs**
   In "Settings → PC Group", create a group on your first PC and issue an invite code, then enter the invite code on your other PCs to join. After joining, open sessions on other PCs from the section in the sidebar headed by your group name ("Connected PCs" when no name is set).

For setting up remote control from your phone, see the remote access section in [docs/architecture.md](docs/architecture.md).

## Documentation

| Document | Contents |
| :--- | :--- |
| [docs/architecture.md](docs/architecture.md) | Design and architecture (structure, authentication, networking, headless options; Japanese) |
| [docs/forking-guide.md](docs/forking-guide.md) | Forking and custom branding guide (Japanese) |
| [CONTRIBUTING.md](CONTRIBUTING.md) | Contributing, building from source, and verification (Japanese) |
| [CHANGELOG.md](CHANGELOG.md) | Release history (Japanese) |

## License

Nexum's own source code is released under the [MIT License](LICENSE). Licenses and notices for third-party libraries are available in [THIRD_PARTY_NOTICES.html](THIRD_PARTY_NOTICES.html) and in the app under "Settings → About & Licenses".
