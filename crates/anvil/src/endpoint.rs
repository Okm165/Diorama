//! The printable name of an endpoint.
//!
//! An endpoint URL is a credential as often as it is an address: providers put
//! the key in the path (`https://host/v1/<key>`), in the query (`?apikey=`), or
//! in the userinfo (`https://user:key@host`). A log line or an error that
//! formats the URL hands the key to everyone who can read the log. Measured
//! 2026-11-26: the venue simulator's boot line printed its upstream list
//! verbatim, and the first URL carried a provider key as a path segment.
//!
//! So a URL is never printed. What is printed is its **label**: the scheme and
//! the host, with the port when the URL names one. That is enough to tell
//! which endpoint a line is about, and it is all an operator can act on.
use std::fmt;

/// What a value that cannot be read as `scheme://host[:port]…` is called.
/// The value itself is never echoed: an unreadable endpoint is as likely to
/// be a mangled secret as a typo.
pub const UNREADABLE_ENDPOINT: &str = "<unreadable endpoint>";

/// The printable name of an endpoint URL: `scheme://host[:port]`. The
/// userinfo, the path, the query and the fragment are dropped, whatever they
/// hold.
///
/// ```
/// use diorama_anvil::endpoint_label;
/// assert_eq!(endpoint_label("http://anvil-v:8545"), "http://anvil-v:8545");
/// assert_eq!(endpoint_label("https://rpc.example/v1/0123abcd?k=v"), "https://rpc.example");
/// assert_eq!(endpoint_label("wss://user:key@rpc.example:8443/ws"), "wss://rpc.example:8443");
/// ```
pub fn endpoint_label(url: &str) -> String {
    match parts(url.trim()) {
        Some((scheme, host_port)) => format!("{scheme}://{host_port}"),
        None => UNREADABLE_ENDPOINT.to_string(),
    }
}

/// The host of an endpoint URL, without the scheme or the port (the steady
/// lines' `via`).
pub fn endpoint_host(url: &str) -> &str {
    match parts(url.trim()) {
        Some((_, host_port)) => host_only(host_port),
        None => UNREADABLE_ENDPOINT,
    }
}

/// `(scheme, host[:port])` of a URL, or `None` when the value is not one.
fn parts(url: &str) -> Option<(&str, &str)> {
    let (scheme, rest) = url.split_once("://")?;
    let mut scheme_chars = scheme.chars();
    let scheme_ok = scheme_chars.next().is_some_and(|c| c.is_ascii_alphabetic())
        && scheme_chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'));
    // The authority ends at the first `/`, `?` or `#`; the userinfo ends at
    // its last `@`.
    let authority = rest.split(['/', '?', '#']).next()?;
    let host_port = authority.rsplit('@').next()?;
    let host_ok = !host_port.is_empty()
        && host_port
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_' | ':' | '[' | ']'));
    (scheme_ok && host_ok).then_some((scheme, host_port))
}

/// `host` of `host[:port]`; a bracketed IPv6 literal keeps its brackets.
fn host_only(host_port: &str) -> &str {
    if let Some(end) = host_port.find(']') {
        return &host_port[..=end];
    }
    host_port.split(':').next().unwrap_or(host_port)
}

/// An endpoint as an error names it. The only way to build one is from a URL,
/// and it keeps only the URL's [`endpoint_label`]: an [`crate::Error`] cannot
/// carry a path or a key into a log, whichever way it is printed.
#[derive(Clone, PartialEq, Eq)]
pub struct EndpointLabel(String);

impl EndpointLabel {
    /// The label of `url`.
    pub fn of(url: &str) -> Self {
        Self(endpoint_label(url))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl From<&str> for EndpointLabel {
    fn from(url: &str) -> Self {
        Self::of(url)
    }
}

impl From<String> for EndpointLabel {
    fn from(url: String) -> Self {
        Self::of(&url)
    }
}

impl From<&String> for EndpointLabel {
    fn from(url: &String) -> Self {
        Self::of(url)
    }
}

impl fmt::Display for EndpointLabel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl fmt::Debug for EndpointLabel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(&self.0, f)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A stand-in for a provider key. No label, host or error may contain it.
    const KEY: &str = "k3yK3yk3yK3yk3yK3yk3yK3y";

    #[test]
    fn a_label_is_the_scheme_and_the_host_and_nothing_else() {
        for (url, label) in [
            ("http://anvil-v:8545", "http://anvil-v:8545"),
            ("http://reth:8545/", "http://reth:8545"),
            (
                "https://rpc.hyperliquid.xyz/evm",
                "https://rpc.hyperliquid.xyz",
            ),
            ("wss://api.example/ws", "wss://api.example"),
            ("http://127.0.0.1:1", "http://127.0.0.1:1"),
            ("http://[::1]:8545/x", "http://[::1]:8545"),
            ("  https://rpc.example/v1  ", "https://rpc.example"),
        ] {
            assert_eq!(endpoint_label(url), label, "{url}");
        }
    }

    #[test]
    fn no_spelling_of_a_key_reaches_the_label() {
        for url in [
            format!("https://api.example/node/v1/eth/mainnet/{KEY}"),
            format!("https://api.example/{KEY}/evm?x=1"),
            format!("https://api.example/evm?apikey={KEY}"),
            format!("https://api.example?token={KEY}"),
            format!("https://api.example#{KEY}"),
            format!("https://{KEY}@api.example/evm"),
            format!("https://user:{KEY}@api.example:8443/evm"),
            format!("wss://api.example/ws/{KEY}"),
            format!("https://user@x:{KEY}@api.example/evm"),
        ] {
            let label = endpoint_label(&url);
            assert!(!label.contains(KEY), "{label}");
            assert!(
                label.starts_with("https://api.example") || label == "wss://api.example",
                "{label}"
            );
            assert!(!endpoint_host(&url).contains(KEY));
            assert_eq!(endpoint_host(&url), "api.example");
            assert!(
                !format!("{} {:?}", EndpointLabel::of(&url), EndpointLabel::of(&url)).contains(KEY)
            );
        }
    }

    #[test]
    fn a_value_that_is_not_a_url_is_never_echoed() {
        for value in [
            KEY.to_string(),
            format!("api.example/{KEY}"),
            format!("https://api.example {KEY}"),
            format!("https://api.example,{KEY}"),
            format!("ht tp://api.example/{KEY}"),
            format!("://{KEY}"),
            String::new(),
        ] {
            let label = endpoint_label(&value);
            assert!(!label.contains(KEY), "{value} -> {label}");
            assert!(!endpoint_host(&value).contains(KEY), "{value}");
        }
        assert_eq!(endpoint_label("not a url"), UNREADABLE_ENDPOINT);
        assert_eq!(endpoint_host("reth"), UNREADABLE_ENDPOINT);
    }

    #[test]
    fn the_host_drops_the_scheme_and_the_port() {
        assert_eq!(endpoint_host("http://reth:8545"), "reth");
        assert_eq!(
            endpoint_host("https://rpc.hyperliquid.xyz/evm"),
            "rpc.hyperliquid.xyz"
        );
        assert_eq!(endpoint_host("http://[::1]:8545"), "[::1]");
    }
}
