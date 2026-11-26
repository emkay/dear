//! Fetching and parsing RSS / Atom / JSON feeds.

use std::time::Duration;

use std::io::Read;

use anyhow::{Context, Result, bail};

use crate::model::NewEntry;

#[derive(Debug, Clone, PartialEq)]
pub struct ParsedFeed {
    pub title: Option<String>,
    pub entries: Vec<NewEntry>,
}

/// What to fetch, with the validators from the last successful fetch so the
/// server can answer "not modified".
#[derive(Debug, Clone, Copy, Default)]
pub struct Request<'a> {
    pub url: &'a str,
    pub etag: Option<&'a str>,
    pub last_modified: Option<&'a str>,
    /// Set for an article page rather than a feed (see [`PagePolicy`]).
    pub page: Option<PagePolicy>,
}

/// How an article page (a URL from an untrusted feed) is fetched: with an
/// HTML `Accept`, only redirects within its own host, at most [`PAGE_MAX`]
/// bytes (the rest is ignored), and never to a private, loopback or
/// link-local address unless `allow_private` (the feed itself lives on that
/// host). Otherwise a feed could make dear send requests into the user's
/// network.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PagePolicy {
    pub allow_private: bool,
}

/// How much of an article page is read; metadata lives in `<head>`.
pub const PAGE_MAX: u64 = 2 * 1024 * 1024;
const PAGE_ACCEPT: &str = "text/html,application/xhtml+xml;q=0.9,*/*;q=0.5";

/// The outcome of a fetch that reached the server. `B` is the body: raw bytes
/// from a [`Fetcher`], or a [`ParsedFeed`] once parsed.
#[derive(Debug, Clone, PartialEq)]
pub enum Status<B> {
    Ok {
        body: B,
        etag: Option<String>,
        last_modified: Option<String>,
    },
    /// 304: unchanged since the validators we sent.
    NotModified,
    /// 410: the feed was removed for good.
    Gone,
    /// 429 / 503: come back later, no sooner than `retry_after` if given.
    Throttled { retry_after: Option<Duration> },
}

#[derive(Debug, Clone, PartialEq)]
pub struct Response<B> {
    pub status: Status<B>,
    /// URL the response came from, after redirects.
    pub url: String,
    /// Every redirect followed was permanent (301 / 308), so the feed should
    /// be updated to `url`. True when there were no redirects.
    pub permanent: bool,
}

impl<B> Response<B> {
    /// A plain 200 response from `url`, for fetchers that aren't HTTP.
    pub fn ok(url: &str, body: B) -> Self {
        Self {
            status: Status::Ok {
                body,
                etag: None,
                last_modified: None,
            },
            url: url.to_string(),
            permanent: true,
        }
    }

    /// The new URL if the feed moved permanently.
    pub fn moved_to(&self, requested: &str) -> Option<&str> {
        (self.permanent && self.url != requested).then_some(self.url.as_str())
    }

    /// Convert the body, e.g. parse it.
    pub fn try_map<C>(self, f: impl FnOnce(B, &str) -> Result<C>) -> Result<Response<C>> {
        let status = match self.status {
            Status::Ok {
                body,
                etag,
                last_modified,
            } => Status::Ok {
                body: f(body, &self.url)?,
                etag,
                last_modified,
            },
            Status::NotModified => Status::NotModified,
            Status::Gone => Status::Gone,
            Status::Throttled { retry_after } => Status::Throttled { retry_after },
        };
        Ok(Response {
            status,
            url: self.url,
            permanent: self.permanent,
        })
    }
}

/// Source of feeds. Abstracted so tests (and plugins in the future) can
/// supply feeds without hitting the network. Network failures and
/// unexpected HTTP statuses are errors.
pub trait Fetcher: Send + Sync {
    fn fetch(&self, request: &Request<'_>) -> Result<Response<Vec<u8>>>;
}

/// `dear/<version>`, plus the project URL once `Cargo.toml` has one, so feed
/// hosts can tell what is fetching and where to find out more.
pub fn user_agent() -> String {
    let version = env!("CARGO_PKG_VERSION");
    match env!("CARGO_PKG_REPOSITORY") {
        "" => format!("dear/{version}"),
        repo => format!("dear/{version} (+{repo})"),
    }
}

const ACCEPT: &str = "application/rss+xml, application/atom+xml, application/feed+json, \
     application/xml;q=0.9, text/xml;q=0.9, */*;q=0.8";
const MAX_BODY: u64 = 32 * 1024 * 1024;
const MAX_REDIRECTS: usize = 10;
/// Cap on how long a server can ask us to wait.
const MAX_RETRY_AFTER: Duration = Duration::from_secs(7 * 24 * 60 * 60);

pub struct HttpFetcher {
    agent: ureq::Agent,
    /// Same, but refuses to connect to non-public addresses (for pages).
    public_agent: ureq::Agent,
}

impl HttpFetcher {
    pub fn new(timeout: Duration) -> Self {
        let config = ureq::Agent::config_builder()
            .timeout_global(Some(timeout))
            .user_agent(user_agent())
            .accept(ACCEPT)
            // Statuses and redirects are handled below, so we can see 304,
            // 410, 429 and whether a redirect was permanent.
            .http_status_as_error(false)
            .max_redirects(0)
            .build();
        let public_agent = ureq::Agent::with_parts(
            config.clone(),
            ureq::unversioned::transport::DefaultConnector::default(),
            PublicOnly(ureq::unversioned::resolver::DefaultResolver::default()),
        );
        Self {
            agent: config.into(),
            public_agent,
        }
    }
}

/// A resolver that drops non-public addresses, so the connection can only go
/// to the public internet. Checking resolved addresses (not the URL) also
/// covers hostnames pointing at private IPs and DNS rebinding, since ureq
/// connects only to what the resolver returns. (ureq's resolver API is
/// "unversioned"; Cargo.lock pins the version.)
#[derive(Debug)]
struct PublicOnly(ureq::unversioned::resolver::DefaultResolver);

impl ureq::unversioned::resolver::Resolver for PublicOnly {
    fn resolve(
        &self,
        uri: &ureq::http::Uri,
        config: &ureq::config::Config,
        timeout: ureq::unversioned::transport::NextTimeout,
    ) -> Result<ureq::unversioned::resolver::ResolvedSocketAddrs, ureq::Error> {
        let all = self.0.resolve(uri, config, timeout)?;
        let mut public = self.empty();
        for addr in all.iter().filter(|a| is_public(a.ip())) {
            public.push(*addr);
        }
        if public.is_empty() {
            return Err(ureq::Error::Other(
                format!("refusing to connect to a private address for {uri}").into(),
            ));
        }
        Ok(public)
    }
}

/// Whether `ip` is on the public internet (not loopback, private, link-local,
/// carrier-grade NAT, multicast, documentation or otherwise reserved).
pub fn is_public(ip: std::net::IpAddr) -> bool {
    use std::net::IpAddr;
    match ip {
        IpAddr::V4(v4) => {
            let [a, b, ..] = v4.octets();
            !(v4.is_private()
                || v4.is_loopback()
                || v4.is_link_local()
                || v4.is_unspecified()
                || v4.is_broadcast()
                || v4.is_documentation()
                || v4.is_multicast()
                || a == 0
                || (a == 100 && (64..128).contains(&b)) // carrier-grade NAT
                || (a == 198 && (18..20).contains(&b)) // benchmarking
                || a >= 240) // reserved
        }
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return is_public(IpAddr::V4(v4));
            }
            let first = v6.segments()[0];
            !(v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                || (first & 0xfe00) == 0xfc00 // unique local
                || (first & 0xffc0) == 0xfe80 // link-local
                || first == 0x2001 && v6.segments()[1] == 0x0db8) // documentation
        }
    }
}

/// Parse `Retry-After`: delay in seconds, or an HTTP date.
fn retry_after(value: &str, now: chrono::DateTime<chrono::Utc>) -> Option<Duration> {
    let value = value.trim();
    let delay = match value.parse::<u64>() {
        Ok(secs) => Duration::from_secs(secs),
        Err(_) => {
            let at = chrono::DateTime::parse_from_rfc2822(value).ok()?;
            (at.with_timezone(&chrono::Utc) - now)
                .to_std()
                .unwrap_or_default()
        }
    };
    Some(delay.min(MAX_RETRY_AFTER))
}

impl Fetcher for HttpFetcher {
    fn fetch(&self, request: &Request<'_>) -> Result<Response<Vec<u8>>> {
        let mut url = url::Url::parse(request.url)
            .with_context(|| format!("invalid feed URL {:?}", request.url))?;
        let home = url.host_str().map(str::to_ascii_lowercase);
        let agent = match request.page {
            Some(PagePolicy {
                allow_private: false,
            }) => &self.public_agent,
            _ => &self.agent,
        };
        let mut permanent = true;
        for hop in 0..=MAX_REDIRECTS {
            if !matches!(url.scheme(), "http" | "https") {
                bail!("refusing to fetch {url}: only http(s) is supported");
            }
            // A page may not redirect to another host: the per-host limits
            // apply to the host we queued it under.
            if request.page.is_some() && url.host_str().map(str::to_ascii_lowercase) != home {
                bail!("not following a page redirect to another host ({url})");
            }
            let mut req = agent.get(url.as_str());
            if request.page.is_some() {
                req = req.header("Accept", PAGE_ACCEPT);
            }
            // Validators belong to the stored URL, so only send them there.
            if hop == 0 {
                if let Some(etag) = request.etag {
                    req = req.header("If-None-Match", etag);
                }
                if let Some(lm) = request.last_modified {
                    req = req.header("If-Modified-Since", lm);
                }
            }
            let mut resp = req.call().with_context(|| format!("GET {url}"))?;
            let header = |name: &str| {
                resp.headers()
                    .get(name)
                    .and_then(|v| v.to_str().ok())
                    .map(str::to_string)
            };
            let code = resp.status().as_u16();
            let status = match code {
                200..=299 => Status::Ok {
                    etag: header("etag"),
                    last_modified: header("last-modified"),
                    body: if request.page.is_some() {
                        // Only the start of a page matters; ignore the rest.
                        let mut body = Vec::new();
                        resp.body_mut()
                            .as_reader()
                            .take(PAGE_MAX)
                            .read_to_end(&mut body)
                            .with_context(|| format!("reading {url}"))?;
                        body
                    } else {
                        resp.body_mut()
                            .with_config()
                            .limit(MAX_BODY)
                            .read_to_vec()
                            .with_context(|| format!("reading {url}"))?
                    },
                },
                304 => Status::NotModified,
                410 => Status::Gone,
                429 | 503 => Status::Throttled {
                    retry_after: header("retry-after")
                        .and_then(|v| retry_after(&v, chrono::Utc::now())),
                },
                301 | 302 | 303 | 307 | 308 => {
                    let location = header("location")
                        .with_context(|| format!("HTTP {code} from {url} without a Location"))?;
                    permanent &= matches!(code, 301 | 308);
                    url = url
                        .join(&location)
                        .with_context(|| format!("bad redirect to {location:?}"))?;
                    continue;
                }
                _ => bail!("HTTP {code} from {url}"),
            };
            return Ok(Response {
                status,
                url: url.into(),
                permanent,
            });
        }
        bail!("too many redirects fetching {}", request.url)
    }
}

/// Whether `link` is an http(s) URL: the only kind dear fetches or hands to
/// the system's URL opener.
pub fn is_web_url(link: &str) -> bool {
    let lower = link.to_ascii_lowercase();
    ["http://", "https://"].iter().any(|scheme| {
        lower
            .strip_prefix(scheme)
            .is_some_and(|rest| !rest.is_empty())
    })
}

/// Make untrusted single-line text safe to store and print: control
/// characters (including terminal escape sequences' ESC) are removed, and
/// line breaks and tabs become spaces.
pub fn clean_line(s: &str) -> String {
    let cleaned: String = s
        .chars()
        .filter_map(|c| match c {
            '\n' | '\r' | '\t' => Some(' '),
            c if c.is_control() || is_invisible_format(c) => None,
            c => Some(c),
        })
        .collect();
    cleaned.trim().to_string()
}

/// Invisible formatting characters that can disguise text: bidirectional
/// overrides and isolates (which can make "gpj.exe" display as "exe.jpg"),
/// zero-width characters, and the byte-order mark.
fn is_invisible_format(c: char) -> bool {
    matches!(c,
        '\u{00AD}' | '\u{061C}' | '\u{180E}'
        | '\u{200B}'..='\u{200F}'
        | '\u{202A}'..='\u{202E}'
        | '\u{2060}'..='\u{2064}'
        | '\u{2066}'..='\u{206F}'
        | '\u{FEFF}')
}

/// Parse a feed fetched from `url`. The URL resolves relative links and
/// gives entries without a guid or link a stable id (otherwise feed-rs
/// generates a random one, and the entry would look new on every refresh).
/// Tag names from feed categories: the label if there is one, else the
/// term; hierarchical terms ("Tech/Rust") give their last part. Overlong or
/// purely numeric values (ids, not names) are skipped.
fn categories(cats: &[feed_rs::model::Category]) -> Vec<String> {
    // A feed could send thousands; only the first few are useful tags.
    let names: Vec<String> = cats
        .iter()
        .take(MAX_CATEGORIES * 2)
        .filter_map(|c| {
            let raw = c.label.as_deref().unwrap_or(&c.term);
            let last = raw.rsplit('/').find(|p| !p.trim().is_empty())?;
            let name = clean_line(last);
            let numeric = name.chars().all(|ch| ch.is_ascii_digit());
            (name.chars().count() <= 40 && !numeric).then_some(name)
        })
        .collect();
    let mut tags = crate::model::parse_tags(&names.join(","));
    tags.truncate(MAX_CATEGORIES);
    tags
}

/// Categories kept per entry.
pub const MAX_CATEGORIES: usize = 20;

pub fn parse(bytes: &[u8], url: &str) -> Result<ParsedFeed> {
    // feed-rs rejects the whole feed if the base isn't an absolute URL.
    let base = url::Url::parse(url).ok().map(|_| url);
    let feed = feed_rs::parser::Builder::new()
        .base_uri(base)
        .build()
        .parse(bytes)
        .context("parsing feed")?;
    let entries = feed
        .entries
        .into_iter()
        .map(|e| {
            let link = e.links.first().map(|l| clean_line(&l.href));
            let content = e
                .content
                .and_then(|c| c.body)
                .or_else(|| e.summary.map(|s| s.content))
                .unwrap_or_default();
            NewEntry {
                // feed-rs always fills in an id (from the guid, or generated).
                guid: e.id,
                title: e
                    .title
                    .map(|t| clean_line(&t.content))
                    .filter(|t| !t.is_empty())
                    .unwrap_or_else(|| "(untitled)".into()),
                link,
                author: e
                    .authors
                    .first()
                    .and_then(|a| a.name.as_deref().map(clean_line)),
                published: e.published.or(e.updated),
                content,
                categories: categories(&e.categories),
                terms: Vec::new(), // counted by the fetch worker
            }
        })
        .collect();
    Ok(ParsedFeed {
        title: feed
            .title
            .map(|t| clean_line(&t.content))
            .filter(|t| !t.is_empty()),
        entries,
    })
}

#[cfg(test)]
pub(crate) const TEST_URL: &str = "https://example.com/rss";

#[cfg(test)]
pub(crate) const SAMPLE_RSS: &str = r#"<?xml version="1.0"?>
<rss version="2.0"><channel>
  <title>Sample Feed</title>
  <link>https://example.com</link>
  <item>
    <title>First post</title>
    <link>https://example.com/1?utm_source=rss&amp;id=1</link>
    <guid>post-1</guid>
    <pubDate>Mon, 02 Nov 2026 10:00:00 GMT</pubDate>
    <description>&lt;p&gt;Hello &lt;b&gt;world&lt;/b&gt;&lt;/p&gt;</description>
  </item>
  <item>
    <title>Second post</title>
    <link>https://example.com/2</link>
    <description>Plain text</description>
  </item>
</channel></rss>"#;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_rss() {
        let f = parse(SAMPLE_RSS.as_bytes(), TEST_URL).unwrap();
        assert_eq!(f.title.as_deref(), Some("Sample Feed"));
        assert_eq!(f.entries.len(), 2);
        let e = &f.entries[0];
        assert_eq!(e.guid, "post-1");
        assert_eq!(e.title, "First post");
        assert!(e.content.contains("<b>world</b>"));
        assert!(e.published.is_some());
        // no explicit guid: feed-rs generates a stable id
        assert!(!f.entries[1].guid.is_empty());
    }

    #[test]
    fn parses_atom() {
        let atom = r#"<?xml version="1.0" encoding="utf-8"?>
        <feed xmlns="http://www.w3.org/2005/Atom">
          <title>Atom</title><id>urn:x</id><updated>2026-01-01T00:00:00Z</updated>
          <entry><title>A</title><id>urn:a</id><updated>2026-01-01T00:00:00Z</updated>
            <content type="html">&lt;i&gt;x&lt;/i&gt;</content></entry>
        </feed>"#;
        let f = parse(atom.as_bytes(), TEST_URL).unwrap();
        assert_eq!(f.entries[0].guid, "urn:a");
        assert_eq!(f.entries[0].content, "<i>x</i>");
    }

    #[test]
    fn strips_control_characters() {
        assert_eq!(clean_line("a\x1b]0;pwned\x07b\n c\t"), "a]0;pwnedb  c");
        let rss = "<rss version=\"2.0\"><channel><title>T&#x1b;[2J</title>\
            <item><title>x&#x1b;[31my</title><link>https://e/&#x7;1</link>\
            <author>a&#x9;b</author></item></channel></rss>";
        let f = parse(rss.as_bytes(), TEST_URL).unwrap();
        assert_eq!(f.title.as_deref(), Some("T[2J"));
        let e = &f.entries[0];
        assert_eq!(e.title, "x[31my");
        // feed-rs percent-encodes links; either way no control characters remain.
        assert!(!e.link.as_deref().unwrap().contains(char::is_control));
        assert_eq!(e.author.as_deref(), Some("a b"));
    }

    #[test]
    fn stable_ids_and_relative_links() {
        let rss = "<rss version=\"2.0\"><channel><title>t</title>\
            <item><title>No guid or link</title></item>\
            <item><title>Relative</title><link>/posts/1</link></item></channel></rss>";
        let a = parse(rss.as_bytes(), TEST_URL).unwrap();
        let b = parse(rss.as_bytes(), TEST_URL).unwrap();
        assert_eq!(
            a.entries[0].guid, b.entries[0].guid,
            "same id on every fetch"
        );
        assert_eq!(
            a.entries[1].link.as_deref(),
            Some("https://example.com/posts/1")
        );
        // A stored URL that isn't absolute must not break parsing.
        assert!(parse(rss.as_bytes(), "not a url").is_ok());
    }

    /// A tiny HTTP/1.1 server on localhost. Returns its base URL and the raw
    /// requests it has received. Each connection serves one request.
    fn serve(
        route: fn(path: &str, request: &str) -> String,
    ) -> (String, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let log = std::sync::Arc::clone(&seen);
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let mut stream = stream.unwrap();
                let mut buf = Vec::new();
                let mut chunk = [0; 1024];
                while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
                    let n = stream.read(&mut chunk).unwrap();
                    if n == 0 {
                        break;
                    }
                    buf.extend_from_slice(&chunk[..n]);
                }
                let request = String::from_utf8_lossy(&buf).to_string();
                let path = request.split_whitespace().nth(1).unwrap_or("/").to_string();
                log.lock().unwrap().push(request.clone());
                let _ = stream.write_all(route(&path, &request).as_bytes());
            }
        });
        (base, seen)
    }

    fn http(status: &str, headers: &str, body: &str) -> String {
        format!(
            "HTTP/1.1 {status}\r\n{headers}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
    }

    fn routes(path: &str, request: &str) -> String {
        match path {
            // Header names are case-insensitive (ureq sends them lowercase).
            "/feed"
                if request
                    .to_ascii_lowercase()
                    .contains("if-none-match: \"v1\"") =>
            {
                http("304 Not Modified", "", "")
            }
            "/feed" => http(
                "200 OK",
                "ETag: \"v1\"\r\nLast-Modified: Mon, 02 Nov 2026 10:00:00 GMT\r\n",
                SAMPLE_RSS,
            ),
            "/moved" => http("301 Moved Permanently", "Location: /feed\r\n", ""),
            "/temp" => http("302 Found", "Location: /feed\r\n", ""),
            "/chain" => http("308 Permanent Redirect", "Location: /temp\r\n", ""),
            "/gone" => http("410 Gone", "", ""),
            "/elsewhere" => http("302 Found", "Location: http://localhost:9/x\r\n", ""),
            "/busy" => http("429 Too Many Requests", "Retry-After: 120\r\n", ""),
            "/loop" => http("301 Moved Permanently", "Location: /loop\r\n", ""),
            "/file" => http(
                "301 Moved Permanently",
                "Location: file:///etc/passwd\r\n",
                "",
            ),
            _ => http("500 Internal Server Error", "", ""),
        }
    }

    #[test]
    fn http_fetcher_statuses_and_headers() {
        let (base, seen) = serve(routes);
        let fetcher = HttpFetcher::new(Duration::from_secs(5));
        let get = |path: &str, etag: Option<&str>| {
            let url = format!("{base}{path}");
            fetcher.fetch(&Request {
                url: &url,
                etag,
                ..Request::default()
            })
        };

        let r = get("/feed", None).unwrap();
        let Status::Ok {
            body,
            etag,
            last_modified,
        } = r.status
        else {
            panic!("expected 200");
        };
        assert_eq!(body, SAMPLE_RSS.as_bytes());
        assert_eq!(etag.as_deref(), Some("\"v1\""));
        assert_eq!(
            last_modified.as_deref(),
            Some("Mon, 02 Nov 2026 10:00:00 GMT")
        );
        let request = seen.lock().unwrap()[0].to_ascii_lowercase();
        assert!(request.contains(&format!("user-agent: {}", user_agent()).to_ascii_lowercase()));
        assert!(request.contains("accept: application/rss+xml"), "{request}");

        assert_eq!(
            get("/feed", Some("\"v1\"")).unwrap().status,
            Status::NotModified
        );

        // Article pages: HTML Accept, private addresses refused unless
        // allowed, and no redirects to another host.
        let page = |path: &str, allow_private| {
            let url = format!("{base}{path}");
            fetcher.fetch(&Request {
                url: &url,
                page: Some(PagePolicy { allow_private }),
                ..Request::default()
            })
        };
        page("/feed", true).unwrap();
        let last = seen.lock().unwrap().last().unwrap().to_ascii_lowercase();
        assert!(last.contains("accept: text/html"), "{last}");
        assert!(!last.contains("application/rss+xml"), "{last}");
        let before = seen.lock().unwrap().len();
        let err = format!("{:#}", page("/feed", false).unwrap_err());
        assert!(err.contains("private address"), "{err}");
        assert_eq!(seen.lock().unwrap().len(), before, "no request was sent");
        let err = format!("{:#}", page("/elsewhere", true).unwrap_err());
        assert!(err.contains("another host"), "{err}");

        let moved = get("/moved", None).unwrap();
        assert_eq!(moved.url, format!("{base}/feed"));
        assert!(moved.permanent);
        assert_eq!(
            moved.moved_to(&format!("{base}/moved")),
            Some(format!("{base}/feed").as_str())
        );
        let temp = get("/temp", None).unwrap();
        assert!(!temp.permanent, "302 is temporary");
        assert!(
            !get("/chain", None).unwrap().permanent,
            "one temporary hop is enough"
        );

        assert_eq!(get("/gone", None).unwrap().status, Status::Gone);
        assert_eq!(
            get("/busy", None).unwrap().status,
            Status::Throttled {
                retry_after: Some(Duration::from_secs(120))
            }
        );
        let err = |path| format!("{:#}", get(path, None).unwrap_err());
        assert!(err("/error").contains("HTTP 500"), "{}", err("/error"));
        assert!(err("/loop").contains("too many redirects"));
        assert!(err("/file").contains("only http(s)"));
    }

    #[test]
    fn public_addresses() {
        use std::net::IpAddr;
        let ip = |s: &str| s.parse::<IpAddr>().unwrap();
        for public in ["93.184.216.34", "1.1.1.1", "2606:4700:4700::1111"] {
            assert!(is_public(ip(public)), "{public}");
        }
        for private in [
            "127.0.0.1",
            "10.1.2.3",
            "172.16.0.1",
            "192.168.1.1",
            "169.254.169.254",
            "100.64.0.1",
            "0.0.0.0",
            "255.255.255.255",
            "224.0.0.1",
            "::1",
            "::",
            "fc00::1",
            "fe80::1",
            "::ffff:192.168.1.1",
            "2001:db8::1",
        ] {
            assert!(!is_public(ip(private)), "{private}");
        }
    }

    #[test]
    fn clean_line_strips_invisible_formatting() {
        assert_eq!(clean_line("evil\u{202e}gpj.exe\u{200b}"), "evilgpj.exe");
    }

    #[test]
    fn retry_after_formats() {
        let now = chrono::DateTime::parse_from_rfc3339("2026-11-26T10:00:00Z")
            .unwrap()
            .with_timezone(&chrono::Utc);
        assert_eq!(retry_after("90", now), Some(Duration::from_secs(90)));
        assert_eq!(
            retry_after("Thu, 26 Nov 2026 10:05:00 GMT", now),
            Some(Duration::from_secs(300))
        );
        assert_eq!(
            retry_after("Thu, 26 Nov 2026 09:00:00 GMT", now),
            Some(Duration::ZERO)
        );
        assert_eq!(
            retry_after("99999999999", now),
            Some(MAX_RETRY_AFTER),
            "capped"
        );
        assert_eq!(retry_after("soon", now), None);
    }

    #[test]
    fn categories_become_tag_names() {
        let rss = "<rss version=\"2.0\"><channel><title>t</title><item><title>x</title>\
            <category>Rust</category><category>Tech/Programming</category>\
            <category>rust</category><category>12345</category><category> </category>\
            </item></channel></rss>";
        let f = parse(rss.as_bytes(), TEST_URL).unwrap();
        assert_eq!(f.entries[0].categories, vec!["Rust", "Programming"]);
        let atom = r#"<feed xmlns="http://www.w3.org/2005/Atom"><title>A</title><id>urn:x</id>
            <updated>2026-01-01T00:00:00Z</updated><entry><title>A</title><id>urn:a</id>
            <updated>2026-01-01T00:00:00Z</updated>
            <category term="web-dev" label="Web development"/></entry></feed>"#;
        let f = parse(atom.as_bytes(), TEST_URL).unwrap();
        assert_eq!(f.entries[0].categories, vec!["Web development"]);
    }

    #[test]
    fn rejects_garbage() {
        assert!(parse(b"not a feed", TEST_URL).is_err());
    }
}
