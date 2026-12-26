//! Web search and page fetch for host-only mode, where no guest VM stands
//! between the request and the owner's network. Anyone in a group can steer
//! this tool, so every hop is checked and only public addresses are contacted.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket};
use std::sync::Arc;
use std::time::Duration;

use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use reqwest::header::{HeaderValue, CONTENT_ENCODING, CONTENT_TYPE, LOCATION};
use reqwest::Url;
use serde::Deserialize;

use crate::host_tools::domain_is_allowed;

const REQUEST_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_REDIRECTS: usize = 5;
const MAX_BODY_BYTES: usize = 2 * 1024 * 1024;
const MAX_TEXT_CHARS: usize = 6_000;
const MAX_LINKS_CHARS: usize = 1_500;
const MAX_RESULTS: usize = 10;
const USER_AGENT: &str = "Mozilla/5.0 (compatible)";

#[derive(Deserialize)]
struct WebInput {
    action: String,
    query: Option<String>,
    url: Option<String>,
}

/// Run the `browser` tool's `search` or `fetch` action on the host. Search
/// uses Brave when `brave_api_key` is set and a keyless feed otherwise.
pub(crate) async fn run_web_tool(
    allowed_domains: &[String],
    brave_api_key: &str,
    input: &str,
) -> Result<String, String> {
    let input: WebInput =
        serde_json::from_str(input).map_err(|err| format!("browser input is invalid: {err}"))?;
    let web = Web {
        allowed_domains,
        address_ok: is_public_address,
    };
    let required = |value: Option<String>, name: &str| {
        value
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty())
            .ok_or_else(|| format!("browser {} needs a {name}", input.action))
    };
    match input.action.as_str() {
        "search" => {
            web.search(&required(input.query, "query")?, brave_api_key)
                .await
        }
        "fetch" => web.fetch(&required(input.url, "url")?).await,
        other => Err(format!(
            "unknown browser action: {other}; use search or fetch"
        )),
    }
}

struct Web<'a> {
    allowed_domains: &'a [String],
    address_ok: fn(SocketAddr) -> bool,
}

struct Page {
    url: Url,
    content_type: String,
    body: String,
}

impl Web<'_> {
    async fn search(&self, query: &str, brave_api_key: &str) -> Result<String, String> {
        if !brave_api_key.is_empty() {
            match self.search_brave(query, brave_api_key).await {
                Ok(results) => return Ok(results),
                Err(err) => tracing::warn!("Brave search failed, using the keyless search: {err}"),
            }
        }
        let url = Url::parse_with_params(
            "https://www.bing.com/search",
            [("format", "rss"), ("mkt", "en-US"), ("q", query)],
        )
        .map_err(|err| format!("web search failed: {err}"))?;
        let page = self
            .get(url, None)
            .await
            .map_err(|err| format!("web search failed: {err}"))?;
        search_feed_results(&page.body)
    }

    async fn search_brave(&self, query: &str, api_key: &str) -> Result<String, String> {
        let mut key = HeaderValue::from_str(api_key).map_err(|_| "invalid API key".to_string())?;
        key.set_sensitive(true);
        let url = Url::parse_with_params(
            "https://api.search.brave.com/res/v1/web/search",
            [("count", "10"), ("q", query)],
        )
        .map_err(|err| err.to_string())?;
        let page = self.get(url, Some(key)).await?;
        tools::readable_brave_results(&page.body).map_err(|err| err.to_string())
    }

    async fn fetch(&self, url: &str) -> Result<String, String> {
        let url = Url::parse(url).map_err(|err| format!("fetch failed: invalid url: {err}"))?;
        let page = self
            .get(url, None)
            .await
            .map_err(|err| format!("fetch failed: {err}"))?;
        tokio::task::spawn_blocking(move || readable(&page))
            .await
            .map_err(|err| format!("fetch failed: {err}"))?
    }

    /// GET a URL, following redirects by hand so each hop is checked. The
    /// Brave key goes to the first host only.
    async fn get(&self, url: Url, brave_key: Option<HeaderValue>) -> Result<Page, String> {
        tokio::time::timeout(REQUEST_TIMEOUT, self.follow(url, brave_key))
            .await
            .map_err(|_| format!("timed out after {} seconds", REQUEST_TIMEOUT.as_secs()))?
    }

    async fn follow(
        &self,
        mut url: Url,
        mut brave_key: Option<HeaderValue>,
    ) -> Result<Page, String> {
        for _ in 0..=MAX_REDIRECTS {
            let addresses = self.checked_addresses(&url).await?;
            let response = send(&url, addresses, brave_key.take()).await?;
            let status = response.status();
            if status.is_redirection() {
                let location = response
                    .headers()
                    .get(LOCATION)
                    .and_then(|value| value.to_str().ok())
                    .ok_or_else(|| format!("the site returned HTTP {}", status.as_u16()))?;
                url = url
                    .join(location)
                    .map_err(|err| format!("invalid redirect: {err}"))?;
                continue;
            }
            if !status.is_success() {
                return Err(format!("the site returned HTTP {status}"));
            }
            return read_page(url, response).await;
        }
        Err("too many redirects".to_string())
    }

    /// Resolve the URL's host and return its addresses only if the URL may be
    /// contacted at all of them.
    async fn checked_addresses(&self, url: &Url) -> Result<Vec<SocketAddr>, String> {
        if !matches!(url.scheme(), "http" | "https") {
            return Err("only http and https URLs can be fetched".to_string());
        }
        if !url.username().is_empty() || url.password().is_some() {
            return Err("URLs with a username or password are not fetched".to_string());
        }
        let host = url.host().ok_or("the URL has no host")?;
        let name = url.host_str().unwrap_or_default().trim_end_matches('.');
        if !domain_is_allowed(name, self.allowed_domains) {
            return Err(format!("{name} is not in the allowed domains"));
        }
        let port = url.port_or_known_default().unwrap_or(80);
        let addresses = match host {
            url::Host::Ipv4(address) => vec![SocketAddr::new(address.into(), port)],
            url::Host::Ipv6(address) => vec![SocketAddr::new(address.into(), port)],
            url::Host::Domain(domain) => tokio::net::lookup_host((domain, port))
                .await
                .map_err(|_| format!("{name} was not found"))?
                .collect(),
        };
        if addresses.is_empty() {
            return Err(format!("{name} was not found"));
        }
        if !addresses.iter().all(|address| (self.address_ok)(*address)) {
            return Err(format!("{name} is not on the public internet"));
        }
        Ok(addresses)
    }
}

/// Answers every lookup with the addresses that were checked, so a second DNS
/// answer cannot send the connection elsewhere.
struct PinnedResolver(Vec<SocketAddr>);

impl Resolve for PinnedResolver {
    fn resolve(&self, _name: Name) -> Resolving {
        let addresses: Addrs = Box::new(self.0.clone().into_iter());
        Box::pin(std::future::ready(Ok(addresses)))
    }
}

async fn send(
    url: &Url,
    addresses: Vec<SocketAddr>,
    brave_key: Option<HeaderValue>,
) -> Result<reqwest::Response, String> {
    // A proxy would do its own DNS lookup and undo the pinning.
    let client = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .dns_resolver(Arc::new(PinnedResolver(addresses)))
        .user_agent(USER_AGENT)
        .build()
        .map_err(|_| "web client could not start".to_string())?;
    let mut request = client
        .get(url.clone())
        .header("Accept-Language", "en,*;q=0.5");
    if let Some(key) = brave_key {
        request = request.header("X-Subscription-Token", key);
    }
    request.send().await.map_err(|err| {
        let host = url.host_str().unwrap_or_default();
        if err.is_connect() {
            format!("could not connect to {host}")
        } else {
            format!("the request to {host} failed")
        }
    })
}

async fn read_page(url: Url, mut response: reqwest::Response) -> Result<Page, String> {
    let header = |name| {
        response
            .headers()
            .get(name)
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default()
            .to_ascii_lowercase()
    };
    let content_type = header(CONTENT_TYPE);
    let encoding = header(CONTENT_ENCODING);
    if !matches!(encoding.as_str(), "" | "identity") {
        return Err(format!("the site sent unsupported {encoding} compression"));
    }
    let mime = content_type.split(';').next().unwrap_or_default().trim();
    let is_text = mime.is_empty()
        || mime.starts_with("text/")
        || ["html", "xml", "json"]
            .iter()
            .any(|kind| mime.ends_with(kind));
    if !is_text {
        return Err(format!("{mime} is not a text page"));
    }
    let mut body = Vec::new();
    while body.len() < MAX_BODY_BYTES {
        let chunk = response
            .chunk()
            .await
            .map_err(|_| "the page stopped loading".to_string())?;
        let Some(chunk) = chunk else { break };
        let room = MAX_BODY_BYTES - body.len();
        body.extend_from_slice(&chunk[..chunk.len().min(room)]);
    }
    Ok(Page {
        url,
        body: String::from_utf8_lossy(&body).into_owned(),
        content_type,
    })
}

fn readable(page: &Page) -> Result<String, String> {
    let mut output = format!("Fetched URL: {}\n", page.url);
    if !page.content_type.is_empty() && !page.content_type.contains("html") {
        output.push_str(&cut(page.body.trim(), MAX_TEXT_CHARS + MAX_LINKS_CHARS));
        return Ok(output);
    }
    let content = tools::readable_page(&page.body);
    if content.text.is_empty() {
        return Err("fetch failed: the page has no readable text without a browser".to_string());
    }
    if !content.title.is_empty() {
        output.push_str(&format!("Title: {}\n", cut(&content.title, 200)));
    }
    output.push_str(&format!("\n{}\n", cut(&content.text, MAX_TEXT_CHARS)));

    let mut links = String::new();
    for (label, href) in &content.links {
        let Ok(target) = page.url.join(href) else {
            continue;
        };
        if href.starts_with('#') || !matches!(target.scheme(), "http" | "https") {
            continue;
        }
        let line = format!("- {}: {target}\n", cut(label, 80));
        if links.len() + line.len() > MAX_LINKS_CHARS {
            break;
        }
        links.push_str(&line);
    }
    if !links.is_empty() {
        output.push_str(&format!("\nLinks:\n{links}"));
    }
    Ok(output)
}

/// Format the RSS version of a search result page. Its dates are when the page
/// was crawled, not published, so they are left out.
fn search_feed_results(xml: &str) -> Result<String, String> {
    if !xml.contains("<rss") {
        return Err("web search failed: the search page could not be read".to_string());
    }
    let mut output = String::from("Live web search results:\n");
    let mut count = 0;
    for item in xml.split("<item>").skip(1) {
        let field = |tag| tools::xml_tag_text(item, tag).unwrap_or_default();
        let (title, link) = (field("title"), field("link"));
        if title.is_empty() || !link.starts_with("http") {
            continue;
        }
        count += 1;
        output.push_str(&format!("{count}. {}\n   URL: {link}\n", cut(&title, 200)));
        let snippet = field("description");
        if !snippet.is_empty() {
            output.push_str(&format!("   Snippet: {}\n", cut(&snippet, 400)));
        }
        if count == MAX_RESULTS {
            break;
        }
    }
    if count == 0 {
        return Err("web search returned no results".to_string());
    }
    Ok(output)
}

fn cut(text: &str, max_chars: usize) -> String {
    match text.char_indices().nth(max_chars) {
        Some((end, _)) => format!("{}… [cut]", &text[..end]),
        None => text.to_string(),
    }
}

fn is_public_address(address: SocketAddr) -> bool {
    // Judge an IPv4 address wrapped in IPv6 as the IPv4 address it is.
    let address = SocketAddr::new(address.ip().to_canonical(), address.port());
    let public = match address.ip() {
        IpAddr::V4(ip) => is_public_v4(ip),
        IpAddr::V6(ip) => is_public_v6(ip),
    };
    public && !is_own_network(address)
}

fn is_public_v4(ip: Ipv4Addr) -> bool {
    let [a, b, c, _] = ip.octets();
    !(ip.is_private()
        || ip.is_loopback()
        || ip.is_link_local()
        || ip.is_documentation()
        || a == 0
        || (a == 100 && (64..128).contains(&b))
        || (a == 192 && b == 0 && c == 0)
        || (a == 192 && b == 88 && c == 99)
        || (a == 198 && (18..20).contains(&b))
        // Multicast, reserved and broadcast.
        || a >= 224
        // Azure's metadata and DNS service sits in public address space.
        || ip == Ipv4Addr::new(168, 63, 129, 16))
}

fn is_public_v6(ip: Ipv6Addr) -> bool {
    let [a, b, ..] = ip.segments();
    // Only global unicast, without the ranges that wrap an IPv4 address
    // (Teredo, 6to4) or are set aside for protocols and documentation.
    a & 0xe000 == 0x2000
        && !(a == 0x2001 && (b < 0x200 || b == 0xdb8))
        && a != 0x2002
        && !(a == 0x3fff && b < 0x1000)
}

/// Home machines often have public addresses of their own, above all with
/// IPv6, that expose local services. Connecting a UDP socket sends nothing; it
/// only shows which of our addresses would be used to reach the target.
fn is_own_network(address: SocketAddr) -> bool {
    let any: IpAddr = match address {
        SocketAddr::V4(_) => Ipv4Addr::UNSPECIFIED.into(),
        SocketAddr::V6(_) => Ipv6Addr::UNSPECIFIED.into(),
    };
    let local = UdpSocket::bind((any, 0)).and_then(|socket| {
        socket.connect(address)?;
        socket.local_addr()
    });
    match (local.map(|local| local.ip()), address.ip()) {
        (Ok(IpAddr::V4(local)), IpAddr::V4(ip)) => local == ip,
        (Ok(IpAddr::V6(local)), IpAddr::V6(ip)) => local.segments()[..4] == ip.segments()[..4],
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    /// Serve the same raw HTTP response to every connection.
    async fn serve(response: Vec<u8>) -> SocketAddr {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let mut request = [0u8; 4096];
                let _ = stream.read(&mut request).await;
                let _ = stream.write_all(&response).await;
            }
        });
        address
    }

    fn html_response(body: &str) -> Vec<u8> {
        format!("HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nConnection: close\r\n\r\n{body}")
            .into_bytes()
    }

    /// Let tests reach their own local server, and otherwise the real rules.
    fn test_web(allowed_domains: &[String]) -> Web<'_> {
        Web {
            allowed_domains,
            address_ok: |address| {
                address.ip() == IpAddr::from([127, 0, 0, 1]) || is_public_address(address)
            },
        }
    }

    #[test]
    fn only_public_addresses_are_allowed() {
        for blocked in [
            "0.0.0.0",
            "10.1.2.3",
            "100.64.0.1",
            "100.100.100.200",
            "127.0.0.1",
            "127.9.9.9",
            "168.63.129.16",
            "169.254.169.254",
            "172.16.0.1",
            "172.31.255.255",
            "192.0.0.192",
            "192.168.1.1",
            "198.18.0.1",
            "224.0.0.1",
            "255.255.255.255",
            "::",
            "::1",
            "::127.0.0.1",
            "::ffff:127.0.0.1",
            "::ffff:192.168.1.1",
            "64:ff9b::a00:1",
            "2001::1",
            "2001:db8::1",
            "2002:7f00:1::",
            "fc00::1",
            "fd00:ec2::254",
            "fe80::1",
            "ff02::1",
        ] {
            let ip: IpAddr = blocked.parse().unwrap();
            assert!(!is_public_address(SocketAddr::new(ip, 80)), "{blocked}");
        }
        for allowed in [
            "1.1.1.1",
            "100.128.0.1",
            "172.32.0.1",
            "192.0.66.1",
            "::ffff:8.8.8.8",
            "2606:4700:4700::1111",
        ] {
            let ip: IpAddr = allowed.parse().unwrap();
            assert!(is_public_address(SocketAddr::new(ip, 443)), "{allowed}");
        }
    }

    #[tokio::test]
    async fn local_and_unusual_urls_are_refused() {
        let address = serve(html_response("secret")).await;
        let port = address.port();
        for (url, reason) in [
            (format!("http://127.0.0.1:{port}/"), "public internet"),
            (format!("http://localhost:{port}/"), "public internet"),
            (format!("http://2130706433:{port}/"), "public internet"),
            (format!("http://0x7f.1:{port}/"), "public internet"),
            (
                format!("http://[::ffff:127.0.0.1]:{port}/"),
                "public internet",
            ),
            ("file:///etc/passwd".to_string(), "only http and https"),
            ("http://user:pass@1.1.1.1/".to_string(), "password"),
            ("not a url".to_string(), "invalid url"),
        ] {
            let input = serde_json::json!({"action": "fetch", "url": url}).to_string();
            let error = run_web_tool(&[], "", &input).await.unwrap_err();
            assert!(error.contains(reason), "{url}: {error}");
        }
    }

    #[tokio::test]
    async fn redirects_are_checked_again() {
        for (target, reason) in [
            (
                "http://169.254.169.254/latest/meta-data/",
                "public internet",
            ),
            ("http://127.0.0.2/", "public internet"),
            ("//10.0.0.1/", "public internet"),
            ("file:///etc/passwd", "only http and https"),
            ("/again", "too many redirects"),
        ] {
            let address = serve(
                format!("HTTP/1.1 302 Found\r\nLocation: {target}\r\nConnection: close\r\n\r\n")
                    .into_bytes(),
            )
            .await;
            let error = test_web(&[])
                .fetch(&format!("http://{address}/"))
                .await
                .unwrap_err();
            assert!(error.contains(reason), "{target}: {error}");
        }
    }

    #[tokio::test]
    async fn connections_go_to_the_checked_address() {
        let address = serve(html_response("pinned")).await;
        let url = Url::parse(&format!("http://rebind.invalid:{}/", address.port())).unwrap();
        let response = send(&url, vec![address], None).await.unwrap();
        assert_eq!(response.text().await.unwrap(), "pinned");
    }

    /// Answer one connection and hand back the request it carried.
    async fn capture(response: Vec<u8>) -> (SocketAddr, tokio::task::JoinHandle<String>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let request = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = vec![0u8; 4096];
            let read = stream.read(&mut request).await.unwrap();
            stream.write_all(&response).await.unwrap();
            String::from_utf8_lossy(&request[..read]).to_ascii_lowercase()
        });
        (address, request)
    }

    #[tokio::test]
    async fn requests_carry_no_identifying_headers() {
        let (address, request) = capture(html_response("ok")).await;
        let url = format!("http://{address}/");
        test_web(&[]).fetch(&url).await.unwrap();
        let request = request.await.unwrap();
        assert!(request.contains("user-agent: mozilla/5.0 (compatible)\r\n"));
        for header in ["cookie", "authorization", "referer", "x-subscription-token"] {
            assert!(!request.contains(header), "{header}");
        }
    }

    #[tokio::test]
    async fn search_key_and_cookies_do_not_follow_a_redirect() {
        let (second, second_request) = capture(html_response("ok")).await;
        let (first, first_request) = capture(
            format!(
                "HTTP/1.1 302 Found\r\nLocation: http://{second}/\r\nSet-Cookie: id=1\r\nConnection: close\r\n\r\n"
            )
            .into_bytes(),
        )
        .await;
        let url = Url::parse(&format!("http://{first}/")).unwrap();
        let key = HeaderValue::from_static("test-key");
        test_web(&[]).get(url, Some(key)).await.unwrap();
        assert!(first_request.await.unwrap().contains("test-key"));
        let second_request = second_request.await.unwrap();
        assert!(!second_request.contains("test-key"));
        assert!(!second_request.contains("cookie"));
    }

    #[tokio::test]
    async fn large_pages_are_cut_while_loading() {
        let body = "x".repeat(MAX_BODY_BYTES + 500_000);
        let address = serve(html_response(&body)).await;
        let url = Url::parse(&format!("http://{address}/")).unwrap();
        let page = test_web(&[]).get(url.clone(), None).await.unwrap();
        assert_eq!(page.body.len(), MAX_BODY_BYTES);
        let output = test_web(&[]).fetch(url.as_str()).await.unwrap();
        assert!(output.contains("[cut]"));
        assert!(output.chars().count() < crate::host_tools::MAX_TOOL_OUTPUT_CHARS);
    }

    #[tokio::test]
    async fn fetch_returns_text_and_absolute_links() {
        let address = serve(html_response(
            "<title>News</title><p>Hello there</p><a href='/more'>More</a><a href='#top'>Top</a>",
        ))
        .await;
        let output = test_web(&[])
            .fetch(&format!("http://{address}/a/b"))
            .await
            .unwrap();
        assert!(output.contains("Title: News"));
        assert!(output.contains("Hello there"));
        assert!(output.contains(&format!("- More: http://{address}/more")));
        assert!(!output.contains("- Top"));
    }

    #[tokio::test]
    async fn failures_are_short_and_clear() {
        for (response, reason) in [
            (
                "HTTP/1.1 404 Not Found\r\nConnection: close\r\n\r\n",
                "HTTP 404",
            ),
            (
                "HTTP/1.1 200 OK\r\nContent-Type: application/pdf\r\nConnection: close\r\n\r\n%PDF",
                "application/pdf is not a text page",
            ),
            (
                "HTTP/1.1 200 OK\r\nContent-Encoding: gzip\r\nConnection: close\r\n\r\nx",
                "gzip compression",
            ),
        ] {
            let address = serve(response.as_bytes().to_vec()).await;
            let error = test_web(&[])
                .fetch(&format!("http://{address}/"))
                .await
                .unwrap_err();
            assert!(error.contains(reason), "{error}");
        }
    }

    #[tokio::test]
    async fn allowed_domains_apply_to_search_and_fetch() {
        let allowed = vec!["example.com".to_string()];
        for input in [
            r#"{"action":"fetch","url":"https://example.com.evil.test/"}"#,
            r#"{"action":"search","query":"rust"}"#,
        ] {
            let error = run_web_tool(&allowed, "key", input).await.unwrap_err();
            assert!(error.contains("not in the allowed domains"), "{error}");
        }
    }

    #[tokio::test]
    async fn input_matches_the_shape_shown_to_the_model() {
        let spec = tools::tool_spec("browser");
        let actions = &spec.parameters["properties"]["action"]["enum"];
        assert_eq!(*actions, serde_json::json!(["search", "fetch"]));
        for (action, field) in [("search", "query"), ("fetch", "url")] {
            assert!(spec.parameters["properties"][field].is_object());
            let input = serde_json::json!({"action": action, "query": null, "url": " "});
            let error = run_web_tool(&[], "", &input.to_string()).await.unwrap_err();
            assert_eq!(error, format!("browser {action} needs a {field}"));
        }
        let error = run_web_tool(&[], "", r#"{"action":"click"}"#)
            .await
            .unwrap_err();
        assert!(error.contains("use search or fetch"));
    }

    #[test]
    fn saved_search_page_is_parsed() {
        let saved = r#"<?xml version="1.0" encoding="utf-8" ?><rss version="2.0"><channel><title>Bing: rust programming language</title><link>http://www.bing.com:80/search?q=rust+programming+language</link><description>Search results</description><item><title>Rust Programming Language</title><link>https://rust-lang.org/</link><description>Rust is blazingly fast and memory-efficient: with no runtime or garbage collector, it can power performance-critical services.</description><pubDate>Sat, 26 Dec 2026 01:47:00 GMT</pubDate></item><item><title>Facts &amp; Moons</title><link>https://example.com/?a=1&amp;b=2</link><description></description></item></channel></rss>"#;
        let output = search_feed_results(saved).unwrap();
        assert!(output.contains("1. Rust Programming Language\n   URL: https://rust-lang.org/\n"));
        assert!(output.contains("Snippet: Rust is blazingly fast"));
        assert!(output.contains("2. Facts & Moons\n   URL: https://example.com/?a=1&b=2\n"));
        assert!(!output.contains("2026"));

        let empty = r#"<rss version="2.0"><channel><title>Bing: x</title></channel></rss>"#;
        assert!(search_feed_results(empty)
            .unwrap_err()
            .contains("no results"));
        assert!(search_feed_results("<html>challenge</html>")
            .unwrap_err()
            .contains("could not be read"));
    }

    #[tokio::test]
    async fn owner_and_contacts_reach_the_web_tool_in_host_only_mode() {
        let (_directory, state) = crate::test_support::personal_assistant_test_state();
        let request = crate::test_support::host_tool_request(
            1,
            "browser",
            serde_json::json!({"action": "fetch", "url": "http://127.0.0.1/"}),
        );
        for agent in ["owner", "whatsapp-contact-15551234567", "whatsapp-group-1"] {
            for (allowed, reason) in [
                (vec!["browser".to_string()], "public internet"),
                (Vec::new(), "tool not allowed"),
            ] {
                let (ok, output) = crate::host_tools_impl::execute_requested_host_tool(
                    &state, agent, "session", &request, &allowed, None, None,
                )
                .await;
                assert!(!ok);
                assert!(output.contains(reason), "{agent}: {output}");
            }
        }
    }

    #[tokio::test]
    #[ignore = "uses the internet"]
    async fn live_search_and_fetch() {
        // Called directly, so the keyless search cannot hide a Brave failure.
        let brave_api_key = crate::storage::brave_api_key_for_guest();
        if !brave_api_key.is_empty() {
            let web = Web {
                allowed_domains: &[],
                address_ok: is_public_address,
            };
            let output = web.search_brave("weather forecast", &brave_api_key).await;
            println!("=== Brave\n{}", output.expect("Brave search"));
        }
        for input in [
            r#"{"action":"search","query":"rust programming language latest release"}"#,
            r#"{"action":"fetch","url":"https://en.wikipedia.org/wiki/Rust_(programming_language)"}"#,
        ] {
            let output = run_web_tool(&[], "", input).await;
            println!("=== {input}\n{}", output.unwrap_or_else(|err| err));
        }
    }
}
