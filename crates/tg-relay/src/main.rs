//! `glass-tg-relay`: the Telegram wallet's relay bot (docs/telegram-wallet.md).
//!
//! An HTTP service for the Mini App, every call signed by Telegram
//! (`X-Telegram-Init-Data`):
//!
//! - `POST /relay {to, payload}`: a sealed message into `to`'s mailbox, and a
//!   notification to them (at most one every two minutes);
//! - `GET /inbox`: the caller's mailbox; `POST /ack {ids}`: drop handled ones;
//! - `POST /pick`: Telegram's contact picker, sent to the caller's chat with
//!   the bot. The person picked goes into the caller's mailbox as
//!   `{ picked: { id, name } }`;
//! - `POST /invite`: an open invite link from the caller (`t.me/<bot>?start=`
//!   a signed code, good for a week). Whoever starts the bot with it gets the
//!   caller in their mailbox the same way.
//!
//! And a bot on Telegram's long poll: `/start` answers with the Open wallet
//! button. The bot's token is read from a file or `TG_BOT_TOKEN` and is never
//! logged (request errors are logged without their URL, which holds it).

use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use axum::extract::State;
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use clap::Parser;
use glass_tg_relay::{
    Caller, INVITE_LIFETIME, Store, invite_button_url, make_invite, notice, parse_addr,
    read_invite, verify_init_data,
};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::Mutex;
use tower_http::cors::{AllowOrigin, CorsLayer};

/// How old a Mini App's initData may be: it is signed when the app opens.
const INIT_DATA_MAX_AGE: u64 = 7 * 24 * 3600;
/// The same notice to the same person from the same sender at most this
/// often (a payment and its heads-up are different notices).
const NOTIFY_EVERY: Duration = Duration::from_secs(30);

#[derive(Parser)]
#[command(about = "The Telegram wallet's relay bot")]
struct Args {
    /// A file holding the bot's token from BotFather (else TG_BOT_TOKEN).
    #[arg(long)]
    token_file: Option<PathBuf>,
    /// The Mini App's HTTPS URL, opened by the bot's buttons.
    #[arg(long)]
    app_url: String,
    /// Where the Mini App's calls are served.
    #[arg(long, default_value = "127.0.0.1:8150")]
    listen: SocketAddr,
    /// The mailboxes' file.
    #[arg(long, default_value = "tg-relay.json")]
    data: PathBuf,
    /// The origin allowed to call (the Mini App's); any when unset.
    #[arg(long)]
    allow_origin: Option<String>,
    /// Telegram's Bot API (a test server or a fake one for development).
    #[arg(long, default_value = "https://api.telegram.org")]
    api: String,
}

struct Relay {
    token: String,
    api: String,
    app_url: String,
    http: reqwest::Client,
    store: Mutex<Store>,
    notified: Mutex<HashMap<(i64, String), Instant>>,
    bot_link: Mutex<String>,
    /// Whom each account last picked in the contact picker, by id: their
    /// name and username, for the invite button should the bot not reach
    /// them. In memory only; after a restart the button shares instead.
    picked: Mutex<HashMap<i64, (String, String)>>,
    /// The one-time public key each account's wallet gave with its last
    /// Add contact (`/pick`), for the hello the pick itself sends: the
    /// wallet need not be opened again. In memory; used once.
    pick_keys: Mutex<HashMap<i64, String>>,
}

type Shared = Arc<Relay>;

impl Relay {
    /// One Bot API call; its `result`.
    async fn bot(&self, method: &str, body: Value) -> Result<Value> {
        let url = format!("{}/bot{}/{method}", self.api, self.token);
        let res = self
            .http
            .post(url)
            .header(header::CONTENT_TYPE, "application/json")
            .body(body.to_string())
            .send()
            .await
            .map_err(|e| anyhow::anyhow!("{method}: {}", e.without_url()))?;
        let answer: Value = res
            .json_text()
            .await
            .with_context(|| format!("{method}: reply"))?;
        if answer["ok"].as_bool() != Some(true) {
            bail!(
                "{method}: {}",
                answer["description"].as_str().unwrap_or("refused")
            );
        }
        Ok(answer["result"].clone())
    }

    fn open_button(&self) -> Value {
        json!({ "inline_keyboard": [[{ "text": "Open wallet", "web_app": { "url": self.app_url } }]] })
    }

    /// Tell `to` something arrived, unless they were told a moment ago.
    /// Telegram refuses a bot that `to` never started.
    async fn notify(&self, to: i64, text: String) -> Result<()> {
        {
            let mut notified = self.notified.lock().await;
            notified.retain(|_, at| at.elapsed() < NOTIFY_EVERY);
            if notified.contains_key(&(to, text.clone())) {
                return Ok(());
            }
            notified.insert((to, text.clone()), Instant::now());
        }
        self.bot(
            "sendMessage",
            json!({ "chat_id": to, "text": text, "reply_markup": self.open_button() }),
        )
        .await?;
        Ok(())
    }

    /// Tell `to` what `from` sent; whether they could be told. For a hello
    /// to someone who never started the bot (who cannot be told), `from`
    /// gets a button that types an invite (theirs, so whoever starts the
    /// bot with it has them as a contact) into the chat with them, or
    /// shares it when no username is known.
    async fn announce(&self, from: &Caller, to: i64, text: String, hello: bool) -> bool {
        let Err(e) = self.notify(to, text).await else {
            return true;
        };
        eprintln!("tg-relay: notifying a recipient: {e}");
        if hello {
            let (name, username) = self
                .picked
                .lock()
                .await
                .get(&to)
                .cloned()
                .unwrap_or_default();
            let now = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or_default();
            let link = format!(
                "{}?start={}",
                self.bot_link.lock().await,
                make_invite(&self.token, from.id, now + INVITE_LIFETIME)
            );
            let who = if name.is_empty() {
                "They have".to_owned()
            } else {
                format!("{name} has")
            };
            let text = format!(
                "{who} not opened the wallet bot yet, so it cannot tell them. Send them an invite: once they start the bot and create their wallet, you are in their contacts."
            );
            let label = if name.is_empty() {
                "Send an invite".to_owned()
            } else {
                format!("Invite {name}")
            };
            let url = invite_button_url(Some(username.as_str()), &link);
            let _ = self
                .bot(
                    "sendMessage",
                    json!({ "chat_id": from.id, "text": text, "reply_markup": { "inline_keyboard": [[{ "text": label, "url": url }]] } }),
                )
                .await;
        }
        false
    }

    async fn on_update(&self, update: &Value) -> Result<()> {
        let message = &update["message"];
        let Some(chat) = message["chat"]["id"].as_i64() else {
            return Ok(());
        };
        if message["chat"]["type"].as_str() != Some("private") {
            return Ok(());
        }
        if let Some(shared) = message["users_shared"]["users"].as_array() {
            for user in shared {
                let Some(id) = user["user_id"].as_i64() else {
                    continue;
                };
                let name = [user["first_name"].as_str(), user["last_name"].as_str()]
                    .into_iter()
                    .flatten()
                    .collect::<Vec<_>>()
                    .join(" ");
                let username = user["username"].as_str().unwrap_or_default().to_owned();
                {
                    let mut picked = self.picked.lock().await;
                    if picked.len() > 10_000 {
                        picked.clear();
                    }
                    picked.insert(id, (name.clone(), username));
                }
                // The hello goes now, under the one-time key the wallet gave
                // with the pick; the wallet hears the pick with that key
                // and keeps the pairing. With none (the bot restarted, or an
                // old wallet), the wallet sends the hello when next opened.
                let eph = self.pick_keys.lock().await.remove(&chat);
                let mut picked = json!({ "id": format!("tg:{id}"), "name": name });
                if let Some(eph) = &eph {
                    picked["eph"] = json!(eph);
                }
                self.store.lock().await.push(
                    chat,
                    "bot".into(),
                    String::new(),
                    json!({ "picked": picked }),
                )?;
                let them = if name.is_empty() {
                    "them".to_owned()
                } else {
                    name.clone()
                };
                let Some(eph) = eph else {
                    self.bot(
                        "sendMessage",
                        json!({ "chat_id": chat, "text": format!("Adding {them} to your wallet. Open it to finish."), "reply_markup": self.open_button() }),
                    )
                    .await?;
                    continue;
                };
                let from = Caller {
                    id: chat,
                    name: sender_name(message),
                };
                self.store.lock().await.push(
                    id,
                    from.addr(),
                    from.name.clone(),
                    json!({ "kind": "hello", "eph": eph }),
                )?;
                let text = notice("hello", &from.name).unwrap_or_default();
                if self.announce(&from, id, text, true).await {
                    self.bot(
                        "sendMessage",
                        json!({ "chat_id": chat, "text": format!("Asked {them} to add you back. You are contacts as soon as their wallet answers: nothing more to do.") }),
                    )
                    .await?;
                }
            }
            return Ok(());
        }
        if let Some(start) = message["text"]
            .as_str()
            .and_then(|t| t.strip_prefix("/start"))
        {
            let code = start.trim();
            let text = if code.is_empty() {
                "Your Shielded Wallet, for test coins only. Open it below.".to_owned()
            } else {
                self.take_invite(chat, code).await?
            };
            self.bot(
                "sendMessage",
                json!({ "chat_id": chat, "text": text, "reply_markup": self.open_button() }),
            )
            .await?;
        }
        Ok(())
    }

    /// Someone started the bot from an invite link: the inviter goes into
    /// their mailbox as a contact to pair with, as one picked in the
    /// contact picker does. What to tell them.
    async fn take_invite(&self, chat: i64, code: &str) -> Result<String> {
        let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
        let Some(inviter) = read_invite(&self.token, code, now) else {
            return Ok(
                "This invite has expired. Ask for a new one, or open your wallet below.".to_owned(),
            );
        };
        if inviter == chat {
            return Ok(
                "That is your own invite: send it to others. Your wallet is below.".to_owned(),
            );
        }
        // The inviter has used the bot, so it can read their name.
        let name = self
            .bot("getChat", json!({ "chat_id": inviter }))
            .await
            .map(|c| {
                [c["first_name"].as_str(), c["last_name"].as_str()]
                    .into_iter()
                    .flatten()
                    .collect::<Vec<_>>()
                    .join(" ")
            })
            .unwrap_or_default();
        self.store.lock().await.push(
            chat,
            "bot".into(),
            String::new(),
            json!({ "picked": { "id": format!("tg:{inviter}"), "name": name } }),
        )?;
        let who = if name.is_empty() {
            "Your friend".to_owned()
        } else {
            name
        };
        Ok(format!(
            "{who} invited you to the Shielded Wallet, for test coins only. Open it below and create your wallet: {who} becomes a contact."
        ))
    }
}

/// The name Telegram gives a message's sender.
fn sender_name(message: &Value) -> String {
    [
        message["from"]["first_name"].as_str(),
        message["from"]["last_name"].as_str(),
    ]
    .into_iter()
    .flatten()
    .collect::<Vec<_>>()
    .join(" ")
}

trait JsonText {
    async fn json_text(self) -> Result<Value>;
}

impl JsonText for reqwest::Response {
    async fn json_text(self) -> Result<Value> {
        let bytes = self
            .bytes()
            .await
            .map_err(|e| anyhow::anyhow!("{}", e.without_url()))?;
        Ok(serde_json::from_slice(&bytes)?)
    }
}

/// The long poll: one update at a time, in order.
async fn poll(relay: Shared) {
    let mut offset: i64 = 0;
    loop {
        let updates = relay
            .bot(
                "getUpdates",
                json!({ "offset": offset, "timeout": 50, "allowed_updates": ["message"] }),
            )
            .await;
        match updates {
            Ok(Value::Array(list)) => {
                for update in list {
                    offset = offset.max(update["update_id"].as_i64().unwrap_or(0) + 1);
                    if let Err(e) = relay.on_update(&update).await {
                        eprintln!("tg-relay: an update: {e}");
                    }
                }
            }
            Ok(_) => {}
            Err(e) => {
                eprintln!("tg-relay: polling Telegram: {e}");
                tokio::time::sleep(Duration::from_secs(5)).await;
            }
        }
    }
}

struct Refused(StatusCode, String);

impl IntoResponse for Refused {
    fn into_response(self) -> Response {
        (self.0, self.1).into_response()
    }
}

fn caller(relay: &Relay, headers: &HeaderMap) -> Result<Caller, Refused> {
    let data = headers
        .get("x-telegram-init-data")
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default();
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or_default();
    verify_init_data(data, &relay.token, now, INIT_DATA_MAX_AGE)
        .map_err(|e| Refused(StatusCode::UNAUTHORIZED, e.to_string()))
}

#[derive(Deserialize)]
struct RelayBody {
    to: String,
    payload: Value,
}

async fn relay_message(
    State(relay): State<Shared>,
    headers: HeaderMap,
    Json(body): Json<RelayBody>,
) -> Result<Json<Value>, Refused> {
    let from = caller(&relay, &headers)?;
    let to = parse_addr(&body.to).ok_or_else(|| {
        Refused(
            StatusCode::BAD_REQUEST,
            "`to` is not a tg:<id> address".into(),
        )
    })?;
    if !body.payload.is_object() || !body.payload["kind"].is_string() {
        return Err(Refused(
            StatusCode::BAD_REQUEST,
            "a payload is an object with a kind".into(),
        ));
    }
    let kind = body.payload["kind"].as_str().unwrap_or_default().to_owned();
    let hello = kind == "hello";
    let text = notice(&kind, &from.name);
    let id = relay
        .store
        .lock()
        .await
        .push(to, from.addr(), from.name.clone(), body.payload)
        .map_err(|e| Refused(StatusCode::TOO_MANY_REQUESTS, e.to_string()))?;
    let notifier = relay.clone();
    tokio::spawn(async move {
        if let Some(text) = text {
            notifier.announce(&from, to, text, hello).await;
        }
    });
    Ok(Json(json!({ "id": id })))
}

async fn inbox(State(relay): State<Shared>, headers: HeaderMap) -> Result<Json<Value>, Refused> {
    let me = caller(&relay, &headers)?;
    Ok(Json(
        json!({ "items": relay.store.lock().await.inbox(me.id) }),
    ))
}

#[derive(Deserialize)]
struct AckBody {
    ids: Vec<u64>,
}

async fn ack(
    State(relay): State<Shared>,
    headers: HeaderMap,
    Json(body): Json<AckBody>,
) -> Result<Json<Value>, Refused> {
    let me = caller(&relay, &headers)?;
    let gone = relay
        .store
        .lock()
        .await
        .ack(me.id, &body.ids)
        .map_err(|e| Refused(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    Ok(Json(json!({ "removed": gone })))
}

/// An open invite link from the caller, good for INVITE_LIFETIME: anyone
/// who starts the bot with it gets the caller as a contact.
async fn invite(State(relay): State<Shared>, headers: HeaderMap) -> Result<Json<Value>, Refused> {
    let me = caller(&relay, &headers)?;
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or_default();
    let expires = now + INVITE_LIFETIME;
    let link = format!(
        "{}?start={}",
        relay.bot_link.lock().await,
        make_invite(&relay.token, me.id, expires)
    );
    Ok(Json(json!({ "link": link, "expires": expires })))
}

#[derive(Deserialize, Default)]
struct PickBody {
    /// The wallet's one-time P-256 public key for the hello (base64).
    #[serde(default)]
    eph: Option<String>,
}

async fn pick(
    State(relay): State<Shared>,
    headers: HeaderMap,
    body: Option<Json<PickBody>>,
) -> Result<Json<Value>, Refused> {
    let me = caller(&relay, &headers)?;
    let eph = body.and_then(|Json(b)| b.eph).filter(|e| {
        e.len() <= 200
            && e.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"+/=".contains(&b))
    });
    {
        let mut keys = relay.pick_keys.lock().await;
        if keys.len() > 10_000 {
            keys.clear();
        }
        match eph {
            Some(eph) => keys.insert(me.id, eph),
            None => keys.remove(&me.id),
        };
    }
    let keyboard = json!({
        "keyboard": [[{ "text": "Choose contact", "request_users": { "request_id": 1, "user_is_bot": false, "max_quantity": 1, "request_name": true, "request_username": true } }]],
        "one_time_keyboard": true,
        "resize_keyboard": true,
    });
    relay
        .bot("sendMessage", json!({ "chat_id": me.id, "text": "Choose who to add to your wallet's contacts.", "reply_markup": keyboard }))
        .await
        .map_err(|e| Refused(StatusCode::BAD_GATEWAY, e.to_string()))?;
    Ok(Json(json!({ "ok": true })))
}

#[tokio::main]
async fn main() -> Result<()> {
    let args = Args::parse();
    let token = match &args.token_file {
        Some(path) => {
            std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?
        }
        None => std::env::var("TG_BOT_TOKEN").context("no --token-file and no TG_BOT_TOKEN")?,
    }
    .trim()
    .to_owned();
    if !args.app_url.starts_with("https://") && !args.app_url.starts_with("http://127.0.0.1") {
        bail!("--app-url must be an HTTPS URL");
    }
    let relay = Arc::new(Relay {
        token,
        api: args.api.trim_end_matches('/').to_owned(),
        app_url: args.app_url.clone(),
        http: reqwest::Client::builder()
            .timeout(Duration::from_secs(70))
            .build()?,
        store: Mutex::new(Store::open(&args.data)?),
        notified: Mutex::new(HashMap::new()),
        bot_link: Mutex::new(String::new()),
        picked: Mutex::new(HashMap::new()),
        pick_keys: Mutex::new(HashMap::new()),
    });
    let me = relay
        .bot("getMe", json!({}))
        .await
        .context("the bot's token")?;
    let username = me["username"].as_str().unwrap_or_default().to_owned();
    *relay.bot_link.lock().await = format!("https://t.me/{username}");
    eprintln!(
        "tg-relay: this is @{username}; the Mini App is {}",
        args.app_url
    );
    // The menu button opens the wallet in every chat with the bot.
    relay
        .bot("setChatMenuButton", json!({ "menu_button": { "type": "web_app", "text": "Wallet", "web_app": { "url": args.app_url } } }))
        .await
        .map_err(|e| eprintln!("tg-relay: the menu button: {e}"))
        .ok();
    tokio::spawn(poll(relay.clone()));

    let origin = match &args.allow_origin {
        Some(o) => AllowOrigin::exact(HeaderValue::from_str(o).context("--allow-origin")?),
        None => AllowOrigin::any(),
    };
    let cors = CorsLayer::new()
        .allow_origin(origin)
        .allow_methods([Method::GET, Method::POST])
        .allow_headers([
            header::CONTENT_TYPE,
            header::HeaderName::from_static("x-telegram-init-data"),
        ]);
    let app = Router::new()
        .route("/relay", post(relay_message))
        .route("/inbox", get(inbox))
        .route("/ack", post(ack))
        .route("/pick", post(pick))
        .route("/invite", post(invite))
        .route("/health", get(|| async { "OK" }))
        .layer(cors)
        .with_state(relay);
    let listener = tokio::net::TcpListener::bind(args.listen).await?;
    eprintln!("tg-relay: serving the Mini App on {}", args.listen);
    axum::serve(listener, app).await?;
    Ok(())
}
