//! The cookies a fetched read is given, kept as a browser keeps them (RFC 6265, sections 5.2 to 5.4).
//!
//! A read that dropped them went wrong twice on a site that grants a session on a redirect: a single-use link answers
//! with a cookie and a redirect, the read followed the redirect without the cookie and landed on a sign-in page, and the
//! browser the run escalated to opened the link again after its token was spent and was denied (#1599). Kept, the read
//! follows the grant as a browser would, and the browser carries on with the session the read was given.

use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{Map, Value, json};
use url::Url;

/// One cookie as the store holds it (RFC 6265 section 5.3).
#[derive(Debug, Clone, PartialEq)]
pub struct Cookie {
    pub name: String,
    pub value: String,
    /// The host it was set for, or the domain it covers when `host_only` is false.
    pub domain: String,
    pub host_only: bool,
    pub path: String,
    pub secure: bool,
    pub http_only: bool,
    pub same_site: Option<SameSite>,
    pub partitioned: bool,
    /// Seconds since the epoch; `None` lasts the session.
    pub expires: Option<f64>,
    /// The address whose response set it, which names the scheme and the site a partitioned cookie is keyed to.
    pub set_by: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SameSite {
    Strict,
    Lax,
    None,
}

impl SameSite {
    fn cdp(self) -> &'static str {
        match self {
            SameSite::Strict => "Strict",
            SameSite::Lax => "Lax",
            SameSite::None => "None",
        }
    }
}

/// The cookies one read was given, shared by every request it makes.
#[derive(Default)]
pub struct Jar(Mutex<Vec<Cookie>>);

fn now() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0.0, |elapsed| elapsed.as_secs_f64())
}

/// Section 5.1.4's default-path: the request path up to, not including, its last `/`.
fn default_path(url: &Url) -> String {
    let path = url.path();
    match path.rfind('/') {
        Some(0) | None => "/".into(),
        Some(end) => path[..end].into(),
    }
}

/// Section 5.1.3: `host` is `domain` or a name under it, and an IP address matches only itself.
fn domain_matches(host: &str, domain: &str) -> bool {
    host == domain
        || (host.ends_with(domain)
            && host[..host.len() - domain.len()].ends_with('.')
            && host.parse::<std::net::IpAddr>().is_err()
            && !host.starts_with('['))
}

/// Section 5.1.4.
fn path_matches(request: &str, cookie: &str) -> bool {
    request == cookie
        || (request.starts_with(cookie) && (cookie.ends_with('/') || request[cookie.len()..].starts_with('/')))
}

/// A `Set-Cookie` value as section 5.2 parses it and 5.3 stores it, or `None` when the store ignores it.
fn parse(url: &Url, header: &str) -> Option<Cookie> {
    let host = url.host_str()?.to_ascii_lowercase();
    let (pair, attributes) = header.split_once(';').unwrap_or((header, ""));
    let (name, value) = pair.split_once('=')?;
    let (name, value) = (name.trim(), value.trim());
    if name.is_empty() {
        return None;
    }
    let mut cookie = Cookie {
        name: name.into(),
        value: value.into(),
        domain: host.clone(),
        host_only: true,
        path: default_path(url),
        secure: false,
        http_only: false,
        same_site: None,
        partitioned: false,
        expires: None,
        set_by: url.to_string(),
    };
    let (mut max_age, mut expires, mut domain) = (None, None, None);
    for attribute in attributes.split(';') {
        let (key, value) = attribute.split_once('=').unwrap_or((attribute, ""));
        let value = value.trim();
        match key.trim().to_ascii_lowercase().as_str() {
            "expires" => {
                expires = httpdate::parse_http_date(value)
                    .ok()
                    .and_then(|at| at.duration_since(UNIX_EPOCH).ok())
                    .map(|at| at.as_secs_f64())
                    .or(expires);
            }
            "max-age" if value.starts_with(|c: char| c.is_ascii_digit() || c == '-') => {
                // Section 5.2.2: zero or less expires the cookie at once.
                max_age =
                    value.parse::<i64>().ok().map(|seconds| if seconds <= 0 { 0.0 } else { now() + seconds as f64 });
            }
            "domain" if !value.is_empty() => domain = Some(value.trim_start_matches('.').to_ascii_lowercase()),
            "path" => cookie.path = if value.starts_with('/') { value.into() } else { default_path(url) },
            "secure" => cookie.secure = true,
            "httponly" => cookie.http_only = true,
            "samesite" => {
                cookie.same_site = match value.to_ascii_lowercase().as_str() {
                    "strict" => Some(SameSite::Strict),
                    "lax" => Some(SameSite::Lax),
                    "none" => Some(SameSite::None),
                    _ => None,
                };
            }
            "partitioned" => cookie.partitioned = true,
            _ => {}
        }
    }
    cookie.expires = max_age.or(expires);
    if let Some(domain) = domain {
        // Section 5.3 step 5: a public suffix covers no other host, so a site cannot set a cookie for every site under
        // it; the host that is itself the suffix keeps it as its own.
        if psl::suffix_str(&domain) == Some(domain.as_str()) {
            if domain != host {
                return None;
            }
        } else if !domain_matches(&host, &domain) {
            return None;
        } else {
            cookie.domain = domain;
            cookie.host_only = false;
        }
    }
    let https = url.scheme() == "https";
    // RFC 6265bis: a secure cookie, and the prefixes that promise one, come only from a secure origin.
    if (cookie.secure && !https)
        || (cookie.name.starts_with("__Secure-") && !cookie.secure)
        || (cookie.name.starts_with("__Host-") && !(cookie.secure && cookie.host_only && cookie.path == "/"))
    {
        return None;
    }
    Some(cookie)
}

impl Jar {
    /// Keeps what a response to `url` set, as each `Set-Cookie` header says.
    pub fn store<'a>(&self, url: &str, headers: impl IntoIterator<Item = &'a str>) {
        let Ok(url) = Url::parse(url) else { return };
        let https = url.scheme() == "https";
        let mut cookies = self.0.lock().unwrap();
        for header in headers {
            let Some(cookie) = parse(&url, header) else { continue };
            // RFC 6265bis section 5.7 step 16, strict secure cookies: a response over plain HTTP neither replaces nor
            // deletes a Secure cookie of the same name whose scope overlaps its own, since anyone on that network can
            // write it, and a read that let it would hand an attacker's session to every later HTTPS request and to
            // the browser the run escalates to.
            if !https
                && cookies.iter().any(|kept| {
                    kept.secure
                        && kept.name == cookie.name
                        && (domain_matches(&kept.domain, &cookie.domain)
                            || domain_matches(&cookie.domain, &kept.domain))
                        && path_matches(&cookie.path, &kept.path)
                })
            {
                continue;
            }
            cookies
                .retain(|kept| !(kept.name == cookie.name && kept.domain == cookie.domain && kept.path == cookie.path));
            if cookie.expires.is_none_or(|at| at > now()) {
                cookies.push(cookie);
            }
        }
    }

    /// The `Cookie` header a request to `url` carries (section 5.4), longer paths first.
    pub fn header(&self, url: &str) -> Option<String> {
        let url = Url::parse(url).ok()?;
        let host = url.host_str()?.to_ascii_lowercase();
        let https = url.scheme() == "https";
        let now = now();
        let cookies = self.0.lock().unwrap();
        let mut sent: Vec<&Cookie> = cookies
            .iter()
            .filter(|cookie| {
                (if cookie.host_only { host == cookie.domain } else { domain_matches(&host, &cookie.domain) })
                    && path_matches(url.path(), &cookie.path)
                    && (https || !cookie.secure)
                    && cookie.expires.is_none_or(|at| at > now)
            })
            .collect();
        sent.sort_by_key(|cookie| std::cmp::Reverse(cookie.path.len()));
        (!sent.is_empty()).then(|| {
            sent.iter().map(|cookie| format!("{}={}", cookie.name, cookie.value)).collect::<Vec<_>>().join("; ")
        })
    }

    pub fn cookies(&self) -> Vec<Cookie> {
        let now = now();
        self.0.lock().unwrap().iter().filter(|cookie| cookie.expires.is_none_or(|at| at > now)).cloned().collect()
    }
}

impl Cookie {
    /// The cookie as CDP's `Storage.setCookies` takes it, set as the response that gave it would have set it.
    pub fn cdp(&self) -> Value {
        let mut param = Map::new();
        param.insert("name".into(), self.name.clone().into());
        param.insert("value".into(), self.value.clone().into());
        let scheme = Url::parse(&self.set_by).map_or_else(|_| "https".to_string(), |url| url.scheme().to_string());
        if self.host_only {
            // Given an address and no domain, Chrome keeps the cookie for that host alone.
            param.insert("url".into(), format!("{scheme}://{}/", self.domain).into());
        } else {
            param.insert("domain".into(), format!(".{}", self.domain).into());
        }
        param.insert("path".into(), self.path.clone().into());
        param.insert("secure".into(), self.secure.into());
        param.insert("httpOnly".into(), self.http_only.into());
        if let Some(same_site) = self.same_site {
            param.insert("sameSite".into(), same_site.cdp().into());
        }
        if let Some(expires) = self.expires {
            param.insert("expires".into(), expires.into());
        }
        // A partitioned cookie a top-level page was given is keyed to that page's own site, which is where the browser
        // opens it.
        if self.partitioned
            && let Some(site) = fastbrowse_core::origins::site_of(&self.set_by)
        {
            param.insert(
                "partitionKey".into(),
                json!({"topLevelSite": format!("{scheme}://{site}"), "hasCrossSiteAncestor": false}),
            );
        }
        Value::Object(param)
    }
}
