//! The `Host` rules shared by scry's HTTP listeners (the MCP endpoint and
//! the gallery). Each has its own allowlist of names; how a request names
//! its authority is checked the same way for both:
//!
//! - exactly one `Host` header, of visible ASCII;
//! - `host`, `host:port` or `[v6]` / `[v6]:port`, where a port, if there is
//!   a `:`, is 1 to 5 digits within `u16` (no sign, nothing after it);
//! - an absolute-form request target (`GET http://host:port/path`) must name
//!   the same authority as `Host`, spelled the same (case-insensitively).

use axum::http::{HeaderMap, Uri, header};

/// Split an authority into its host (brackets removed) and whether it was
/// bracketed, or `None` if it is malformed. See the module docs.
pub fn split_authority(authority: &str) -> Option<(&str, bool)> {
    let (host, port, bracketed) = if let Some(rest) = authority.strip_prefix('[') {
        let (host, port) = rest.split_once(']')?;
        (host, port, true)
    } else {
        match authority.find(':') {
            Some(i) => (&authority[..i], &authority[i..], false),
            None => (authority, "", false),
        }
    };
    if host.is_empty() {
        return None;
    }
    let port_ok = match port.strip_prefix(':') {
        None => port.is_empty(),
        Some(digits) => {
            !digits.is_empty()
                && digits.len() <= 5
                && digits.bytes().all(|b| b.is_ascii_digit())
                && digits.parse::<u16>().is_ok()
        }
    };
    port_ok.then_some((host, bracketed))
}

/// Check how `headers` and `uri` name the authority (see the module docs),
/// with `allowed` deciding whether the one `Host` value names this server.
/// `expected` describes the allowlist in errors.
pub fn check_host(
    headers: &HeaderMap,
    uri: &Uri,
    allowed: impl Fn(&str) -> bool,
    expected: &str,
) -> Result<(), String> {
    let mut hosts = headers.get_all(header::HOST).iter();
    let host = match (hosts.next(), hosts.next()) {
        (Some(h), None) => h,
        (None, _) => return Err("the Host header is missing".into()),
        (Some(_), Some(_)) => return Err("more than one Host header".into()),
    };
    let host = host
        .to_str()
        .map_err(|_| "the Host header is not visible ASCII".to_string())?;
    if !allowed(host) {
        return Err(format!("Host {host:?} is not {expected}"));
    }
    if let Some(authority) = uri.authority()
        && !authority.as_str().eq_ignore_ascii_case(host)
    {
        return Err(format!(
            "the request target names {:?} but Host is {host:?}",
            authority.as_str()
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn authorities() {
        for (a, want) in [
            ("localhost", Some(("localhost", false))),
            ("localhost:0", Some(("localhost", false))),
            ("localhost:65535", Some(("localhost", false))),
            ("[::1]", Some(("::1", true))),
            ("[::1]:8080", Some(("::1", true))),
        ] {
            assert_eq!(split_authority(a), want, "{a}");
        }
        for bad in [
            "",
            ":80",
            "[]:80",
            "localhost:",
            "localhost:65536",
            "localhost:99999",
            "localhost:123456",
            "localhost:+80",
            "localhost:80:80",
            "localhost: 80",
            "[::1]:",
            "[::1]x",
            "[::1",
        ] {
            assert_eq!(split_authority(bad), None, "{bad:?}");
        }
    }

    fn headers(pairs: &[(&'static str, &'static str)]) -> HeaderMap {
        let mut h = HeaderMap::new();
        for (k, v) in pairs {
            h.append(*k, v.parse().unwrap());
        }
        h
    }

    #[test]
    fn host_rules() {
        let any = |_: &str| true;
        let path: Uri = "/x".parse().unwrap();
        assert!(check_host(&headers(&[("host", "a")]), &path, any, "").is_ok());
        let err = check_host(&headers(&[]), &path, any, "").unwrap_err();
        assert!(err.contains("missing"), "{err}");
        let err =
            check_host(&headers(&[("host", "a"), ("host", "a")]), &path, any, "").unwrap_err();
        assert!(err.contains("more than one"), "{err}");
        let err = check_host(&headers(&[("host", "a")]), &path, |_| false, "allowed").unwrap_err();
        assert!(err.contains("is not allowed"), "{err}");
        let abs: Uri = "http://A:1/x".parse().unwrap();
        assert!(check_host(&headers(&[("host", "a:1")]), &abs, any, "").is_ok());
        for host in ["a", "a:2", "b:1"] {
            let mut h = HeaderMap::new();
            h.append("host", host.parse().unwrap());
            let err = check_host(&h, &abs, any, "").unwrap_err();
            assert!(err.contains("request target names"), "{host}: {err}");
        }
    }
}
