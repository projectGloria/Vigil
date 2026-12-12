//! HTTP cookie representation and header formatting.

/// A single HTTP cookie captured from WebView2.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StoredCookie {
    pub domain: String,
    pub include_subdomains: bool,
    pub path: String,
    pub secure: bool,
    pub expires: i64,
    pub name: String,
    pub value: String,
}

/// Formats cookies as an HTTP `Cookie` request header value (`name=value; ...`).
pub fn to_cookie_header(cookies: &[StoredCookie]) -> String {
    let mut out = String::new();
    for c in cookies {
        if c.name.is_empty() {
            continue;
        }
        if !out.is_empty() {
            out.push_str("; ");
        }
        out.push_str(&c.name);
        out.push('=');
        out.push_str(&c.value);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_cookie_header() {
        let cookies = vec![
            StoredCookie {
                domain: ".twitch.tv".into(),
                include_subdomains: true,
                path: "/".into(),
                secure: true,
                expires: 1_900_000_000,
                name: "auth-token".into(),
                value: "tok123".into(),
            },
            StoredCookie {
                domain: "www.twitch.tv".into(),
                include_subdomains: false,
                path: "/".into(),
                secure: false,
                expires: 0,
                name: "login".into(),
                value: "nihil".into(),
            },
        ];
        assert_eq!(to_cookie_header(&cookies), "auth-token=tok123; login=nihil");
    }
}
