# AGENTS.md — smart-home tray

Read `docs/PROJECT.md` first. The approved journeys in `.graphhelm/journeys/*.journey.yaml` are the
contract for the UI: headings, button names, roles and the `?fixture=` URLs must match exactly.
Never edit or re-approve journey files.

## Architecture (fixed — do not change without the orchestrator)
- Tauri 2: Rust backend + React/TypeScript renderer. Node 22+, npm, stable Rust.
- `src/shared/` — types and the `window.api` contract. `src/shared/types.ts` owns `Room`, `Light`,
  `AirConditioner`, `LightState`, `AcState`, `DeviceCommand`, `SmartHomeApi`.
- `src-tauri/` — Cargo workspace.
  - `src-tauri/src/` — the app: tray icon, frameless popup near the tray (`main.rs`), one command
    per `window.api` method (`backend.rs`). Thin: no device logic here.
  - `src-tauri/crates/core/` — `smart-home-core`, everything that needs no window, testable on any
    platform:
    - `tuya/` — local protocol 3.3/3.4/3.5 (`protocol`), LAN client (`lan`), discovery
      (`discovery`), Smart Life cloud with QR login (`cloud/`), LAN-first light service (`service`).
    - `lg/` — LG ThinQ Connect REST client (PAT, country).
    - `store/` — setup + secrets, encrypted with Windows DPAPI in
      `%APPDATA%\com.stabem.smart-home-tray\setup.dat`; one-time import of the old Electron setup.
    - `home` — the controller behind the commands; `groups`, `house`, `window_fit`, `placement`,
      `autostart`, `envfile`, `model` (the Rust side of `src/shared/types.ts`).
- `src/renderer/` — React UI. Dark, rounded cards, like the reference AC widget (`docs/DESIGN.md`).
- The renderer talks to devices ONLY through `window.api`, built in `src/renderer/tauri-api.ts`
  over `invoke`. Method names there and command names in `backend.rs` change together.
- **Fixture mode**: when the URL has `?fixture=house` or `?fixture=empty`, or when the renderer runs in
  a plain browser (no Tauri), use `src/renderer/fixtures/` fake data and fake API. The Vite dev
  server must serve the renderer on `http://127.0.0.1:5173` so journeys run in a normal browser.
  `SMART_HOME_FIXTURE=house` makes the desktop app load the fixture too (screenshots).

## Rules
- Branch `issue-<N>-<desc>`, one PR per issue, body has `Closes #N`, tests run + results.
- Only touch the paths your issue names. Need more? Say so in the PR, don't spread.
- Secrets: never log, print, commit or put in fixtures the values of `.env` keys, local keys or tokens.
- Windows: no visible console window; any child process hidden.
- CI is local: `sh ci/local-ci.sh` (typecheck, lint, vitest, renderer build, `cargo fmt --check`,
  `cargo clippy -D warnings`, `cargo test`). Must pass before push.
  `SMART_HOME_CARGO_SCOPE="-p smart-home-core"` limits the Rust steps to the GUI-free crate on a
  machine without WebView2. GitHub Actions is disabled on purpose — never add or enable workflows.
- Tests: vitest for renderer units, `cargo test` for Rust. No network in unit tests: sockets, HTTP,
  the scanner and the clock are traits or injected functions — script them.
- `src-tauri/crates/core/tests/data/tuya_vectors.json` is the frozen byte-level reference for the
  Tuya protocol. Do not regenerate it.
- Commit body first line after subject: `Session: <name> · Head: <sha8>` is added by the orchestrator;
  you just write a normal conventional commit ending with
  `Co-Authored-By: Codex <noreply@openai.com>`.
