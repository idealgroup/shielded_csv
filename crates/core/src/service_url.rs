//! The rule for a service's base URL that one party names to another: the
//! Lightning payout service's URL a bridge advertises in its status, checked
//! by the bridge when it starts and by the wallet when it reads the status,
//! so a bridge cannot start advertising an endpoint its wallets refuse.
//!
//! Configuration checking only: nothing here is a protocol commitment, a hash
//! preimage or a wire format.

/// Longest service URL accepted, in bytes. A wallet keeps the URL with each
/// Lightning payment, so it is bounded.
pub const MAX_SERVICE_URL_BYTES: usize = 2048;

/// Whether `url` is usable as a service's base URL, which request paths are
/// appended to (`<url>/<path>`): at most [`MAX_SERVICE_URL_BYTES`] bytes,
/// `http://` or `https://` followed by an authority of a non-empty host and
/// an optional decimal port, then an optional path; with no query or
/// fragment, no user information, and no whitespace, control characters or
/// backslashes.
///
/// The host is an ASCII name or IPv4 address (letters, digits, `-`, `.`,
/// `_`) or a bracketed IPv6 address; an internationalised name is given in
/// its `xn--` form. The URL must then also parse, with a host, under the
/// WHATWG URL rules a browser's `URL` follows (the `url` crate): so an IPv6
/// address that is not one (`[1:2]`), a dotted number that is not an IPv4
/// address (`256.0.0.1`, `1.2.3.4.5`) or an `xn--` label that is not valid
/// punycode (`xn--`) is refused here as a browser would refuse it, and a
/// bridge does not advertise a URL its browser wallets cannot request.
/// Punycode is checked for its form only: the wallet carries no Unicode
/// tables (`idna_adapter` in shielded-csv-wallet), so a well-formed `xn--` label
/// that decodes to a code point UTS 46 disallows (`xn--a`) still passes
/// here, where a browser refuses it.
pub fn is_service_url(url: &str) -> bool {
    if url.len() > MAX_SERVICE_URL_BYTES
        || url
            .chars()
            .any(|c| c.is_whitespace() || c.is_control() || matches!(c, '?' | '#' | '\\'))
    {
        return false;
    }
    let Some(rest) = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))
    else {
        return false;
    };
    let authority = rest.split('/').next().unwrap_or_default();
    // The port, if the authority names one, after a valid host.
    let port = match authority.strip_prefix('[') {
        Some(bracketed) => {
            let Some((address, after)) = bracketed.split_once(']') else {
                return false;
            };
            let ipv6 = address.contains(':')
                && address
                    .chars()
                    .all(|c| c.is_ascii_hexdigit() || matches!(c, ':' | '.'));
            if !ipv6 {
                return false;
            }
            match after {
                "" => None,
                after => match after.strip_prefix(':') {
                    Some(port) => Some(port),
                    None => return false,
                },
            }
        }
        None => {
            let (host, port) = match authority.split_once(':') {
                Some((host, port)) => (host, Some(port)),
                None => (authority, None),
            };
            let name = !host.is_empty()
                && host
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '.' | '_'));
            if !name {
                return false;
            }
            port
        }
    };
    let port_ok = port
        .is_none_or(|port| port.chars().all(|c| c.is_ascii_digit()) && port.parse::<u16>().is_ok());
    // The parser's reading of what passed the rule above: the same scheme,
    // a host, and nothing the rule refuses.
    port_ok
        && url::Url::parse(url).is_ok_and(|parsed| {
            matches!(parsed.scheme(), "http" | "https")
                && parsed.host().is_some()
                && parsed.username().is_empty()
                && parsed.password().is_none()
                && parsed.query().is_none()
                && parsed.fragment().is_none()
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_service_url_is_an_http_base_url_with_a_host() {
        for url in [
            "http://127.0.0.1:8160",
            "https://example.com",
            "https://example.com/",
            "https://example.com/lightning",
            "https://pay.example.com:443/a/b",
            "http://[::1]:8160",
            "http://[2001:db8::1]/payout",
            "http://local_host",
            "https://xn--bcher-kva.example/",
            "http://1.2.3/payout",
            "http://0x7f.1/payout",
        ] {
            assert!(is_service_url(url), "{url}");
        }
        let longest = format!(
            "https://example.com/{}",
            "x".repeat(MAX_SERVICE_URL_BYTES - "https://example.com/".len())
        );
        assert!(is_service_url(&longest));
    }

    #[test]
    fn a_url_without_a_usable_host_or_with_a_query_or_fragment_is_not() {
        let too_long = format!(
            "https://example.com/{}",
            "x".repeat(MAX_SERVICE_URL_BYTES + 1 - "https://example.com/".len())
        );
        for url in [
            "",
            "127.0.0.1:8160",
            "ftp://example.com",
            "HTTPS://example.com",
            "https://",
            "https://#payout",
            "https://?q",
            "https:///path",
            "https://:8160",
            "https://example.com#payout",
            "https://example.com/?q=1",
            "https://example.com/path#",
            "https://user@example.com",
            "https://user:pass@example.com",
            "https://example.com:",
            "https://example.com:http",
            "https://example.com:65536",
            "https://example.com:123456",
            "https://[]",
            "https://[::1",
            "https://[::1]x",
            "https://[example.com]",
            "https://exa mple.com",
            "https://example.com/\n",
            "https://\\example.com",
            "https://exämple.com",
            // Hosts the hand rule's characters allow and a browser's URL
            // parser refuses.
            "http://[1:2]/payout",
            "http://[1::2::3]/payout",
            "http://[::1.2.3.256]/payout",
            "http://[12345::]/payout",
            "http://256.0.0.1/payout",
            "http://1.2.3.4.5/payout",
            "http://4294967296/payout",
            "http://0x100000000/payout",
            "https://xn--/",
            "https://xn--ab-/",
            "https://a.xn--55/",
            too_long.as_str(),
        ] {
            assert!(!is_service_url(url), "{url:?}");
        }
    }
}
