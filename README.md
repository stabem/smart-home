# Smart Home Tray

A Windows system-tray widget, in the spirit of the macOS Control Center, that controls a home's Tuya / Smart Life lights (per room, with groups) and LG ThinQ air conditioners. Tauri 2: a Rust backend and a React + TypeScript interface.

![Home](test-results/design/light-home.png)

## Run

Needs Node 22+, stable Rust and, on Windows, the WebView2 runtime (part of Windows 11).

```bash
npm ci
npm run tauri build      # installer in <cargo target dir>/release/bundle/nsis/
npm run tauri dev        # or run from source
```

Install it, then click the tray icon. The first run opens **Configurar**. **Iniciar com o Windows** on that screen starts the installed app at login.

## Setup

- **LG ThinQ**: create a personal access token at <https://connect-pat.lgthinq.com> and put it in a `.env` next to the installed executable or in `%APPDATA%\com.stabem.smart-home-tray` (`LG_PAT=…`, `LG_COUNTRY=BR`). See `.env.example`. After the first **Salvar** the token is kept in the encrypted setup and the file is no longer needed.
- **Smart Life / Tuya**: in **Configurar**, paste your Smart Life *User Code* (app → Eu → Configurações → Conta e segurança → Código de usuário), click **Gerar QR Smart Life**, scan the QR code with the Smart Life app, then **Buscar dispositivos** and **Salvar**. Devices and credentials are stored encrypted on this PC (Windows DPAPI), never in this repository.

Lights are driven over the LAN when reachable (Tuya protocol 3.3/3.4/3.5) and through the Smart Life cloud otherwise.

## Develop

```bash
sh ci/local-ci.sh        # typecheck, lint, vitest, cargo fmt / clippy / test
npx playwright test      # journeys and interaction checks (fixture mode, no devices)
```

Design notes: `docs/DESIGN.md`. Project brief: `docs/PROJECT.md`. Third-party credits: `docs/CREDITS.md`.

## License

MIT — see `LICENSE`.
