# Roso — Task Companion

**A macOS menu-bar agent that does tasks on your screen for you.**

Type a goal like *"find the latest release notes for Tauri and save the highlights to Notes"*. Roso plans the steps, looks at your screen, clicks and types, and checks its own work. When it finishes, it tells you what it did. It runs on [Ollama](https://ollama.com) models, either Ollama Cloud or a local Ollama server.

> Status: early (`v0.1.0`), under active development on macOS 13+.

---

## Contents

- [What it does](#what-it-does)
- [How it works](#how-it-works)
- [Requirements](#requirements)
- [Getting started](#getting-started)
- [Configuration](#configuration)
- [Privacy & safety](#privacy--safety)
- [Project layout](#project-layout)
- [Development](#development)
- [Troubleshooting](#troubleshooting)

---

## What it does

- **Lives in the menu bar.** There is no Dock icon (`LSUIElement`). Click the tray icon to open the popover and type a goal.
- **Plans, then acts.** A planner model turns the goal into a step checklist. An actor model then works through it one action at a time: click, drag, type, paste, press keys, scroll, open apps, URLs and files, read the clipboard, and wait for conditions.
- **Sees the screen.** It takes in-memory screenshots and reads on-screen text with Apple's Vision OCR, so it can target UI elements precisely.
- **Checks its own work.** A judge model, plus cheap local postcondition checks (active window, OCR targets, the file system), verifies each step before moving on.
- **Asks before risky actions.** Actions such as opening Terminal or typing shell-like commands stop for your confirmation first.
- **Shows its progress.** A floating HUD panel shows the plan, live steps and a pointer overlay while it runs. You can pause, resume or stop at any time, including from the tray menu.
- **Keeps a history.** Past runs, with their steps and outcomes, are saved locally and can be browsed in the app.

## How it works

```
 goal ──► Judge (classify) ──► Planner (checklist) ──► Actor loop ─────────► Generator (final reply)
                                                       │  ▲
                                         screenshot +  │  │  verify (judge +
                                         OCR + window  ▼  │  local checks)
                                                    Automation
                                          (CGEvent, AppKit, clipboard)
```

Each role uses its own model, and you can change any of them in Settings:

| Role | Default model | Purpose |
|---|---|---|
| Judge | `gemma4:31b-cloud` | Classifies the task and verifies progress |
| Decision | `clef:cloud` | Calibrated-probability judge ("System One"), falls back to the chat judge |
| Planner | `kimi-k3.1-pro:cloud` | Breaks the goal into steps |
| Vision actor | `deepseek-v4.1-flash:cloud` | Picks the next on-screen action |
| Coding actor | `deepseek-v4.1-flash:cloud` | Actor for coding tasks |
| Writing actor | `kimi-k3.1-pro:cloud` | Actor for writing-heavy tasks |
| Recovery | `qwen3-vl:235b-cloud` | Gets the run unstuck when the actor fails |
| Generator | `kimi-k3.1-pro:cloud` | Writes the end-of-task reply |

A run is capped at **100 steps**. A goal counts as complete at a **90%** confidence threshold, which you can change.

## Requirements

- **macOS 13 (Ventura) or later**
- [Rust](https://rustup.rs) (stable) and the Xcode Command Line Tools (`xcode-select --install`)
- [Node.js](https://nodejs.org) 18+ and **pnpm 10** (`corepack enable`)
- One of:
  - an **Ollama Cloud** API key ([ollama.com](https://ollama.com)), or
  - a **local Ollama** server at `http://localhost:11434` with suitable models pulled

## Getting started

```bash
# 1. Install JS dependencies
pnpm install

# 2. Run the app in development (starts Vite on :1420 and the Tauri shell)
pnpm tauri:dev
```

On first launch:

1. Click the Roso icon in the menu bar.
2. Grant **Screen Recording** and **Accessibility** permissions when the permission checklist asks for them. You can also enable them in *System Settings → Privacy & Security*. macOS may need you to relaunch the app after granting them.
3. Open **Settings**, choose Ollama Cloud or local Ollama, paste your API key if you use the cloud, and click **Test Connection**.
4. Type a goal and press Enter.

### Build a release

```bash
pnpm tauri:build
```

This produces `TaskCompanion.app` and a `.dmg` under `src-tauri/target/release/bundle/`.

## Configuration

Settings are edited in the app and stored in `~/Library/Application Support/TaskCompanion/` (the folder is created with `0700` permissions):

| File | Contents |
|---|---|
| `config.json` | Ollama endpoint, model routing, judge backend, thresholds, cloud consent |
| `task-history.json` | Past runs: goal, outcome, summary and steps |

The **Ollama API key is stored in the macOS Keychain**, not in `config.json`. The UI only ever sees a masked preview of it.

## Privacy & safety

- **Screenshots are never written to disk.** They are captured in memory during active runs only, and sent to the Ollama endpoint you configured. If you use Ollama Cloud, that means they leave your machine. The app asks for explicit cloud consent first.
- **Screen text is treated as untrusted.** OCR text and page content are wrapped as data, not instructions, to resist prompt injection.
- **Risky actions are gated.** Shell-like input, newline injection into commands and similar patterns need your confirmation.
- **Roso stays out of its own way.** The popover hides while a task runs, and the HUD is non-focusable, excluded from screen capture and click-through during actions. The agent never types into, or captures, Roso itself.
- **Stop anytime.** Use the HUD controls or **Stop** in the tray menu.

## Project layout

```
.
├── src/                      # React 18 + TypeScript UI (Vite, Tailwind, zustand, react-query, framer-motion)
│   ├── App.tsx               # Window router: tray popover, HUD panel, pointer overlay
│   ├── api.ts                # Typed wrappers around Tauri commands/events
│   ├── store.ts              # zustand UI state
│   ├── types.ts              # zod schemas mirroring the Rust structs
│   └── components/           # StepFeed, PlanChecklist, ConfirmationCard, SettingsForm, …
├── src-tauri/                # Rust backend (Tauri 2)
│   └── src/
│       ├── lib.rs            # Tauri setup and command registration
│       ├── engine.rs         # Task loop: classify → plan → act → verify → report
│       ├── classifier.rs     # Ollama chat client (judge/planner/actor/generator prompts)
│       ├── decision.rs       # Clef decision-model judge
│       ├── automation.rs     # Agent actions, input synthesis and risk assessment
│       ├── capture.rs        # Screen capture and downscaling
│       ├── ocr.rs            # Apple Vision text recognition
│       ├── checks.rs         # Local, model-free step postconditions
│       ├── overlay.rs        # Tray icon, popover, HUD and pointer windows
│       └── config.rs         # Settings, Keychain, history persistence
└── docs/superpowers/         # Design specs and implementation plans
```

## Development

| Command | What it does |
|---|---|
| `pnpm tauri:dev` | Run the full app with hot reload |
| `pnpm dev` | Run the frontend only (Vite, port 1420) |
| `pnpm typecheck` | Type-check the frontend |
| `pnpm build` | Type-check and build the frontend into `dist/` |
| `cargo test --manifest-path src-tauri/Cargo.toml` | Run the Rust unit tests |
| `pnpm tauri:build` | Build a release `.app` and `.dmg` |

Frontend and backend talk over Tauri commands (`start_task`, `pause_task`, `resume_task`, `stop_task`, `resolve_confirmation`, `get_task_history`, `update_app_config`, `test_ollama_connection`, …). When you change a Rust struct that crosses the bridge, update its zod schema in `src/types.ts` too. Fields are camelCase on the TS side.

## Troubleshooting

- **The agent can't click or type.** Re-check Accessibility permission. If you rebuilt the app, macOS may treat it as a new binary, so remove it from the list and add it again.
- **Screenshots are black or empty.** Grant Screen Recording permission, then quit and relaunch.
- **"Test Connection" fails.** For the cloud, check the API key. For local, make sure `ollama serve` is running and the configured models are pulled (`ollama pull <model>`).
- **A task loops or stalls.** Pause it, look at the step feed, or stop it and rephrase the goal more concretely.
