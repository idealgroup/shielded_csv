//! X profile previews for the names service (`[names] profiles`): an X
//! account's display name, its handle in X's own case, and its picture, so
//! that a sender sees whose handle they are about to tip.
//!
//! ```text
//! GET /names/profile/<handle>          { handle, name, picture }; 404 not_found:
//!                                      no such X account; 503 unavailable
//! GET /names/profile/<handle>/picture  the picture's bytes, as X served them;
//!                                      404 not_found; 503 unavailable
//! ```
//!
//! Nothing here uses an X API. The service reads the link-preview tags X
//! puts in the public profile page it serves logged out (`og:title`, which
//! reads `Name (@handle) on X`, and `og:image`), as any link preview does.
//! Those tags are no contract: X may change or withhold them at any time,
//! and the lookup then answers `unavailable` and the wallet tips the bare
//! handle. A name and a picture prove nothing about who holds the handle:
//! the handle stays the identity, and the preview is display only.
//!
//! The service makes every request to X itself and relays the picture, so a
//! sender's browser never reaches X and X never sees its address; the
//! service sees which handle is looked up, as it already does for a tip.
//! The handle is checked against X's rules before any request, the page is
//! fetched from the configured base alone, and the picture only from X's
//! image host (`pbs.twimg.com`), over https, following no redirect; against
//! a base other than `x.com` (a test's stub) the picture is fetched from the
//! base's own origin instead. Bodies are read up to a cap, every request has
//! a deadline, and the picture must be a JPEG, PNG, GIF or WebP image.
//!
//! Answers are kept in memory only, never written: an account found for a
//! day, one X says does not exist for ten minutes, an unavailable answer for
//! half a minute, [`MAX_ENTRIES`] in all, the oldest dropped first. Callers
//! asking for one handle at once share one fetch, and the service fetches
//! at most [`FETCHES_PER_MINUTE`] profiles a minute across all callers
//! (answers it already holds are free), so it cannot be used to hammer X.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::Bytes;
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use oauth2::url::Url;
use serde::Serialize;

use shielded_csv_wallet::names::{MAX_HANDLE, display_name, normalise_handle};

/// How long a found account is kept.
pub const FOUND_SECS: u64 = 86_400;
/// How long an account X says does not exist is kept.
pub const MISSING_SECS: u64 = 600;
/// How long an unavailable answer is kept, so that callers waiting on one
/// fetch that failed do not each fetch again.
pub const UNAVAILABLE_SECS: u64 = 30;
/// The most handles kept at once.
pub const MAX_ENTRIES: usize = 2_000;
/// The most profiles fetched from X in any minute, all callers together.
pub const FETCHES_PER_MINUTE: usize = 30;
/// The most of a profile page read: X's logged-out page is about 185 KB.
pub const MAX_PAGE_BYTES: usize = 1 << 20;
/// The most of a picture read: X's 400×400 pictures are tens of KB.
pub const MAX_PICTURE_BYTES: usize = 512 << 10;
/// A request's deadline.
const FETCH_TIMEOUT: Duration = Duration::from_secs(10);
/// The User-Agent the service fetches with: a link preview, and says so.
const USER_AGENT: &str = "shielded-csv-names-link-preview/1 (fetches X profile link-preview tags for \
                          a tip recipient's name and picture)";
/// X's own host, and the one host its profile pictures are fetched from.
const X_HOST: &str = "x.com";
const X_IMAGE_HOST: &str = "pbs.twimg.com";
/// The picture types relayed: no SVG, which could carry script.
const PICTURE_TYPES: [&str; 4] = ["image/jpeg", "image/png", "image/gif", "image/webp"];

/// An X account's preview.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Profile {
    /// The handle in X's case.
    pub handle: String,
    /// The display name; may be empty.
    pub name: String,
    /// The picture's type and bytes, when one was fetched.
    pub picture: Option<(String, Bytes)>,
}

/// What a lookup found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Lookup {
    Found(Arc<Profile>),
    /// X says there is no such account.
    Missing,
    /// Not looked up, or X's answer could not be read: off, out of reach,
    /// over the rate, or a page without the tags.
    Unavailable,
}

/// `GET /names/profile/<handle>`'s answer.
#[derive(Debug, Serialize, PartialEq, Eq)]
pub struct ProfileAnswer {
    pub handle: String,
    pub name: String,
    /// Whether `/names/profile/<handle>/picture` serves a picture.
    pub picture: bool,
}

/// What a page's preview tags say: the handle in X's case, the display
/// name, and the picture's address, if any.
#[derive(Debug, PartialEq, Eq)]
pub struct Preview {
    pub handle: String,
    pub name: String,
    pub image: Option<String>,
}

struct Entry {
    at: u64,
    lookup: Lookup,
}

/// The clock, Unix seconds; replaceable for tests.
pub type Clock = Arc<dyn Fn() -> u64 + Send + Sync>;

pub struct Profiles {
    base: Url,
    /// The scheme, host and port pictures may be fetched from.
    image_origin: (String, String, Option<u16>),
    http: reqwest::Client,
    cache: Mutex<HashMap<String, Entry>>,
    /// One lock per handle being fetched, so callers share a fetch.
    fetching: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    /// When the fetches of the last minute started.
    fetches: Mutex<VecDeque<u64>>,
    clock: Clock,
}

impl Profiles {
    /// Previews read from the profile pages under `base` (`https://x.com`).
    pub fn new(base: &str, clock: Clock) -> anyhow::Result<Self> {
        let mut base = Url::parse(base)
            .map_err(|e| anyhow::anyhow!("parsing [names] profiles {base:?}: {e}"))?;
        anyhow::ensure!(
            matches!(base.scheme(), "https" | "http") && base.host_str().is_some(),
            "[names] profiles must be an http(s) URL, such as https://x.com"
        );
        if !base.path().ends_with('/') {
            let path = format!("{}/", base.path());
            base.set_path(&path);
        }
        let host = base.host_str().unwrap_or_default().to_ascii_lowercase();
        let image_origin = if host == X_HOST {
            ("https".to_owned(), X_IMAGE_HOST.to_owned(), Some(443))
        } else {
            (base.scheme().to_owned(), host, base.port_or_known_default())
        };
        Ok(Self {
            base,
            image_origin,
            http: reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .user_agent(USER_AGENT)
                .timeout(FETCH_TIMEOUT)
                .build()?,
            cache: Default::default(),
            fetching: Default::default(),
            fetches: Default::default(),
            clock,
        })
    }

    fn now(&self) -> u64 {
        (self.clock)()
    }

    /// The preview of `handle` (normalised), from the cache or from X.
    pub async fn lookup(&self, handle: &str) -> Lookup {
        if let Some(lookup) = self.cached(handle) {
            return lookup;
        }
        let lock = self
            .fetching
            .lock()
            .unwrap()
            .entry(handle.to_owned())
            .or_default()
            .clone();
        let _held = lock.lock().await;
        // Whoever held it before may have fetched it.
        if let Some(lookup) = self.cached(handle) {
            return lookup;
        }
        // Dropped however this ends, a caller that left included.
        struct Done<'a>(&'a Profiles, &'a str);
        impl Drop for Done<'_> {
            fn drop(&mut self) {
                self.0.fetching.lock().unwrap().remove(self.1);
            }
        }
        let _done = Done(self, handle);
        let lookup = if self.take_fetch() {
            self.fetch(handle).await
        } else {
            Lookup::Unavailable
        };
        self.store(handle, lookup.clone());
        lookup
    }

    fn cached(&self, handle: &str) -> Option<Lookup> {
        let now = self.now();
        let mut cache = self.cache.lock().unwrap();
        let entry = cache.get(handle)?;
        if now < entry.at.saturating_add(ttl(&entry.lookup)) {
            return Some(entry.lookup.clone());
        }
        cache.remove(handle);
        None
    }

    fn store(&self, handle: &str, lookup: Lookup) {
        let now = self.now();
        let mut cache = self.cache.lock().unwrap();
        if !cache.contains_key(handle) && cache.len() >= MAX_ENTRIES {
            cache.retain(|_, e| now < e.at.saturating_add(ttl(&e.lookup)));
            if cache.len() >= MAX_ENTRIES
                && let Some(oldest) = cache
                    .iter()
                    .min_by_key(|(_, e)| e.at)
                    .map(|(h, _)| h.clone())
            {
                cache.remove(&oldest);
            }
        }
        cache.insert(handle.to_owned(), Entry { at: now, lookup });
    }

    /// Count a fetch against the minute's allowance, unless it is spent.
    fn take_fetch(&self) -> bool {
        let now = self.now();
        let mut fetches = self.fetches.lock().unwrap();
        while fetches.front().is_some_and(|&at| at + 60 <= now) {
            fetches.pop_front();
        }
        if fetches.len() >= FETCHES_PER_MINUTE {
            return false;
        }
        fetches.push_back(now);
        true
    }

    async fn fetch(&self, handle: &str) -> Lookup {
        let Ok(url) = self.base.join(handle) else {
            return Lookup::Unavailable;
        };
        let response = match self.http.get(url).send().await {
            Ok(response) => response,
            Err(_) => return Lookup::Unavailable,
        };
        match response.status() {
            reqwest::StatusCode::OK => {}
            reqwest::StatusCode::NOT_FOUND => return Lookup::Missing,
            _ => return Lookup::Unavailable,
        }
        let Some(page) = read_capped(response, MAX_PAGE_BYTES).await else {
            return Lookup::Unavailable;
        };
        let Some(preview) = parse_preview(&String::from_utf8_lossy(&page)) else {
            return Lookup::Unavailable;
        };
        if !preview.handle.eq_ignore_ascii_case(handle) {
            return Lookup::Unavailable;
        }
        let picture = match &preview.image {
            Some(image) => self.fetch_picture(image).await,
            None => None,
        };
        Lookup::Found(Arc::new(Profile {
            handle: preview.handle,
            name: preview.name,
            picture,
        }))
    }

    /// Whether a picture may be fetched from `url`: X's image host over
    /// https, or a stub base's own origin.
    pub fn picture_allowed(&self, url: &Url) -> bool {
        let (scheme, host, port) = &self.image_origin;
        url.scheme() == scheme
            && url.host_str().map(str::to_ascii_lowercase).as_deref() == Some(host.as_str())
            && url.port_or_known_default() == *port
            && url.username().is_empty()
            && url.password().is_none()
    }

    async fn fetch_picture(&self, image: &str) -> Option<(String, Bytes)> {
        let url = Url::parse(image).ok()?;
        if !self.picture_allowed(&url) {
            return None;
        }
        let response = self.http.get(url).send().await.ok()?;
        if response.status() != reqwest::StatusCode::OK {
            return None;
        }
        let kind = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)?
            .to_str()
            .ok()?
            .split(';')
            .next()?
            .trim()
            .to_ascii_lowercase();
        if !PICTURE_TYPES.contains(&kind.as_str()) {
            return None;
        }
        let bytes = read_capped(response, MAX_PICTURE_BYTES).await?;
        (!bytes.is_empty()).then(|| (kind, Bytes::from(bytes)))
    }
}

fn ttl(lookup: &Lookup) -> u64 {
    match lookup {
        Lookup::Found(_) => FOUND_SECS,
        Lookup::Missing => MISSING_SECS,
        Lookup::Unavailable => UNAVAILABLE_SECS,
    }
}

/// `response`'s body, unless it is longer than `cap` bytes.
async fn read_capped(mut response: reqwest::Response, cap: usize) -> Option<Vec<u8>> {
    if response.content_length().is_some_and(|n| n > cap as u64) {
        return None;
    }
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.ok()? {
        if body.len() + chunk.len() > cap {
            return None;
        }
        body.extend_from_slice(&chunk);
    }
    Some(body)
}

/// The preview a profile page's `og:title` and `og:image` tags give, if its
/// title reads `Name (@handle) on X`. A name may itself hold `(@…)`: the
/// handle is the last one before `on X`.
pub fn parse_preview(page: &str) -> Option<Preview> {
    let mut title = None;
    let mut image = None;
    for (property, content) in meta_tags(page) {
        match property.as_str() {
            "og:title" if title.is_none() => title = Some(content),
            "og:image" if image.is_none() => image = Some(content),
            _ => {}
        }
    }
    let title = title?;
    let rest = title.trim().strip_suffix(") on X")?;
    let at = rest.rfind("(@")?;
    let handle = &rest[at + 2..];
    if !(1..=MAX_HANDLE).contains(&handle.len())
        || !handle
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_')
    {
        return None;
    }
    // Cleaned as every display name a remote party gives is.
    let name = display_name(rest[..at].trim());
    Some(Preview {
        handle: handle.to_owned(),
        name,
        image: image.filter(|i| !i.is_empty()),
    })
}

/// Each `<meta>` tag's `property` (or `name`) and `content`, unescaped.
fn meta_tags(page: &str) -> impl Iterator<Item = (String, String)> + '_ {
    page.match_indices("<meta")
        .filter_map(move |(start, _)| {
            let tag = &page[start + 5..];
            let end = tag.find('>')?;
            Some(&tag[..end])
        })
        .filter_map(|tag| {
            let attributes = attributes(tag);
            let property = attributes
                .iter()
                .find(|(k, _)| k == "property" || k == "name")?
                .1
                .clone();
            let content = attributes.iter().find(|(k, _)| k == "content")?.1.clone();
            Some((property, unescape(&content)))
        })
}

/// A tag's quoted attributes, names lowercased.
fn attributes(tag: &str) -> Vec<(String, String)> {
    let mut found = Vec::new();
    let mut rest = tag;
    while let Some(eq) = rest.find('=') {
        let key = rest[..eq]
            .rsplit(|c: char| c.is_whitespace())
            .next()
            .unwrap_or_default()
            .to_ascii_lowercase();
        let after = rest[eq + 1..].trim_start();
        let Some(quote) = after.chars().next().filter(|c| *c == '"' || *c == '\'') else {
            rest = &rest[eq + 1..];
            continue;
        };
        let value = &after[1..];
        let Some(close) = value.find(quote) else {
            break;
        };
        found.push((key, value[..close].to_owned()));
        rest = &value[close + 1..];
    }
    found
}

/// `text` with its HTML character references replaced; one that does not
/// parse is kept as it is.
pub fn unescape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        rest = &rest[amp..];
        let decoded = rest.find(';').filter(|&semi| semi <= 10).and_then(|semi| {
            let entity = &rest[1..semi];
            let c = match entity {
                "amp" => Some('&'),
                "lt" => Some('<'),
                "gt" => Some('>'),
                "quot" => Some('"'),
                "apos" => Some('\''),
                "nbsp" => Some('\u{a0}'),
                _ => entity
                    .strip_prefix("#x")
                    .or_else(|| entity.strip_prefix("#X"))
                    .and_then(|hex| u32::from_str_radix(hex, 16).ok())
                    .or_else(|| entity.strip_prefix('#').and_then(|d| d.parse().ok()))
                    .and_then(char::from_u32),
            }?;
            Some((c, semi))
        });
        match decoded {
            Some((c, semi)) => {
                out.push(c);
                rest = &rest[semi + 1..];
            }
            None => {
                out.push('&');
                rest = &rest[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

/// A refusal as the names routes give one: status and `{ error }`.
fn refused(status: StatusCode, code: &'static str) -> Response {
    crate::names::answer::<()>(Err(crate::names::Refused(status, code)))
}

/// `GET /names/profile/<handle>`.
pub async fn profile(profiles: Option<&Profiles>, handle: &str) -> Response {
    let Some(handle) = normalise_handle(handle) else {
        return refused(StatusCode::BAD_REQUEST, "handle");
    };
    let Some(profiles) = profiles else {
        return refused(StatusCode::SERVICE_UNAVAILABLE, "unavailable");
    };
    match profiles.lookup(&handle).await {
        Lookup::Found(profile) => crate::names::answer(Ok(ProfileAnswer {
            handle: profile.handle.clone(),
            name: profile.name.clone(),
            picture: profile.picture.is_some(),
        })),
        Lookup::Missing => refused(StatusCode::NOT_FOUND, "not_found"),
        Lookup::Unavailable => refused(StatusCode::SERVICE_UNAVAILABLE, "unavailable"),
    }
}

/// `GET /names/profile/<handle>/picture`.
pub async fn picture(profiles: Option<&Profiles>, handle: &str) -> Response {
    let Some(handle) = normalise_handle(handle) else {
        return refused(StatusCode::BAD_REQUEST, "handle");
    };
    let Some(profiles) = profiles else {
        return refused(StatusCode::SERVICE_UNAVAILABLE, "unavailable");
    };
    match profiles.lookup(&handle).await {
        Lookup::Found(profile) => match &profile.picture {
            Some((kind, bytes)) => {
                let mut response = bytes.clone().into_response();
                let headers = response.headers_mut();
                if let Ok(kind) = HeaderValue::from_str(kind) {
                    headers.insert(header::CONTENT_TYPE, kind);
                }
                headers.insert(
                    header::CACHE_CONTROL,
                    HeaderValue::from_static("public, max-age=86400"),
                );
                headers.insert(
                    header::X_CONTENT_TYPE_OPTIONS,
                    HeaderValue::from_static("nosniff"),
                );
                headers.insert(
                    header::CONTENT_SECURITY_POLICY,
                    HeaderValue::from_static("default-src 'none'"),
                );
                response
            }
            None => refused(StatusCode::NOT_FOUND, "not_found"),
        },
        Lookup::Missing => refused(StatusCode::NOT_FOUND, "not_found"),
        Lookup::Unavailable => refused(StatusCode::SERVICE_UNAVAILABLE, "unavailable"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    fn clock() -> (Arc<AtomicU64>, Clock) {
        let now = Arc::new(AtomicU64::new(1_000_000));
        let read = now.clone();
        (now, Arc::new(move || read.load(Ordering::SeqCst)))
    }

    fn page(title: &str, image: &str) -> String {
        format!(
            "<html><head><meta charset=\"utf-8\"/>\
             <meta property=\"og:site_name\" content=\"X (formerly Twitter)\"/>\
             <meta property=\"og:title\" content=\"{title}\"/>\
             <meta property=\"og:image\" content=\"{image}\"/></head></html>"
        )
    }

    #[test]
    fn handles_follow_xs_rules() {
        assert_eq!(normalise_handle("@Jack").as_deref(), Some("jack"));
        assert_eq!(normalise_handle("a_1").as_deref(), Some("a_1"));
        assert_eq!(
            normalise_handle("abcdefghijklmno").as_deref(),
            Some("abcdefghijklmno")
        );
        for bad in [
            "",
            "@",
            "abcdefghijklmnop",
            "ja ck",
            "jack!",
            "../x",
            "jäck",
            "@@jack",
        ] {
            assert_eq!(normalise_handle(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn a_profile_pages_tags_give_name_handle_and_picture() {
        let preview = parse_preview(&page(
            "jack (@jack) on X",
            "https://pbs.twimg.com/profile_images/1/a_400x400.jpg",
        ))
        .unwrap();
        assert_eq!(
            preview,
            Preview {
                handle: "jack".into(),
                name: "jack".into(),
                image: Some("https://pbs.twimg.com/profile_images/1/a_400x400.jpg".into()),
            }
        );
        // X's own case, whatever case was asked for.
        let preview = parse_preview(&page("Jack D (@JackD) on X", "")).unwrap();
        assert_eq!((preview.handle.as_str(), preview.image), ("JackD", None));
    }

    #[test]
    fn names_keep_parentheses_and_entities() {
        let preview = parse_preview(&page(
            "Tom &amp; Jerry (@notme) (the real one) &#x1F600; &quot;hi&quot; &#39;x&#39; (@tj_2) on X",
            "https://pbs.twimg.com/a.png?x=1&amp;y=2",
        ))
        .unwrap();
        assert_eq!(preview.handle, "tj_2");
        assert_eq!(
            preview.name,
            "Tom & Jerry (@notme) (the real one) \u{1F600} \"hi\" 'x'"
        );
        assert_eq!(
            preview.image.as_deref(),
            Some("https://pbs.twimg.com/a.png?x=1&y=2")
        );
        assert_eq!(unescape("a &bogus; b & c &#xZZ;"), "a &bogus; b & c &#xZZ;");
        // Single quotes and the attributes in another order.
        let preview = parse_preview("<meta content='A (@a) on X' property='og:title'>").unwrap();
        assert_eq!((preview.name.as_str(), preview.handle.as_str()), ("A", "a"));
    }

    #[test]
    fn names_lose_direction_overrides_as_registered_names_do() {
        let preview = parse_preview(&page(
            "\u{202e}evil&#x202E;\u{2066}x\u{200f}\u{feff} (@evil) on X",
            "",
        ))
        .unwrap();
        assert_eq!(preview.name, "evilx");
        assert_eq!(
            preview.name,
            display_name("\u{202e}evil\u{202e}\u{2066}x\u{200f}\u{feff}")
        );
        let preview = parse_preview(&page(
            "\u{200d}Fam \u{1F468}\u{200d}\u{1F469}\u{200d}\u{1F467} (@fam) on X",
            "",
        ))
        .unwrap();
        assert_eq!(
            preview.name,
            "Fam \u{1F468}\u{200d}\u{1F469}\u{200d}\u{1F467}"
        );
    }

    #[test]
    fn pages_without_a_profile_title_give_nothing() {
        // X's not-found page.
        assert_eq!(
            parse_preview(&page(
                "User Profile Not Found - X | 404 Error",
                "https://abs.twimg.com/rweb/ssr/default/v2/og/image.png"
            )),
            None
        );
        assert_eq!(parse_preview("<html><title>X</title></html>"), None);
        assert_eq!(parse_preview(&page("jack on X", "")), None);
        assert_eq!(parse_preview(&page("jack (@bad handle) on X", "")), None);
        assert_eq!(parse_preview(&page("jack (@) on X", "")), None);
        assert_eq!(
            parse_preview(&page("jack (@toolonghandle123) on X", "")),
            None
        );
    }

    #[test]
    fn pictures_come_only_from_xs_image_host() {
        let (_, clock) = clock();
        let x = Profiles::new("https://x.com", clock.clone()).unwrap();
        let allowed = |p: &Profiles, url: &str| p.picture_allowed(&Url::parse(url).unwrap());
        assert!(allowed(&x, "https://pbs.twimg.com/profile_images/1/a.jpg"));
        for bad in [
            "http://pbs.twimg.com/a.jpg",
            "https://pbs.twimg.com:8443/a.jpg",
            "https://abs.twimg.com/a.png",
            "https://pbs.twimg.com.evil.test/a.jpg",
            "https://user@pbs.twimg.com/a.jpg",
            "https://x.com/a.jpg",
            "https://127.0.0.1/a.jpg",
            "file:///etc/passwd",
        ] {
            assert!(!allowed(&x, bad), "{bad}");
        }
        // A stub base: its own origin, and only it.
        let stub = Profiles::new("http://127.0.0.1:8777", clock).unwrap();
        assert!(allowed(&stub, "http://127.0.0.1:8777/pictures/dave.png"));
        assert!(!allowed(&stub, "http://127.0.0.1:8778/pictures/dave.png"));
        assert!(!allowed(&stub, "https://pbs.twimg.com/a.jpg"));
    }

    fn found(handle: &str) -> Lookup {
        Lookup::Found(Arc::new(Profile {
            handle: handle.into(),
            name: handle.into(),
            picture: None,
        }))
    }

    #[test]
    fn answers_expire_and_the_cache_stays_bounded() {
        let (now, clock) = clock();
        let p = Profiles::new("https://x.com", clock).unwrap();
        p.store("found", found("found"));
        p.store("missing", Lookup::Missing);
        p.store("unavailable", Lookup::Unavailable);
        now.fetch_add(UNAVAILABLE_SECS, Ordering::SeqCst);
        assert_eq!(p.cached("unavailable"), None);
        assert_eq!(p.cached("missing"), Some(Lookup::Missing));
        now.fetch_add(MISSING_SECS, Ordering::SeqCst);
        assert_eq!(p.cached("missing"), None);
        assert_eq!(p.cached("found"), Some(found("found")));
        now.fetch_add(FOUND_SECS, Ordering::SeqCst);
        assert_eq!(p.cached("found"), None);

        // Full: the expired go first, then the oldest.
        for i in 0..MAX_ENTRIES {
            now.fetch_add(1, Ordering::SeqCst);
            p.store(&format!("h{i}"), found("h"));
        }
        p.store("newest", found("newest"));
        assert_eq!(p.cache.lock().unwrap().len(), MAX_ENTRIES);
        assert_eq!(p.cached("h0"), None);
        assert!(p.cached("h1").is_some());
        assert!(p.cached("newest").is_some());
        // Replacing an entry held evicts nothing.
        p.store("h1", Lookup::Missing);
        assert_eq!(p.cache.lock().unwrap().len(), MAX_ENTRIES);
        assert!(p.cached("h2").is_some());
    }

    #[test]
    fn fetches_are_capped_per_minute() {
        let (now, clock) = clock();
        let p = Profiles::new("https://x.com", clock).unwrap();
        for _ in 0..FETCHES_PER_MINUTE {
            assert!(p.take_fetch());
        }
        assert!(!p.take_fetch());
        now.fetch_add(59, Ordering::SeqCst);
        assert!(!p.take_fetch());
        now.fetch_add(1, Ordering::SeqCst);
        assert!(p.take_fetch());
    }

    #[tokio::test]
    async fn over_the_cap_a_lookup_is_unavailable_without_a_request() {
        let (_, clock) = clock();
        // Nothing listens there: a request would fail, but none is made.
        let p = Profiles::new("http://127.0.0.1:9", clock).unwrap();
        p.store("cached", Lookup::Missing);
        while p.take_fetch() {}
        assert_eq!(p.lookup("cached").await, Lookup::Missing);
        assert_eq!(p.lookup("other").await, Lookup::Unavailable);
    }
}
