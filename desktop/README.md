# Shielded Wallet desktop app

The chat wallet bot (`crates/chat-bot`) as an app a person installs: a menu bar
/ tray item that runs the bot in-process, starts at login, and pairs with
Delta Chat Desktop by opening the bot's invite as an `openpgp4fpr:` link, which
Desktop registers a handler for. Paying, requesting and contacts stay in the
mini-app inside Delta Chat; nothing in this app moves money. Design and user
flow: [docs/chat-wallet.md](../docs/chat-wallet.md).

Built with [Tauri 2](https://tauri.app): `src-tauri/` is the Rust side (its own
cargo workspace, so the library crates' CI never builds a web view), `ui/` the
one-page front end (plain HTML, no build step), `package.json` only holds the
Tauri CLI.

## Build

From the repository root, the mini-app first (it is embedded in the app):

```sh
cd web && npm ci && npm run build:xdc && cd ..
cd desktop && npm ci
npm run dev        # runs the app from source, with the web view's devtools
npm run build      # bundles: src-tauri/target/release/bundle/{dmg,macos,…}
```

Linux needs `libwebkit2gtk-4.1-dev libappindicator3-dev librsvg2-dev patchelf`;
Windows needs Perl for the vendored OpenSSL. The first build compiles Delta
Chat core with SQLCipher and OpenSSL from source: several minutes.

## What it does

- On first launch it creates the bot's chatmail account and wallet in the
  app's data directory (`~/Library/Application Support/org.glasscoins.shielded-wallet/`
  on macOS, the platform equivalent elsewhere): `wallet.bin` (the keyfile),
  `wallet.bin.bot.json` (bot state), `dc/` (the Delta Chat account) and
  `glass_coins.toml` (the node, by default the demo node on Mutinynet from
  `config/mutinynet-wallet.toml`).
- The window shows one button, Connect to Delta Chat. It opens the bot's
  invite in Desktop, which asks to start a chat with "<Name>'s wallet"; the
  first contact to join becomes the owner and gets the mini-app. If the link
  does not open (Desktop missing, or a Linux install that did not register
  the scheme), the window shows the invite to paste into Desktop's QR dialog.
- Then it lives in the tray: status, Open Delta Chat, Backup words, Node
  settings, Start at login, Quit. Closing the window hides it.

## Release

`.github/workflows/desktop.yml` builds `.dmg`, `.msi` and `.AppImage`/`.deb`
on a `desktop-v*` tag and attaches them to a draft release. macOS signing and
notarization run when the `APPLE_*` secrets are set; without them the `.dmg`
is unsigned and users open it once with right-click → Open.
