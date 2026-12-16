//! Proxy-URL parsing shared by the browser-wide and the per-context proxy.
//!
//! Chrome's `Target.createBrowserContext` `proxyServer` field ignores any
//! userinfo in the URL, so credentials are split out here for the
//! interception auth handler (`Fetch.authRequired`) and the returned
//! `server` string is userinfo-free.

use percent_encoding::percent_decode_str;

/// A proxy split into the CDP `proxyServer` string (no credentials) and the
/// optional auth credentials answered separately via `Fetch.authRequired`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ParsedProxy {
    /// `scheme://host:port` with any userinfo stripped.
    pub server: String,
    /// `(user, pass)` when the URL carried userinfo; else `None`.
    pub credentials: Option<(String, String)>,
}

/// The form of a proxy URL, which ends every reason for rejecting one.
const PROXY_URL_FORM: &str = "expected scheme://[user[:pass]@]host:port";

/// Parse `scheme://[user[:pass]@]host:port[/...]` into a [`ParsedProxy`].
///
/// Userinfo is percent-decoded before being returned as credentials — Chrome
/// and upstream proxies expect the literal username/password, not the
/// percent-encoded form `url::Url` reports (e.g. a password containing `@`
/// or `:` round-trips through the URL as `%40`/`%3A`).
///
/// `socks4`/`socks5` URLs with no explicit port default to `1080` (the
/// conventional SOCKS port; [`url::Url::port_or_known_default`] has no
/// built-in default for these schemes).
///
/// # Errors
///
/// Returns why, if the URL is unparseable or lacks a host or port. The
/// reason never quotes `url`: in a string that doesn't parse, a password can
/// sit anywhere (`host:port:user:pass`, or an unencoded `/` in it), so no
/// redaction could be sure to find it.
pub(crate) fn split_proxy_url(url: &str) -> Result<ParsedProxy, String> {
    let scheme_hint = if url.contains("://") {
        ""
    } else {
        " (it lacks a scheme such as http://)"
    };
    let u = url::Url::parse(url)
        .map_err(|e| format!("invalid proxy URL{scheme_hint}: {e}; {PROXY_URL_FORM}"))?;
    let host = u
        .host_str()
        .filter(|h| !h.is_empty())
        .ok_or_else(|| format!("the proxy URL lacks a host{scheme_hint}; {PROXY_URL_FORM}"))?;
    let port = match u.port_or_known_default() {
        Some(port) => port,
        // `url` only knows well-known ports for schemes it recognizes as
        // "special" (http/https/ws/wss/ftp/file); socks4/socks5 fall through
        // to `None` even though SOCKS has a de facto standard port.
        None if matches!(u.scheme(), "socks4" | "socks5") => 1080,
        None => {
            return Err(format!(
                "the proxy URL {}://{host} lacks a port; {PROXY_URL_FORM}",
                u.scheme()
            ));
        }
    };
    let credentials = if u.username().is_empty() {
        None
    } else {
        Some((
            percent_decode_str(u.username())
                .decode_utf8_lossy()
                .into_owned(),
            percent_decode_str(u.password().unwrap_or_default())
                .decode_utf8_lossy()
                .into_owned(),
        ))
    };
    Ok(ParsedProxy {
        server: format!("{}://{}:{}", u.scheme(), host, port),
        credentials,
    })
}

/// A proxy's credentials, whose `Debug` shows the user but not the
/// password, so a [`crate::Browser`] printed with `{:?}` keeps the password
/// out of logs.
#[cfg(feature = "interception")]
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct ProxyCredentials {
    pub(crate) user: String,
    pub(crate) password: String,
}

#[cfg(feature = "interception")]
impl From<(String, String)> for ProxyCredentials {
    /// From `(user, password)`.
    fn from((user, password): (String, String)) -> Self {
        Self { user, password }
    }
}

#[cfg(feature = "interception")]
impl std::fmt::Debug for ProxyCredentials {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProxyCredentials")
            .field("user", &self.user)
            .field("password", &"<redacted>")
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(feature = "interception")]
    #[test]
    fn proxy_credentials_debug_hides_the_password() {
        let creds = ProxyCredentials::from(("bob".to_string(), "s3cret".to_string()));
        let printed = format!("{creds:?}");
        assert!(
            printed.contains("bob") && !printed.contains("s3cret"),
            "{printed}"
        );
    }

    #[test]
    fn splits_userinfo_from_server() {
        let p = split_proxy_url("http://bob:s3cret@proxy.example:8080").unwrap();
        assert_eq!(p.server, "http://proxy.example:8080");
        assert_eq!(p.credentials, Some(("bob".into(), "s3cret".into())));
    }

    #[test]
    fn no_userinfo_yields_no_credentials() {
        let p = split_proxy_url("http://proxy.example:8080").unwrap();
        assert_eq!(p.server, "http://proxy.example:8080");
        assert_eq!(p.credentials, None);
    }

    #[test]
    fn fills_default_port_from_scheme() {
        let p = split_proxy_url("http://proxy.example").unwrap();
        assert_eq!(p.server, "http://proxy.example:80");
    }

    #[test]
    fn username_without_password_yields_empty_pass() {
        let p = split_proxy_url("http://bob@proxy.example:8080").unwrap();
        assert_eq!(p.credentials, Some(("bob".into(), String::new())));
    }

    #[test]
    fn missing_host_is_an_error() {
        assert!(split_proxy_url("http://").is_err());
    }

    #[test]
    fn unparseable_is_an_error() {
        assert!(split_proxy_url("not a url").is_err());
    }

    #[test]
    fn splits_percent_encoded_userinfo() {
        let p = split_proxy_url("http://bob:p%40ss%3Aword@proxy.example:8080").unwrap();
        assert_eq!(p.server, "http://proxy.example:8080");
        assert_eq!(p.credentials, Some(("bob".into(), "p@ss:word".into())));
    }

    #[test]
    fn socks5_defaults_to_1080() {
        let p = split_proxy_url("socks5://host").unwrap();
        assert_eq!(p.server, "socks5://host:1080");
    }

    #[test]
    fn socks4_defaults_to_1080() {
        let p = split_proxy_url("socks4://host").unwrap();
        assert_eq!(p.server, "socks4://host:1080");
    }

    #[test]
    fn explicit_port_overrides_socks_default() {
        let p = split_proxy_url("socks5://host:9999").unwrap();
        assert_eq!(p.server, "socks5://host:9999");
    }

    #[test]
    fn reasons_never_contain_the_password() {
        for url in [
            // Lacks a host, with userinfo carrying a password.
            "http://bob:s3cret@",
            // Lacks a port, on a non-SOCKS scheme that has no known default.
            "ftp2://bob:s3cret@host",
            // Lacks a scheme: `url` reads `bob` as the scheme.
            "bob:s3cret@proxy.example:8080",
            // A vendor's `host:port:user:pass`, which has no `@`.
            "http://proxy.example:8080:bob:s3cret",
            "proxy.example:8080:bob:s3cret",
            // An unencoded `/` ends the authority before the `@`.
            "http://bob:s3/cret@proxy.example:8080",
        ] {
            let Err(reason) = split_proxy_url(url) else {
                panic!("{url} parsed");
            };
            assert!(
                !reason.contains("cret"),
                "{url}: the password leaked: {reason}"
            );
            assert!(reason.contains(PROXY_URL_FORM), "{url}: {reason}");
        }
    }

    #[test]
    fn a_reason_says_when_the_scheme_is_missing() {
        let reason = split_proxy_url("proxy.example:8080").unwrap_err();
        assert!(reason.contains("lacks a scheme"), "{reason}");
        let reason = split_proxy_url("http://").unwrap_err();
        assert!(!reason.contains("lacks a scheme"), "{reason}");
    }
}
