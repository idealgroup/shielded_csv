//! Shielded Wallet: the chat wallet bot (`glass-chat-bot`) as a desktop app.
//! A menu bar / tray item runs the bot in-process, starts at login, and pairs
//! with Delta Chat Desktop by opening the bot's invite as an `openpgp4fpr:`
//! link, which Desktop registers a handler for. Paying, requesting and
//! contacts stay in the mini-app inside Delta Chat; nothing here moves money.

use std::path::{Path, PathBuf};
use std::sync::Mutex;

use anyhow::Context as _;
use glass_chat_bot::{BotStatus, Handle, Phase};
use tauri::menu::{CheckMenuItem, Menu, MenuItem, PredefinedMenuItem};
use tauri::tray::TrayIconBuilder;
use tauri::{AppHandle, Emitter, Manager, RunEvent, WindowEvent};
use tauri_plugin_autostart::ManagerExt as _;
use tauri_plugin_opener::OpenerExt as _;
use tokio::sync::watch;

/// Delta Chat Desktop's macOS bundle identifier, to bring it to the front.
const DELTA_CHAT_BUNDLE: &str = "chat.delta.desktop.electron";
const DELTA_CHAT_DOWNLOAD: &str = "https://delta.chat/download";

/// What the app holds for the window and the tray.
struct App {
    data_dir: PathBuf,
    bot: Mutex<Option<Handle>>,
    status: Mutex<watch::Receiver<BotStatus>>,
    tray_status: Mutex<Option<MenuItem<tauri::Wry>>>,
    autostart_item: Mutex<Option<CheckMenuItem<tauri::Wry>>>,
    quitting: Mutex<bool>,
}

impl App {
    fn config_path(&self) -> PathBuf {
        self.data_dir.join("glass_coins.toml")
    }

    fn keyfile(&self) -> PathBuf {
        self.data_dir.join("wallet.bin")
    }

    fn dc_dir(&self) -> PathBuf {
        self.data_dir.join("dc")
    }
}

/// The owner's first name for the bot's display name: "Mossy's wallet".
fn wallet_name() -> String {
    let user = std::env::var("USER")
        .or_else(|_| std::env::var("USERNAME"))
        .unwrap_or_else(|_| "My".to_owned());
    let mut chars = user.chars();
    let name = match chars.next() {
        Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
        None => "My".to_owned(),
    };
    format!("{name}'s wallet")
}

/// Start the bot from the data dir's config; its status flows to the window
/// and the tray.
async fn start_bot(app: AppHandle) -> anyhow::Result<()> {
    let state = app.state::<App>();
    let config_path = state.config_path();
    if !config_path.exists() {
        std::fs::write(&config_path, glass_chat_bot::DEMO_NODE_TOML)
            .with_context(|| format!("writing {}", config_path.display()))?;
    }
    let network = glass_chat_bot::load_network(Some(&config_path))?;
    let handle = glass_chat_bot::start(glass_chat_bot::Config {
        network,
        keyfile: state.keyfile(),
        dc_dir: state.dc_dir(),
        name: wallet_name(),
        chatmail: "dcaccount:https://nine.testrun.org/new".into(),
        owner_invite: None,
        xdc: None,
        mint: 100,
        resend_app: false,
        peers: Vec::new(),
    })
    .await?;
    let mut rx = handle.status();
    *state.status.lock().unwrap() = rx.clone();
    *state.bot.lock().unwrap() = Some(handle);
    // Forward every change to the window and the tray; the first pairing
    // turns on start at login, so the wallet is up before Delta Chat is.
    let forward = app.clone();
    let was_paired = paired(&state.data_dir);
    tauri::async_runtime::spawn(async move {
        let mut autostarted = was_paired;
        loop {
            let status = rx.borrow_and_update().clone();
            let _ = forward.emit("status", &status);
            if let Some(item) = &*forward.state::<App>().tray_status.lock().unwrap() {
                let _ = item.set_text(status_line(&status));
            }
            if status.phase == Phase::Connected && !autostarted {
                autostarted = true;
                if let Err(e) = set_autostart(forward.clone(), true) {
                    eprintln!("app: start at login: {e}");
                }
            }
            if status.phase == Phase::Stopped || rx.changed().await.is_err() {
                break;
            }
        }
    });
    Ok(())
}

fn status_line(s: &BotStatus) -> String {
    match s.phase {
        Phase::Starting => "Starting…".to_owned(),
        Phase::WaitingForOwner => "Waiting for Delta Chat".to_owned(),
        Phase::Connected if !s.node_ok => "Connected · node unreachable".to_owned(),
        Phase::Connected => match s.balance {
            Some(b) => format!("Connected · balance {b}"),
            None => "Connected".to_owned(),
        },
        Phase::Stopped => match &s.last_error {
            Some(e) => format!("Stopped: {e}"),
            None => "Stopped".to_owned(),
        },
    }
}

fn show_window(app: &AppHandle) {
    if let Some(w) = app.get_webview_window("main") {
        let _ = w.show();
        let _ = w.set_focus();
    }
}

async fn stop_bot(app: &AppHandle) {
    let handle = app.state::<App>().bot.lock().unwrap().take();
    if let Some(handle) = handle {
        handle.stop().await;
    }
}

// Commands the window calls.

#[tauri::command]
fn status(app: AppHandle) -> BotStatus {
    app.state::<App>().status.lock().unwrap().borrow().clone()
}

/// Open the bot's invite in Delta Chat Desktop. Returns the invite link for
/// the window's fallback ("paste this into Delta Chat's QR dialog").
#[tauri::command]
fn connect(app: AppHandle) -> Result<String, String> {
    let state = app.state::<App>();
    let (pair, invite) = {
        let bot = state.bot.lock().unwrap();
        let bot = bot.as_ref().ok_or("the wallet is still starting")?;
        (bot.pair_link(), bot.invite_link().to_owned())
    };
    let pair = pair.ok_or("the invite link has an unexpected form")?;
    app.opener()
        .open_url(&pair, None::<&str>)
        .map_err(|e| format!("Delta Chat Desktop did not open ({e}). Install it from {DELTA_CHAT_DOWNLOAD}, or paste the invite into its QR dialog."))?;
    Ok(invite)
}

#[tauri::command]
fn invite_link(app: AppHandle) -> Option<String> {
    let state = app.state::<App>();
    let bot = state.bot.lock().unwrap();
    bot.as_ref().map(|b| b.invite_link().to_owned())
}

/// Bring Delta Chat Desktop to the front.
#[tauri::command]
fn open_delta_chat(app: AppHandle) -> Result<(), String> {
    open_delta_chat_app(&app)
}

fn open_delta_chat_app(app: &AppHandle) -> Result<(), String> {
    #[cfg(target_os = "macos")]
    {
        let _ = app;
        let ok = std::process::Command::new("open")
            .args(["-b", DELTA_CHAT_BUNDLE])
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        return if ok {
            Ok(())
        } else {
            Err(format!(
                "Delta Chat Desktop is not installed. Get it from {DELTA_CHAT_DOWNLOAD}"
            ))
        };
    }
    #[cfg(not(target_os = "macos"))]
    {
        // No portable "launch this app" outside macOS: the invite link fronts
        // Desktop through its URL handler (and is harmless once paired).
        let pair = {
            let state = app.state::<App>();
            let bot = state.bot.lock().unwrap();
            bot.as_ref().and_then(|b| b.pair_link())
        };
        match pair {
            Some(link) => app.opener().open_url(&link, None::<&str>).map_err(|e| {
                format!("Delta Chat Desktop did not open ({e}). Get it from {DELTA_CHAT_DOWNLOAD}")
            }),
            None => Err("the wallet is still starting".to_owned()),
        }
    }
}

/// The 12 backup words, for the owner's eyes.
#[tauri::command]
async fn mnemonic(app: AppHandle) -> Result<String, String> {
    let words = {
        let state = app.state::<App>();
        let bot = state.bot.lock().unwrap();
        let bot = bot.as_ref().ok_or("the wallet is still starting")?;
        bot.mnemonic()
    };
    words
        .await
        .ok_or_else(|| "the wallet has no backup words yet".to_owned())
}

#[tauri::command]
fn autostart_enabled(app: AppHandle) -> bool {
    app.autolaunch().is_enabled().unwrap_or(false)
}

#[tauri::command]
fn set_autostart(app: AppHandle, enabled: bool) -> Result<(), String> {
    let launcher = app.autolaunch();
    let result = if enabled {
        launcher.enable()
    } else {
        launcher.disable()
    };
    result.map_err(|e| e.to_string())?;
    if let Some(item) = &*app.state::<App>().autostart_item.lock().unwrap() {
        let _ = item.set_checked(enabled);
    }
    Ok(())
}

/// The node configuration (`glass_coins.toml`) as text, for Advanced.
#[tauri::command]
fn node_config(app: AppHandle) -> Result<String, String> {
    std::fs::read_to_string(app.state::<App>().config_path()).map_err(|e| e.to_string())
}

/// Replace the node configuration and restart the bot on it.
#[tauri::command]
async fn set_node_config(app: AppHandle, toml: String) -> Result<(), String> {
    let path = app.state::<App>().config_path();
    glass_node_config_check(&toml).map_err(|e| e.to_string())?;
    std::fs::write(&path, toml).map_err(|e| e.to_string())?;
    stop_bot(&app).await;
    start_bot(app).await.map_err(|e| e.to_string())
}

/// Parse a config as the bot would, before writing it.
fn glass_node_config_check(toml: &str) -> anyhow::Result<()> {
    let tmp = std::env::temp_dir().join(format!("shielded-wallet-{}.toml", std::process::id()));
    std::fs::write(&tmp, toml)?;
    let result = glass_chat_bot::load_network(Some(&tmp)).map(|_| ());
    let _ = std::fs::remove_file(&tmp);
    result
}

#[tauri::command]
async fn quit(app: AppHandle) {
    *app.state::<App>().quitting.lock().unwrap() = true;
    stop_bot(&app).await;
    app.exit(0);
}

fn data_dir(app: &AppHandle) -> anyhow::Result<PathBuf> {
    let dir = app.path().app_data_dir()?;
    std::fs::create_dir_all(&dir)?;
    Ok(dir)
}

/// Whether a wallet has an owner already: the bot state beside the keyfile.
fn paired(data_dir: &Path) -> bool {
    std::fs::read(data_dir.join("wallet.bin.bot.json"))
        .ok()
        .and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok())
        .is_some_and(|v| !v["principal"].is_null())
}

pub fn run() {
    tauri::Builder::default()
        .plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| {
            show_window(app);
        }))
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_autostart::init(
            tauri_plugin_autostart::MacosLauncher::LaunchAgent,
            None,
        ))
        .setup(|app| {
            #[cfg(target_os = "macos")]
            app.set_activation_policy(tauri::ActivationPolicy::Accessory);
            let dir = data_dir(app.handle())?;
            let first_run = !paired(&dir);
            let (_tx, rx) = watch::channel(BotStatus::default());
            app.manage(App {
                data_dir: dir,
                bot: Mutex::new(None),
                status: Mutex::new(rx),
                tray_status: Mutex::new(None),
                autostart_item: Mutex::new(None),
                quitting: Mutex::new(false),
            });

            // The tray and its menu.
            let status_item = MenuItem::with_id(app, "status", "Starting…", false, None::<&str>)?;
            let open = MenuItem::with_id(app, "open", "Open Delta Chat", true, None::<&str>)?;
            let setup =
                MenuItem::with_id(app, "setup", "Show Shielded Wallet…", true, None::<&str>)?;
            let backup = MenuItem::with_id(app, "backup", "Backup words…", true, None::<&str>)?;
            let autostart = CheckMenuItem::with_id(
                app,
                "autostart",
                "Start at login",
                true,
                app.autolaunch().is_enabled().unwrap_or(false),
                None::<&str>,
            )?;
            let advanced =
                MenuItem::with_id(app, "advanced", "Node settings…", true, None::<&str>)?;
            let quit_item =
                MenuItem::with_id(app, "quit", "Quit Shielded Wallet", true, None::<&str>)?;
            let menu = Menu::with_items(
                app,
                &[
                    &status_item,
                    &PredefinedMenuItem::separator(app)?,
                    &open,
                    &setup,
                    &backup,
                    &advanced,
                    &PredefinedMenuItem::separator(app)?,
                    &autostart,
                    &PredefinedMenuItem::separator(app)?,
                    &quit_item,
                ],
            )?;
            *app.state::<App>().tray_status.lock().unwrap() = Some(status_item);
            *app.state::<App>().autostart_item.lock().unwrap() = Some(autostart);
            let icon = app
                .default_window_icon()
                .cloned()
                .context("the app has no icon")?;
            TrayIconBuilder::with_id("main")
                .icon(icon)
                .icon_as_template(true)
                .tooltip("Shielded Wallet")
                .menu(&menu)
                .show_menu_on_left_click(true)
                .on_menu_event(|app, event| match event.id().as_ref() {
                    "open" => {
                        if let Err(e) = open_delta_chat_app(app) {
                            let _ = app.emit("notice", e);
                            show_window(app);
                        }
                    }
                    "setup" => show_window(app),
                    "backup" => {
                        let _ = app.emit("show", "backup");
                        show_window(app);
                    }
                    "advanced" => {
                        let _ = app.emit("show", "advanced");
                        show_window(app);
                    }
                    "autostart" => {
                        let enabled = !app.autolaunch().is_enabled().unwrap_or(false);
                        let _ = set_autostart(app.clone(), enabled);
                    }
                    "quit" => {
                        let app = app.clone();
                        tauri::async_runtime::spawn(async move { quit(app).await });
                    }
                    _ => {}
                })
                .build(app)?;

            if first_run {
                show_window(app.handle());
            }
            let handle = app.handle().clone();
            tauri::async_runtime::spawn(async move {
                if let Err(e) = start_bot(handle.clone()).await {
                    let _ = handle.emit(
                        "status",
                        BotStatus {
                            phase: Phase::Stopped,
                            last_error: Some(e.to_string()),
                            ..BotStatus::default()
                        },
                    );
                    show_window(&handle);
                }
            });
            Ok(())
        })
        .on_window_event(|window, event| {
            // Closing the window hides it; the bot keeps running in the tray.
            if let WindowEvent::CloseRequested { api, .. } = event {
                api.prevent_close();
                let _ = window.hide();
            }
        })
        .invoke_handler(tauri::generate_handler![
            status,
            connect,
            invite_link,
            open_delta_chat,
            mnemonic,
            autostart_enabled,
            set_autostart,
            node_config,
            set_node_config,
            quit,
        ])
        .build(tauri::generate_context!())
        .expect("error while building the app")
        .run(|app, event| {
            // With no window open macOS would exit; stay in the tray unless
            // Quit was chosen.
            if let RunEvent::ExitRequested { api, .. } = event
                && !*app.state::<App>().quitting.lock().unwrap()
            {
                api.prevent_exit();
            }
        });
}
