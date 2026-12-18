//! X profile previews end to end: the names service's
//! `GET /names/profile/<handle>` and its picture relay, reading profile
//! pages from a stub standing in for X on a local port.

use shielded_csv_morps::network::NetworkProver;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::extract::{Path, State};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use oauth2::url::Url;

use shielded_csv_core::parameters::Consensus;
use shielded_csv_node::config::NamesSection;
use shielded_csv_node::testing::spawn_router;
use shielded_csv_wallet::Network;
use shielded_csv_wallet::request::Chain;
use shielded_csv_wallet::transport::ReqwestTransport;

use shielded_csv_cli::names::{Names, routes};

const PNG: &[u8] = b"\x89PNG\r\n\x1a\nnot really a png";

/// The stub's requests, by path.
#[derive(Clone, Default)]
struct Seen(Arc<Mutex<HashMap<String, usize>>>);

impl Seen {
    fn count(&self, path: &str) -> usize {
        self.0.lock().unwrap().get(path).copied().unwrap_or(0)
    }
}

/// A stand-in for X: profile pages at `/<handle>` whose pictures point at
/// `picture_base`, and the pictures themselves.
fn x_stub(seen: Seen, picture_base: Arc<Mutex<String>>) -> Router {
    async fn page(
        State((seen, base)): State<(Seen, Arc<Mutex<String>>)>,
        Path(handle): Path<String>,
    ) -> Response {
        *seen
            .0
            .lock()
            .unwrap()
            .entry(format!("/{handle}"))
            .or_default() += 1;
        let base = base.lock().unwrap().clone();
        let (title, image) = match handle.to_ascii_lowercase().as_str() {
            "dave" => (
                "Dave &amp; Co (@notdave) (@Dave) on X".to_owned(),
                format!("{base}/pictures/dave.png"),
            ),
            "erin" => (
                "Erin (@erin) on X".to_owned(),
                format!("{base}/pictures/erin.svg"),
            ),
            "faraway" => (
                "Far (@faraway) on X".to_owned(),
                "http://127.0.0.1:9/pictures/faraway.png".to_owned(),
            ),
            "broken" => return "<html><head><title>X</title></head></html>".into_response(),
            "slowpoke" => {
                tokio::time::sleep(std::time::Duration::from_millis(300)).await;
                ("Slow (@SlowPoke) on X".to_owned(), String::new())
            }
            _ => {
                return (
                    StatusCode::NOT_FOUND,
                    "<meta property=\"og:title\" content=\"User Profile Not Found - X | 404 Error\"/>",
                )
                    .into_response();
            }
        };
        format!(
            "<html><head><meta property=\"og:title\" content=\"{title}\"/>\
             <meta property=\"og:image\" content=\"{image}\"/></head></html>"
        )
        .into_response()
    }
    async fn picture(
        State((seen, _)): State<(Seen, Arc<Mutex<String>>)>,
        Path(file): Path<String>,
    ) -> Response {
        *seen
            .0
            .lock()
            .unwrap()
            .entry(format!("/pictures/{file}"))
            .or_default() += 1;
        let kind = if file.ends_with(".svg") {
            "image/svg+xml"
        } else {
            "image/png"
        };
        ([(header::CONTENT_TYPE, kind)], PNG).into_response()
    }
    Router::new()
        .route("/{handle}", get(page))
        .route("/pictures/{file}", get(picture))
        .with_state((seen, picture_base))
}

fn network() -> Network {
    Network {
        publisher: "http://127.0.0.1:9".into(),
        vrpc: None,
        archive: None,
        courier: None,
        backup: None,
        chain: Chain::Local,
        validator: None,
        publisher_key: None,
        validator_url: None,
        consensus: Consensus::new(4, 8),
        marker: String::new(),
        unbound_for_testing: true,
        explorer: None,
        withdraw: None,
        names: None,
    }
}

async fn serve_names(name: &str, profiles: Option<String>) -> String {
    let dir = std::env::temp_dir().join(format!(
        "shielded-csv-profiles-{name}-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    let names = Names::open(
        network(),
        ReqwestTransport::shared(),
        NetworkProver::new(&network().consensus, None).unwrap(),
        &NamesSection {
            enable: Some(true),
            data_dir: Some(dir.join("names")),
            profiles,
            ..Default::default()
        },
        &[("the faucet's data_dir", &dir.join("faucet"))],
        &Url::parse("https://app.test/").unwrap(),
        "http://127.0.0.1:9",
    )
    .await
    .unwrap();
    spawn_router(routes(Arc::new(names))).await
}

async fn get_json(url: &str) -> (StatusCode, serde_json::Value) {
    let response = reqwest::get(url).await.unwrap();
    let status = StatusCode::from_u16(response.status().as_u16()).unwrap();
    (status, response.json().await.unwrap())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn profiles_are_read_from_preview_tags_and_pictures_relayed() {
    let seen = Seen::default();
    let picture_base = Arc::new(Mutex::new(String::new()));
    let x = spawn_router(x_stub(seen.clone(), picture_base.clone())).await;
    *picture_base.lock().unwrap() = x.clone();
    let names = serve_names("found", Some(x.clone())).await;

    // Any case asked for, X's case answered; the last `(@…)` is the handle.
    let (status, body) = get_json(&format!("{names}/names/profile/@DAVE")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body,
        serde_json::json!({ "handle": "Dave", "name": "Dave & Co (@notdave)", "picture": true })
    );
    let response = reqwest::get(format!("{names}/names/profile/dave/picture"))
        .await
        .unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::OK);
    let headers = response.headers().clone();
    assert_eq!(headers[header::CONTENT_TYPE.as_str()], "image/png");
    assert_eq!(headers[header::X_CONTENT_TYPE_OPTIONS.as_str()], "nosniff");
    assert_eq!(
        headers[header::CACHE_CONTROL.as_str()],
        "public, max-age=86400"
    );
    assert_eq!(&response.bytes().await.unwrap()[..], PNG);
    // Both answered from one fetch of each.
    get_json(&format!("{names}/names/profile/Dave")).await;
    assert_eq!(seen.count("/dave"), 1);
    assert_eq!(seen.count("/pictures/dave.png"), 1);

    // No such account: 404, and kept.
    for _ in 0..2 {
        let (status, body) = get_json(&format!("{names}/names/profile/ghost")).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body, serde_json::json!({ "error": "not_found" }));
        let (status, _) = get_json(&format!("{names}/names/profile/ghost/picture")).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }
    assert_eq!(seen.count("/ghost"), 1);

    // A page without the tags: unavailable.
    let (status, body) = get_json(&format!("{names}/names/profile/broken")).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(body, serde_json::json!({ "error": "unavailable" }));

    // An SVG picture is not relayed; nor one from another origin, which is
    // never asked.
    let (_, body) = get_json(&format!("{names}/names/profile/erin")).await;
    assert_eq!(body["picture"], false);
    let (status, _) = get_json(&format!("{names}/names/profile/erin/picture")).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (_, body) = get_json(&format!("{names}/names/profile/faraway")).await;
    assert_eq!(
        body,
        serde_json::json!({ "handle": "faraway", "name": "Far", "picture": false })
    );

    // A handle X could not have is refused before any request.
    for bad in ["a.b", "sixteen_chars_xx", "%40%40x"] {
        let (status, body) = get_json(&format!("{names}/names/profile/{bad}")).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{bad}");
        assert_eq!(body, serde_json::json!({ "error": "handle" }));
    }
    assert!(
        seen.0
            .lock()
            .unwrap()
            .keys()
            .all(|path| !path.contains("sixteen"))
    );

    // Callers asking at once share one fetch.
    let lookups: Vec<_> = (0..6)
        .map(|_| {
            let url = format!("{names}/names/profile/slowpoke");
            tokio::spawn(async move { get_json(&url).await })
        })
        .collect();
    for lookup in lookups {
        let (status, body) = lookup.await.unwrap();
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["handle"], "SlowPoke");
    }
    assert_eq!(seen.count("/slowpoke"), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn without_profiles_set_a_lookup_is_unavailable() {
    let names = serve_names("off", None).await;
    for path in ["dave", "dave/picture"] {
        let (status, body) = get_json(&format!("{names}/names/profile/{path}")).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(body, serde_json::json!({ "error": "unavailable" }));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unreachable_x_is_unavailable() {
    let names = serve_names("unreachable", Some("http://127.0.0.1:9".into())).await;
    let (status, body) = get_json(&format!("{names}/names/profile/dave")).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(body, serde_json::json!({ "error": "unavailable" }));
}
