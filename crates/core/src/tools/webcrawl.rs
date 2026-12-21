//! Merges what were two separate third-party MCP servers the user ran
//! before this project existed: a Readability/Markdown extractor
//! (`read_website`) and a raw-page downloader (`download_website`). One
//! shared fetch/crawl/`robots.txt` implementation, two output modes — not
//! two crawlers. Only touches the `HttpClient`/`FileStore` ports already
//! established by `fetch_page`/`brave_web_search` — no new port trait.

use std::collections::{HashSet, VecDeque};
use std::sync::Arc;

use dom_smoothie::Readability;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use url::Url;

use crate::auth;
use crate::ports::{BrowserDriver, HttpClient, HttpResponse, PortError};
use crate::schema::AuthRequiredInfo;
use crate::schema::{
    DownloadWebsiteInput, DownloadWebsiteOutput, DownloadedPage, ReadSavedPageInput,
    ReadSavedPageOutput, ReadWebsiteInput, ReadWebsiteOutput, ReadWebsitePage,
};

const DEFAULT_MAX_DEPTH: u32 = 1;
const DEFAULT_MAX_PAGES: u32 = 10;
const MAX_PAGES_CEILING: u32 = 50;
const MAX_DEPTH_CEILING: u32 = 5;
// A caller-supplied `maxInlineChars` above this is clamped down to it —
// same defense-in-depth reasoning as `MAX_PAGES_CEILING`/`MAX_DEPTH_CEILING`:
// `read_website`'s caller is an LLM agent that may itself be steered by
// previously-fetched content, so an absurdly large value can't fully defeat
// `INLINE_MARKDOWN_BUDGET`'s point.
const MAX_INLINE_CHARS_CEILING: usize = 200_000;
const USER_AGENT: &str = "stapler-mcp/0.1 (+https://github.com/tstapler/stapler-mcp)";

pub(crate) fn resolve_limits(max_depth: Option<u32>, max_pages: Option<u32>) -> (u32, u32) {
    let depth = max_depth
        .unwrap_or(DEFAULT_MAX_DEPTH)
        .min(MAX_DEPTH_CEILING);
    let pages = max_pages
        .unwrap_or(DEFAULT_MAX_PAGES)
        .clamp(1, MAX_PAGES_CEILING);
    (depth, pages)
}

/// `always_save_to_file` wins outright (an explicit ask to skip inlining
/// entirely reads clearer than asking the caller to know `0` means the
/// same thing); otherwise `max_inline_chars` overrides the default budget,
/// clamped to `MAX_INLINE_CHARS_CEILING`.
fn resolve_inline_budget(
    max_inline_chars: Option<usize>,
    always_save_to_file: Option<bool>,
) -> usize {
    if always_save_to_file.unwrap_or(false) {
        return 0;
    }
    max_inline_chars
        .unwrap_or(INLINE_MARKDOWN_BUDGET)
        .min(MAX_INLINE_CHARS_CEILING)
}

pub(crate) fn cache_key_for(url: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(url.as_bytes());
    hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// Extracts same-scheme `<a href>` links, resolved against `base`. Crawling
/// deliberately stays same-host (checked by the caller) to avoid wandering
/// off the seed site.
fn extract_links(html: &str, base: &Url) -> Vec<Url> {
    let doc = dom_query::Document::from(html);
    doc.select("a[href]")
        .iter()
        .filter_map(|node| node.attr("href"))
        .filter_map(|href| base.join(href.as_ref()).ok())
        .filter(|u| u.scheme() == "http" || u.scheme() == "https")
        .collect()
}

pub(crate) fn extract_title_and_markdown(
    html: &str,
    url: &str,
) -> Result<(String, String), String> {
    let mut readability =
        Readability::new(html, Some(url), None).map_err(|e| format!("readability: {e}"))?;
    let article = readability
        .parse()
        .map_err(|e| format!("readability: {e}"))?;
    let markdown =
        htmd::convert(article.content.as_ref()).map_err(|e| format!("html-to-markdown: {e}"))?;
    Ok((article.title, markdown))
}

/// Detects a body that is still compressed or otherwise binary (a NUL byte in
/// the first 8 KiB never occurs in HTML), so the caller errors out instead of
/// handing garbage to the extractor.
fn non_text_reason(body: &[u8]) -> Option<String> {
    if body.starts_with(&[0x1f, 0x8b]) {
        return Some("response body is still gzip-compressed (undecoded Content-Encoding)".into());
    }
    let utf16_bom = body.starts_with(&[0xff, 0xfe]) || body.starts_with(&[0xfe, 0xff]);
    if !utf16_bom && body.iter().take(8192).any(|&b| b == 0) {
        return Some("response body is binary, not text".into());
    }
    None
}

/// UTF-8 (lossy) unless the body carries a UTF-16 BOM, which is decoded properly.
fn decode_body(body: &[u8]) -> String {
    let utf16 = |rest: &[u8], le: bool| {
        let units: Vec<u16> = rest
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| {
                if le {
                    u16::from_le_bytes(*c)
                } else {
                    u16::from_be_bytes(*c)
                }
            })
            .collect();
        String::from_utf16_lossy(&units)
    };
    match body {
        [0xff, 0xfe, rest @ ..] => utf16(rest, true),
        [0xfe, 0xff, rest @ ..] => utf16(rest, false),
        _ => String::from_utf8_lossy(body).into_owned(),
    }
}

/// True when the browser ended up on a host the network policy blocks
/// (redirects and JS navigations the HTTP path never saw).
fn landed_blocked(extract_final_url: &str, policy: &NetworkPolicy) -> bool {
    Url::parse(extract_final_url)
        .map(|u| blocked_host_reason(&u, policy.clone()).is_some())
        .unwrap_or(true)
}

/// Below this, an HTTP-extracted page is treated as an unrendered JS shell
/// (title only) and retried through the browser.
const MIN_USEFUL_MARKDOWN_CHARS: usize = 40;

/// Best-effort: no `robots.txt`, an unreachable one, or a parse failure all
/// mean "treat as allow-all" rather than aborting the whole crawl.
async fn fetch_robots<H: HttpClient>(http: &H, seed: &Url) -> Option<texting_robots::Robot> {
    let robots_url = texting_robots::get_robots_url(seed.as_str()).ok()?;
    let resp = http.get(&robots_url, &[]).await.ok()?;
    if resp.status != 200 {
        return None;
    }
    texting_robots::Robot::new(USER_AGENT, &resp.body).ok()
}

/// `Err(Some(status))` for a non-200 response, `Err(None)` for a transport-level
/// failure (the request never got a response at all). Kept distinct (rather than
/// collapsing both into a single `None`, as the pre-`docs-index` version did) so
/// callers that need to report *why* a fetch failed (`index_source`'s seed-URL
/// error, Story 4.1.1) can do so; callers that don't care still just match `Err(_)`.
async fn fetch_ok<H: HttpClient>(http: &H, url: &str) -> Result<HttpResponse, Option<u16>> {
    let resp = http
        .get(url, &[("User-Agent".to_string(), USER_AGENT.to_string())])
        .await
        .map_err(|_| None)?;
    if resp.status == 200 {
        Ok(resp)
    } else {
        Err(Some(resp.status))
    }
}

/// Dual-purpose exact-host-equality check: the SSRF guard's own-host
/// crawl-boundary test (does a discovered link stay on the seed's host?),
/// and, per ADR-002, the credential-domain guard's exact host-equality check
/// in `crates/native/src/vault.rs`'s `lookup_domain` (Epic 3.3) — both
/// intentionally share this one implementation rather than maintaining
/// independent copies that could silently diverge. `pub` (not `pub(crate)`)
/// so the `native` crate can call it, mirroring `blocked_host_reason`'s and
/// `NetworkPolicy`'s existing cross-crate visibility below.
pub fn same_host(a: &Url, b: &Url) -> bool {
    a.host_str().is_some() && a.host_str() == b.host_str()
}

/// Controls whether the crawler refuses to fetch private/link-local
/// addresses (an SSRF guard). Loopback (`127.0.0.0/8`, `::1`, `localhost`)
/// is always allowed, under every variant here — it's the common dev-loop
/// case of pointing a browser tool at a local daemon or test fixture, and
/// isn't the actual SSRF risk this guard exists for (a LAN host or the cloud
/// metadata endpoint reachable from wherever this binary runs). Deliberately
/// **not** exposed on any MCP tool schema
/// (`ReadWebsiteInput`/`DownloadWebsiteInput`/`IndexDocsInput`): the caller
/// of these tools is an LLM agent that may itself be steered by
/// previously-fetched content, so the choice of whether to allow private
/// targets beyond loopback — including which hosts, under
/// `EnforceWithAllowlist` — must be made by the trusted binary at its own
/// call sites, not by anything a tool-call argument can influence.
/// `AllowPrivateNetworks` exists purely so this crate's own tests can crawl
/// a private-range mock server.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum NetworkPolicy {
    Enforce,
    AllowPrivateNetworks,
    /// Same fail-closed default as `Enforce`, except a host in this
    /// operator-declared set (exact hostname or unbracketed IP literal,
    /// matched case-insensitively) is also let through — e.g. a specific LAN
    /// service beyond the loopback default. Applied inside
    /// `blocked_host_reason` itself, so it also covers the redirect/in-page
    /// re-check (`frame_navigated_blocked_message`), not just the initial
    /// navigate.
    EnforceWithAllowlist(Arc<HashSet<String>>),
}

impl NetworkPolicy {
    /// `allow_private` is expected to come from the
    /// `STAPLER_MCP_ALLOW_PRIVATE_NETWORKS` env var, `allowed_hosts` from
    /// `STAPLER_MCP_ALLOWED_PRIVATE_HOSTS` (a comma-separated host list) —
    /// both read by the binary's own entry point, never from tool input.
    pub fn from_env(allow_private: Option<String>, allowed_hosts: Option<String>) -> Self {
        if allow_private.as_deref() == Some("1") {
            return NetworkPolicy::AllowPrivateNetworks;
        }
        let hosts: HashSet<String> = allowed_hosts
            .unwrap_or_default()
            .split(',')
            .map(|h| h.trim().to_ascii_lowercase())
            .filter(|h| !h.is_empty())
            .collect();
        if hosts.is_empty() {
            NetworkPolicy::Enforce
        } else {
            NetworkPolicy::EnforceWithAllowlist(Arc::new(hosts))
        }
    }
}

fn is_loopback_ipv4(ip: std::net::Ipv4Addr) -> bool {
    // `is_unspecified()` only matches the exact address `0.0.0.0`, but the
    // entire `0.0.0.0/8` range is "this network" (RFC 791 §3.2) and, on most
    // OSes, resolves to `127.0.0.1`/local interfaces just like loopback —
    // `http://0.1.2.3/` is loopback-equivalent exactly like `http://0.0.0.0/`.
    ip.is_loopback() || ip.octets()[0] == 0
}

fn is_private_or_link_local_ipv4(ip: std::net::Ipv4Addr) -> bool {
    ip.is_private() || ip.is_link_local()
}

fn is_loopback_ipv6(ip: std::net::Ipv6Addr) -> bool {
    if ip.is_loopback() || ip.is_unspecified() {
        return true;
    }
    // `to_ipv4_mapped()` only unwraps the `::ffff:a.b.c.d/96` form. The
    // legacy IPv4-compatible form `::a.b.c.d` (RFC 4291 §2.5.5.1, deprecated
    // but still parsed by `Ipv6Addr::from_str`) has an all-zero 96-bit
    // prefix instead of the `ffff` prefix and would otherwise sail through
    // this check unrecognized — `to_ipv4()` recognizes both forms.
    ip.to_ipv4().map(is_loopback_ipv4).unwrap_or(false)
}

fn is_private_or_link_local_ipv6(ip: std::net::Ipv6Addr) -> bool {
    let seg0 = ip.segments()[0];
    let is_unique_local = (seg0 & 0xfe00) == 0xfc00; // fc00::/7
    let is_link_local = (seg0 & 0xffc0) == 0xfe80; // fe80::/10
    if is_unique_local || is_link_local {
        return true;
    }
    ip.to_ipv4()
        .map(is_private_or_link_local_ipv4)
        .unwrap_or(false)
}

/// Best-effort literal check: `crates/core` has no DNS-resolution port (see
/// `ports.rs`), so this only catches an IP-literal or well-known loopback
/// hostname written directly in the URL. It does not catch a public hostname
/// that resolves to a private address at request time (DNS rebinding), nor a
/// redirect an `HttpClient` adapter follows internally — both would need a
/// check inside the adapter's own connect path to close.
pub fn blocked_host_reason(url: &Url, policy: NetworkPolicy) -> Option<String> {
    if policy == NetworkPolicy::AllowPrivateNetworks {
        return None;
    }
    let reason = match url.host()? {
        // Loopback is allowed under every policy variant — see
        // `NetworkPolicy`'s doc comment.
        url::Host::Ipv4(ip) if is_loopback_ipv4(ip) => return None,
        url::Host::Ipv6(ip) if is_loopback_ipv6(ip) => return None,
        url::Host::Domain(d)
            if d.eq_ignore_ascii_case("localhost")
                || d.to_ascii_lowercase().ends_with(".localhost") =>
        {
            return None;
        }
        url::Host::Ipv4(ip) if is_private_or_link_local_ipv4(ip) => {
            Some(format!("{ip} is a private/link-local address"))
        }
        url::Host::Ipv6(ip) if is_private_or_link_local_ipv6(ip) => {
            Some(format!("{ip} is a private/link-local address"))
        }
        _ => None,
    }?;

    if let NetworkPolicy::EnforceWithAllowlist(allowed) = &policy {
        // `Url::host_str` brackets an IPv6 literal (`"[fe80::1]"`), which
        // would never match an allowlist entry written the normal way —
        // re-derive the comparison key from `Host`'s own `Display` instead.
        let host = match url.host()? {
            url::Host::Ipv4(ip) => ip.to_string(),
            url::Host::Ipv6(ip) => ip.to_string(),
            url::Host::Domain(d) => d.to_ascii_lowercase(),
        };
        if allowed.contains(&host) {
            return None;
        }
    }

    // Auditable deny event (issue #40): a silent `Option::None`-shaped
    // refusal leaves no record an operator can distinguish from "nothing
    // tried to go there" — every actual denial gets one line here, on the
    // same stderr channel as this crate's other diagnostics (stdout carries
    // the MCP JSON-RPC stream and can't be used for this).
    eprintln!("stapler-mcp: SSRF guard denied navigation to '{url}': {reason}");

    Some(reason)
}

/// A BFS crawl frontier shared by both tools: yields `(url, depth, html)` for
/// every page successfully fetched (skipping disallowed/failed pages rather
/// than aborting), stopping at `max_pages` fetched or `max_depth` hops.
pub(crate) struct Crawler<'a, H: HttpClient> {
    http: &'a H,
    robot: Option<texting_robots::Robot>,
    seed: Url,
    max_depth: u32,
    max_pages: u32,
    policy: NetworkPolicy,
    visited: HashSet<String>,
    queue: VecDeque<(Url, u32)>,
    /// Set by `fetch_and_expand` when its `Err` was caused by a login wall
    /// (401/403, or a 200 that is a login page) rather than a plain failure;
    /// read-and-cleared via `take_auth_hit` so the `Err(Option<u16>)` shape
    /// `docs`/`download_website` already match on stays unchanged.
    auth_hit: Option<AuthRequiredInfo>,
    /// Set when the last fetch returned a body that isn't text; surfaced as a
    /// hard error rather than feeding garbage to the extractor.
    non_text_hit: Option<String>,
}

impl<'a, H: HttpClient> Crawler<'a, H> {
    pub(crate) async fn new(
        http: &'a H,
        seed: Url,
        max_depth: u32,
        max_pages: u32,
        policy: NetworkPolicy,
    ) -> Result<Self, String> {
        if let Some(reason) = blocked_host_reason(&seed, policy.clone()) {
            return Err(format!("refusing to crawl {seed}: {reason}"));
        }
        let robot = fetch_robots(http, &seed).await;
        let mut visited = HashSet::new();
        visited.insert(seed.to_string());
        let mut queue = VecDeque::new();
        queue.push_back((seed.clone(), 0u32));
        Ok(Crawler {
            http,
            robot,
            seed,
            max_depth,
            max_pages,
            policy,
            visited,
            queue,
            auth_hit: None,
            non_text_hit: None,
        })
    }

    pub(crate) fn queue_is_empty(&self) -> bool {
        self.queue.is_empty()
    }

    pub(crate) fn take_non_text_hit(&mut self) -> Option<String> {
        self.non_text_hit.take()
    }

    pub(crate) fn take_auth_hit(&mut self) -> Option<AuthRequiredInfo> {
        self.auth_hit.take()
    }

    fn allowed(&self, url: &Url) -> bool {
        match &self.robot {
            Some(robot) => robot.allowed(url.as_str()),
            None => true,
        }
    }

    /// Pops the next allowed URL from the frontier (silently skipping any
    /// `robots.txt`-disallowed ones), or `None` once `max_pages` already
    /// fetched is reached or the frontier is exhausted.
    pub(crate) fn next_url(&mut self, fetched: usize) -> Option<(Url, u32)> {
        if fetched >= self.max_pages as usize {
            return None;
        }
        while let Some((url, depth)) = self.queue.pop_front() {
            if self.allowed(&url) {
                return Some((url, depth));
            }
        }
        None
    }

    /// Fetches `url` and, if `depth` allows further expansion, enqueues its
    /// same-host links. Returns `Err` on fetch failure (skipped, not fatal
    /// to the whole crawl by most callers — see `fetch_ok`'s doc comment for
    /// what the `Err` payload carries) — separated from `next_url` so a
    /// cache hit (see `read_website`) can skip the network fetch entirely,
    /// at the cost of not discovering that page's links (an accepted,
    /// documented trade-off: crawl discovery only follows links from
    /// freshly-fetched pages). On success, returns `(html, final_url)` —
    /// `final_url` is the post-redirect URL actually served (see
    /// `HttpResponse::final_url`), threaded through for `docs-index`'s
    /// `ChunkRecord.source_url`/`SourceMeta.page_urls` (Epic 6.1).
    pub(crate) async fn fetch_and_expand(
        &mut self,
        url: &Url,
        depth: u32,
    ) -> Result<(String, String), Option<u16>> {
        self.auth_hit = None;
        self.non_text_hit = None;
        let resp = match fetch_ok(self.http, url.as_str()).await {
            Ok(resp) => resp,
            Err(Some(status)) => {
                self.auth_hit = auth::from_status(url.as_str(), status, url.as_str());
                return Err(Some(status));
            }
            Err(None) => return Err(None),
        };
        if let Some(reason) = non_text_reason(&resp.body) {
            self.non_text_hit = Some(reason);
            return Err(None);
        }
        let final_url = resp.final_url.clone();
        let html = decode_body(&resp.body);
        if let Some(info) = auth::detect_auth_wall(url.as_str(), &final_url, &html) {
            // A login page is not content; reported as 401 to existing callers.
            self.auth_hit = Some(info);
            return Err(Some(401));
        }

        if depth < self.max_depth {
            for link in extract_links(&html, url) {
                let link_str = link.to_string();
                if same_host(&link, &self.seed)
                    && !self.visited.contains(&link_str)
                    && blocked_host_reason(&link, self.policy.clone()).is_none()
                {
                    self.visited.insert(link_str);
                    self.queue.push_back((link, depth + 1));
                }
            }
        }

        Ok((html, final_url))
    }
}

#[derive(Serialize, Deserialize)]
struct CachedPage {
    title: String,
    markdown: String,
}

/// Ceiling, across every page a single `read_website` call returns, on how
/// much Markdown comes back inline — sized in characters as a conservative
/// stand-in for tokens (roughly 4 chars/token for English prose, so this
/// stays well clear even on denser text). Chosen well under Claude Code's
/// own ~25,000-token default cap on one MCP tool response
/// (`MAX_MCP_OUTPUT_TOKENS`): one long article, or a several-page crawl
/// where every page is individually modest but the total isn't, would
/// otherwise crowd out the rest of the caller's context — or hit that cap
/// outright. A page that doesn't fit what's left of the budget is saved to
/// disk instead (`ReadWebsitePage::saved_path`), with only a short preview
/// (`DIVERTED_PAGE_PREVIEW_LEN`, not charged against the budget — capped
/// small enough that even `MAX_PAGES_CEILING` diverted pages can't
/// meaningfully add to it) returned in its place. The file is still plain
/// Markdown, so an ordinary file tool can read or grep the full page
/// afterward.
const INLINE_MARKDOWN_BUDGET: usize = 60_000;

/// Preview length left in `markdown` for a page diverted to disk — just
/// enough to judge relevance, not counted against `INLINE_MARKDOWN_BUDGET`.
const DIVERTED_PAGE_PREVIEW_LEN: usize = 300;

/// Diverts `markdown` to a saved file (returning a preview in its place) if
/// it doesn't fit what's left of `remaining_budget`, otherwise returns it
/// unchanged and deducts its length from `remaining_budget` — shared by
/// `read_website`'s cache-hit and fresh-fetch paths so both draw from the
/// same running budget across the whole call.
async fn divert_large_markdown<F: crate::ports::FileStore>(
    fs: &F,
    cache_dir: &str,
    url: &Url,
    markdown: String,
    remaining_budget: &mut usize,
) -> (String, Option<String>) {
    if markdown.len() <= *remaining_budget {
        *remaining_budget -= markdown.len();
        return (markdown, None);
    }

    let saved_path = format!(
        "{cache_dir}/read-website/output/{}.md",
        cache_key_for(url.as_str())
    );
    if fs
        .write_file(&saved_path, markdown.as_bytes())
        .await
        .is_err()
    {
        // Best-effort, same as the fetch cache write below: a save failure
        // shouldn't lose the content, so fall back to returning it inline
        // regardless of budget.
        return (markdown, None);
    }

    (build_preview(&markdown, &saved_path), Some(saved_path))
}

/// Char-boundary-safe: `str` indexing panics mid-UTF-8-sequence, and
/// `DIVERTED_PAGE_PREVIEW_LEN` bytes can land inside a multi-byte character.
fn build_preview(markdown: &str, saved_path: &str) -> String {
    let preview_end = markdown
        .char_indices()
        .nth(DIVERTED_PAGE_PREVIEW_LEN)
        .map(|(i, _)| i)
        .unwrap_or(markdown.len());
    let remaining_chars = markdown.len() - preview_end;
    format!(
        "{}\n\n... [{remaining_chars} more characters truncated — full page saved to {saved_path}]",
        &markdown[..preview_end]
    )
}

const AUTH_FALLBACK_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// `browser` is the fallback for login-gated pages: it shares the daemon's
/// persistent profile (and, if enabled, headed login), which the plain HTTP
/// client has no cookies for.
pub async fn read_website<H, B, F>(
    http: &H,
    browser: &B,
    fs: &F,
    cache_dir: &str,
    input: ReadWebsiteInput,
    policy: NetworkPolicy,
) -> Result<ReadWebsiteOutput, String>
where
    H: HttpClient,
    B: BrowserDriver,
    F: crate::ports::FileStore,
{
    if input.url.is_empty() {
        return Err("url must not be empty".to_string());
    }
    let seed = Url::parse(&input.url).map_err(|e| format!("invalid url: {e}"))?;
    let (max_depth, max_pages) = resolve_limits(input.max_depth, input.max_pages);
    let mut auth_required_urls = Vec::new();
    // Hosts whose browser fallback already failed this call; later pages on
    // them report the HTTP detection without paying for another browser trip.
    let mut fallback_failed_hosts: std::collections::HashSet<String> =
        std::collections::HashSet::new();
    let mut remaining_budget =
        resolve_inline_budget(input.max_inline_chars, input.always_save_to_file);

    let mut crawler = Crawler::new(http, seed, max_depth, max_pages, policy.clone()).await?;
    let mut pages = Vec::new();
    let mut first_non_text: Option<String> = None;

    while let Some((url, depth)) = crawler.next_url(pages.len()) {
        let cache_path = format!(
            "{cache_dir}/read-website/{}.json",
            cache_key_for(url.as_str())
        );

        if let Ok(Some(bytes)) = fs.read_file(&cache_path).await {
            if let Ok(cached) = serde_json::from_slice::<CachedPage>(&bytes) {
                // Cache hit: skip the network fetch entirely (that's the
                // whole point of caching), at the cost of not expanding this
                // page's links further — see `fetch_and_expand`'s doc comment.
                let (markdown, saved_path) = divert_large_markdown(
                    fs,
                    cache_dir,
                    &url,
                    cached.markdown,
                    &mut remaining_budget,
                )
                .await;
                pages.push(ReadWebsitePage {
                    url: url.to_string(),
                    title: cached.title,
                    markdown,
                    saved_path,
                });
                continue;
            }
        }

        let mut cacheable = true;
        let html = match crawler.fetch_and_expand(&url, depth).await {
            Ok((html, _final_url)) => html,
            Err(_) => {
                if let Some(reason) = crawler.take_non_text_hit() {
                    // A binary link mid-crawl (PDF, image) is skipped; only a
                    // run that produced nothing reports the error.
                    if pages.is_empty() && crawler.queue_is_empty() {
                        return Err(format!("{url}: {reason}"));
                    }
                    first_non_text.get_or_insert(format!("{url}: {reason}"));
                    continue;
                }
                let Some(http_info) = crawler.take_auth_hit() else {
                    continue;
                };
                let host = url.host_str().unwrap_or_default().to_ascii_lowercase();
                if fallback_failed_hosts.contains(&host) {
                    auth_required_urls.push(http_info);
                    continue;
                }
                match browser
                    .navigate_and_extract(url.as_str(), AUTH_FALLBACK_TIMEOUT)
                    .await
                {
                    // Authenticated content stays out of the on-disk cache.
                    Ok(extract) if landed_blocked(&extract.final_url, &policy) => {
                        fallback_failed_hosts.insert(host);
                        auth_required_urls.push(http_info);
                        continue;
                    }
                    Ok(extract) => {
                        cacheable = false;
                        extract.html
                    }
                    Err(PortError::AuthRequired(info)) => {
                        fallback_failed_hosts.insert(host);
                        auth_required_urls.push(info);
                        continue;
                    }
                    Err(e @ PortError::BrowserUnavailable(_)) => {
                        return Err(format!("render {url}: {e}"));
                    }
                    Err(_) => {
                        fallback_failed_hosts.insert(host);
                        auth_required_urls.push(http_info);
                        continue;
                    }
                }
            }
        };
        let mut extracted = extract_title_and_markdown(&html, url.as_str());
        let needs_render = match &extracted {
            Err(_) => true,
            Ok((_, md)) => md.trim().chars().count() < MIN_USEFUL_MARKDOWN_CHARS,
        };
        if cacheable && needs_render {
            // JS-rendered page: retry via the browser; keep the HTTP result if that fails.
            if let Ok(rendered) = browser
                .navigate_and_extract(url.as_str(), AUTH_FALLBACK_TIMEOUT)
                .await
            {
                // The browser follows redirects/JS navigations the HTTP path
                // never saw, so re-check where it actually ended up.
                let landed_blocked = landed_blocked(&rendered.final_url, &policy);
                if landed_blocked {
                    // Keep the HTTP result; never surface content from a blocked host.
                } else if let Ok(better) = extract_title_and_markdown(&rendered.html, url.as_str())
                {
                    if better.1.trim().chars().count() > 0 {
                        extracted = Ok(better);
                        cacheable = false;
                    }
                }
            }
        }
        let (title, markdown) = extracted?;

        if cacheable {
            let cached = CachedPage {
                title: title.clone(),
                markdown: markdown.clone(),
            };
            if let Ok(bytes) = serde_json::to_vec(&cached) {
                // Best-effort: a cache write failure shouldn't fail the tool call.
                let _ = fs.write_file(&cache_path, &bytes).await;
            }
        }

        let (markdown, saved_path) =
            divert_large_markdown(fs, cache_dir, &url, markdown, &mut remaining_budget).await;
        pages.push(ReadWebsitePage {
            url: url.to_string(),
            title,
            markdown,
            saved_path,
        });
    }

    if pages.is_empty() && auth_required_urls.is_empty() {
        if let Some(reason) = first_non_text {
            return Err(reason);
        }
    }
    Ok(ReadWebsiteOutput {
        pages,
        auth_required_urls,
    })
}

const DEFAULT_SAVED_PAGE_LINES: usize = 500;
const MAX_SAVED_PAGE_LINES: usize = 2_000;
const DEFAULT_SAVED_PAGE_CONTEXT_LINES: usize = 3;
const MAX_SAVED_PAGE_CONTEXT_LINES: usize = 50;

/// `saved_path` is only ever safe to read back if it's exactly a path
/// `divert_large_markdown` itself could have produced — an allowlist match
/// on the whole shape (`{cache_dir}/read-website/output/<64 lowercase hex
/// chars>.md`) rather than a traversal/canonicalization denylist check,
/// since `read_saved_page`'s caller is the same LLM agent the SSRF guard's
/// own doc comment warns may be steered by previously-fetched content —
/// this must never become a way to read an arbitrary local file.
fn is_valid_saved_page_path(cache_dir: &str, path: &str) -> bool {
    let prefix = format!("{cache_dir}/read-website/output/");
    let Some(rest) = path.strip_prefix(&prefix) else {
        return false;
    };
    let Some(hex) = rest.strip_suffix(".md") else {
        return false;
    };
    hex.len() == 64 && hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Reads back a page `divert_large_markdown` previously saved to disk —
/// either a plain paginated read (line-numbered, like the `Read` tool), or,
/// with `query` set, every matching line plus surrounding context (like
/// `grep -n -C`) — so a caller can find or page through the full content
/// without pulling all of it into its own context, and so the content
/// remains reachable even when the caller isn't on the same machine as this
/// daemon (this file's own local path may not be readable from there).
pub async fn read_saved_page<F: crate::ports::FileStore>(
    fs: &F,
    cache_dir: &str,
    input: ReadSavedPageInput,
) -> Result<ReadSavedPageOutput, String> {
    if !is_valid_saved_page_path(cache_dir, &input.saved_path) {
        return Err(
            "savedPath must be a path previously returned by read_website's savedPath field"
                .to_string(),
        );
    }
    let bytes = fs
        .read_file(&input.saved_path)
        .await
        .map_err(|e| e.to_string())?
        .ok_or_else(|| format!("{}: not found", input.saved_path))?;
    let text = String::from_utf8_lossy(&bytes);
    let lines: Vec<&str> = text.lines().collect();

    Ok(match input.query.filter(|q| !q.is_empty()) {
        Some(query) => search_saved_page(&lines, &query, input.context_lines),
        None => paginate_saved_page(&lines, input.offset, input.limit),
    })
}

fn search_saved_page(
    lines: &[&str],
    query: &str,
    context_lines: Option<usize>,
) -> ReadSavedPageOutput {
    let context = context_lines
        .unwrap_or(DEFAULT_SAVED_PAGE_CONTEXT_LINES)
        .min(MAX_SAVED_PAGE_CONTEXT_LINES);
    ReadSavedPageOutput {
        content: grep_with_context(lines, &query.to_lowercase(), context),
        total_lines: lines.len(),
        truncated: false,
    }
}

fn paginate_saved_page(
    lines: &[&str],
    offset: Option<usize>,
    limit: Option<usize>,
) -> ReadSavedPageOutput {
    let total_lines = lines.len();
    let offset = offset.unwrap_or(1).max(1) - 1;
    let limit = limit
        .unwrap_or(DEFAULT_SAVED_PAGE_LINES)
        .min(MAX_SAVED_PAGE_LINES);
    let start = offset.min(total_lines);
    let end = (offset + limit).min(total_lines);
    ReadSavedPageOutput {
        content: numbered_lines(&lines[start..end], start),
        total_lines,
        truncated: end < total_lines,
    }
}

/// Formats `lines` as `"<1-based line number>: <line>"`, one per line,
/// `first_line_index` being `lines[0]`'s 0-based position in the full file.
fn numbered_lines(lines: &[&str], first_line_index: usize) -> String {
    lines
        .iter()
        .enumerate()
        .map(|(i, line)| format!("{}: {line}", first_line_index + i + 1))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Every line containing `query_lower` (case-insensitive), each with
/// `context` lines of surrounding context, formatted like `grep -n -C`:
/// line-numbered, with a `"--"` separator between non-adjacent/non-
/// overlapping match blocks (merged into one block otherwise, matching
/// grep's own behavior of never repeating a shared context line).
fn grep_with_context(lines: &[&str], query_lower: &str, context: usize) -> String {
    let mut blocks: Vec<(usize, usize)> = Vec::new();
    for (i, line) in lines.iter().enumerate() {
        if !line.to_lowercase().contains(query_lower) {
            continue;
        }
        let start = i.saturating_sub(context);
        let end = (i + context).min(lines.len().saturating_sub(1));
        match blocks.last_mut() {
            Some((_, last_end)) if start <= *last_end + 1 => *last_end = end,
            _ => blocks.push((start, end)),
        }
    }

    blocks
        .into_iter()
        .map(|(start, end)| numbered_lines(&lines[start..=end], start))
        .collect::<Vec<_>>()
        .join("\n--\n")
}

/// Maps a URL to a filesystem path under `save_dir`. Sanitizes the URL's
/// path component against traversal (`..`/`.` segments are dropped
/// entirely) since this path is derived from a possibly-untrusted remote
/// page's URL.
fn save_path_for(save_dir: &str, url: &Url) -> String {
    let raw = url.path().trim_start_matches('/');
    let safe_rel: String = raw
        .split('/')
        .filter(|seg| !seg.is_empty() && *seg != "." && *seg != "..")
        .collect::<Vec<_>>()
        .join("/");
    let safe_rel = if safe_rel.is_empty() {
        "index.html".to_string()
    } else if raw.ends_with('/') {
        format!("{safe_rel}/index.html")
    } else {
        safe_rel
    };
    let host = url.host_str().unwrap_or("unknown-host");
    format!("{save_dir}/{host}/{safe_rel}")
}

pub async fn download_website<H, F>(
    http: &H,
    fs: &F,
    input: DownloadWebsiteInput,
    policy: NetworkPolicy,
) -> Result<DownloadWebsiteOutput, String>
where
    H: HttpClient,
    F: crate::ports::FileStore,
{
    if input.url.is_empty() {
        return Err("url must not be empty".to_string());
    }
    if input.save_dir.is_empty() {
        return Err("saveDir must not be empty".to_string());
    }
    let seed = Url::parse(&input.url).map_err(|e| format!("invalid url: {e}"))?;
    let (max_depth, max_pages) = resolve_limits(input.max_depth, input.max_pages);

    let mut crawler = Crawler::new(http, seed, max_depth, max_pages, policy).await?;
    let mut pages = Vec::new();

    while let Some((url, depth)) = crawler.next_url(pages.len()) {
        let Ok((html, _final_url)) = crawler.fetch_and_expand(&url, depth).await else {
            continue;
        };
        let path = save_path_for(&input.save_dir, &url);
        fs.write_file(&path, html.as_bytes())
            .await
            .map_err(|e| e.to_string())?;
        pages.push(DownloadedPage {
            url: url.to_string(),
            path,
        });
    }

    Ok(DownloadWebsiteOutput { pages })
}

#[cfg(test)]
mod ssrf_guard_tests {
    use super::*;

    fn blocked(url: &str) -> bool {
        blocked_host_reason(&Url::parse(url).unwrap(), NetworkPolicy::Enforce).is_some()
    }

    #[test]
    fn should_allow_loopback_ipv4_literal_when_enforcing() {
        assert!(!blocked("http://127.0.0.1/"));
    }

    #[test]
    fn should_block_link_local_metadata_ipv4_when_enforcing() {
        assert!(blocked("http://169.254.169.254/latest/meta-data/"));
    }

    #[test]
    fn should_block_private_ipv4_ranges_when_enforcing() {
        assert!(blocked("http://10.0.0.1/"));
        assert!(blocked("http://172.16.0.1/"));
        assert!(blocked("http://192.168.1.1/"));
    }

    #[test]
    fn should_allow_localhost_hostname_case_insensitively_when_enforcing() {
        assert!(!blocked("http://localhost/"));
        assert!(!blocked("http://LOCALHOST/"));
        assert!(!blocked("http://foo.localhost/"));
    }

    #[test]
    fn should_allow_loopback_but_block_private_and_link_local_ipv6_when_enforcing() {
        assert!(!blocked("http://[::1]/"));
        assert!(blocked("http://[fc00::1]/"));
        assert!(blocked("http://[fe80::1]/"));
    }

    #[test]
    fn should_allow_ipv4_mapped_loopback_ipv6_when_enforcing() {
        assert!(!blocked("http://[::ffff:127.0.0.1]/"));
    }

    #[test]
    fn should_block_ipv4_mapped_private_ipv6_when_enforcing() {
        assert!(blocked("http://[::ffff:10.0.0.1]/"));
    }

    #[test]
    fn should_allow_entire_0_0_0_0_slash_8_range_when_enforcing() {
        // Not just the exact address `0.0.0.0` — the whole "this network"
        // range resolves like loopback on most OSes, so it's allowed the
        // same way.
        assert!(!blocked("http://0.0.0.0/"));
        assert!(!blocked("http://0.1.2.3/"));
    }

    #[test]
    fn should_allow_ipv4_compatible_loopback_ipv6_but_block_private_when_enforcing() {
        // `::a.b.c.d` (RFC 4291 IPv4-compatible form, distinct from the
        // `::ffff:a.b.c.d` mapped form) resolves the same way as its
        // embedded IPv4 address.
        assert!(blocked("http://[::10.0.0.1]/"));
        assert!(!blocked("http://[::127.0.0.1]/"));
    }

    #[test]
    fn should_allow_public_url_when_enforcing() {
        assert!(!blocked("https://example.com/"));
        assert!(!blocked("https://8.8.8.8/"));
    }

    #[test]
    fn should_allow_every_url_when_policy_allows_private_networks() {
        let seed = Url::parse("http://10.0.0.1/").unwrap();
        assert!(blocked_host_reason(&seed, NetworkPolicy::AllowPrivateNetworks).is_none());
    }

    #[test]
    fn should_allow_only_the_allowlisted_private_host_when_enforcing_with_allowlist() {
        let policy = NetworkPolicy::from_env(None, Some("192.168.1.50".to_string()));
        assert!(
            blocked_host_reason(&Url::parse("http://192.168.1.50/").unwrap(), policy.clone())
                .is_none()
        );
        assert!(
            blocked_host_reason(&Url::parse("http://192.168.1.51/").unwrap(), policy).is_some(),
            "hosts outside the allowlist must still be blocked"
        );
    }

    #[test]
    fn should_match_allowlisted_hosts_case_insensitively() {
        let policy = NetworkPolicy::from_env(None, Some("FE80::1".to_string()));
        assert!(blocked_host_reason(&Url::parse("http://[fe80::1]/").unwrap(), policy).is_none());
    }

    #[test]
    fn should_prefer_allow_private_networks_over_allowlist_when_both_set() {
        let policy = NetworkPolicy::from_env(Some("1".to_string()), Some("nope".to_string()));
        assert_eq!(policy, NetworkPolicy::AllowPrivateNetworks);
    }

    #[test]
    fn should_enforce_with_no_allowlist_when_env_vars_are_unset() {
        assert_eq!(NetworkPolicy::from_env(None, None), NetworkPolicy::Enforce);
    }
}

#[cfg(test)]
mod read_website_output_tests {
    use super::*;
    use crate::ports::{FileStore, PortError};
    use std::cell::RefCell;

    /// Captures the last `write_file` call's path/bytes, like `browser.rs`'s
    /// own `FakeFileStore` — `divert_large_markdown` only ever calls
    /// `write_file`. `fail_writes` exercises the best-effort fallback path.
    struct FakeFileStore {
        last_write: RefCell<Option<(String, Vec<u8>)>>,
        fail_writes: bool,
    }

    impl FakeFileStore {
        fn new() -> Self {
            FakeFileStore {
                last_write: RefCell::new(None),
                fail_writes: false,
            }
        }

        fn failing() -> Self {
            FakeFileStore {
                last_write: RefCell::new(None),
                fail_writes: true,
            }
        }
    }

    impl FileStore for FakeFileStore {
        async fn write_file(&self, path: &str, bytes: &[u8]) -> Result<(), PortError> {
            if self.fail_writes {
                return Err(PortError::Io("simulated write failure".to_string()));
            }
            *self.last_write.borrow_mut() = Some((path.to_string(), bytes.to_vec()));
            Ok(())
        }

        async fn read_file(&self, _path: &str) -> Result<Option<Vec<u8>>, PortError> {
            panic!("not exercised by this test");
        }

        async fn delete_file(&self, _path: &str) -> Result<(), PortError> {
            panic!("not exercised by this test");
        }
    }

    #[tokio::test]
    async fn should_return_markdown_inline_and_deduct_from_budget_when_under_budget() {
        let fs = FakeFileStore::new();
        let url = Url::parse("https://example.com/page").unwrap();
        let small = "hello world".to_string();
        let mut budget = 1_000;

        let (markdown, saved_path) =
            divert_large_markdown(&fs, "/cache", &url, small.clone(), &mut budget).await;

        assert_eq!(markdown, small);
        assert!(saved_path.is_none());
        assert!(fs.last_write.borrow().is_none());
        assert_eq!(budget, 1_000 - small.len());
    }

    #[tokio::test]
    async fn should_save_to_file_and_return_preview_when_over_budget() {
        let fs = FakeFileStore::new();
        let url = Url::parse("https://example.com/page").unwrap();
        let big = "a".repeat(1_000);
        let mut budget = 500;

        let (markdown, saved_path) =
            divert_large_markdown(&fs, "/cache", &url, big.clone(), &mut budget).await;

        let saved_path = saved_path.expect("saved_path should be set");
        assert!(saved_path.starts_with("/cache/read-website/output/"));
        assert!(saved_path.ends_with(".md"));
        assert!(
            markdown.len() < big.len(),
            "returned markdown should be a preview, not the full page"
        );
        assert!(markdown.contains(&saved_path));
        assert_eq!(
            fs.last_write.borrow().as_ref(),
            Some(&(saved_path, big.into_bytes()))
        );
        assert_eq!(
            budget, 500,
            "a diverted page's preview isn't charged against the budget"
        );
    }

    #[tokio::test]
    async fn should_fall_back_to_inline_when_save_fails() {
        let fs = FakeFileStore::failing();
        let url = Url::parse("https://example.com/page").unwrap();
        let big = "a".repeat(1_000);
        let mut budget = 500;

        let (markdown, saved_path) =
            divert_large_markdown(&fs, "/cache", &url, big.clone(), &mut budget).await;

        assert_eq!(markdown, big, "save failure shouldn't lose content");
        assert!(saved_path.is_none());
    }

    #[tokio::test]
    async fn should_not_panic_on_multibyte_char_at_the_preview_boundary() {
        // Every character is 3 UTF-8 bytes, so a byte-offset slice at
        // `DIVERTED_PAGE_PREVIEW_LEN` would land mid-character.
        let fs = FakeFileStore::new();
        let url = Url::parse("https://example.com/page").unwrap();
        let big: String = "世".repeat(DIVERTED_PAGE_PREVIEW_LEN + 500);
        let mut budget = 0;

        let (_, saved_path) = divert_large_markdown(&fs, "/cache", &url, big, &mut budget).await;

        assert!(saved_path.is_some());
    }

    #[test]
    fn should_use_default_budget_when_no_input_options_given() {
        assert_eq!(resolve_inline_budget(None, None), INLINE_MARKDOWN_BUDGET);
    }

    #[test]
    fn should_override_budget_with_max_inline_chars() {
        assert_eq!(resolve_inline_budget(Some(5_000), None), 5_000);
    }

    #[test]
    fn should_clamp_max_inline_chars_to_ceiling() {
        assert_eq!(
            resolve_inline_budget(Some(MAX_INLINE_CHARS_CEILING + 1_000), None),
            MAX_INLINE_CHARS_CEILING
        );
    }

    #[test]
    fn should_zero_budget_when_always_save_to_file_is_set() {
        // Wins even over an explicit maxInlineChars — an intentional
        // "skip inlining entirely" beats a numeric override that happens
        // to also be nonzero.
        assert_eq!(resolve_inline_budget(Some(5_000), Some(true)), 0);
    }
}

#[cfg(test)]
mod read_saved_page_tests {
    use super::*;
    use crate::ports::{FileStore, PortError};
    use std::collections::HashMap;

    const CACHE_DIR: &str = "/cache";
    const VALID_HEX: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcd12";

    fn valid_path() -> String {
        format!("{CACHE_DIR}/read-website/output/{VALID_HEX}.md")
    }

    struct InMemoryFileStore {
        files: HashMap<String, Vec<u8>>,
    }

    impl InMemoryFileStore {
        fn seeded(path: &str, content: &str) -> Self {
            InMemoryFileStore {
                files: HashMap::from([(path.to_string(), content.as_bytes().to_vec())]),
            }
        }
    }

    impl FileStore for InMemoryFileStore {
        async fn write_file(&self, _path: &str, _bytes: &[u8]) -> Result<(), PortError> {
            panic!("not exercised by this test");
        }

        async fn read_file(&self, path: &str) -> Result<Option<Vec<u8>>, PortError> {
            Ok(self.files.get(path).cloned())
        }

        async fn delete_file(&self, _path: &str) -> Result<(), PortError> {
            panic!("not exercised by this test");
        }
    }

    fn input(saved_path: &str) -> ReadSavedPageInput {
        ReadSavedPageInput {
            saved_path: saved_path.to_string(),
            query: None,
            context_lines: None,
            offset: None,
            limit: None,
        }
    }

    #[test]
    fn should_accept_a_well_formed_output_path() {
        assert!(is_valid_saved_page_path(CACHE_DIR, &valid_path()));
    }

    #[test]
    fn should_reject_paths_outside_the_output_directory() {
        assert!(!is_valid_saved_page_path(
            CACHE_DIR,
            &format!("{CACHE_DIR}/read-website/{VALID_HEX}.json")
        ));
        assert!(!is_valid_saved_page_path(CACHE_DIR, "/etc/passwd"));
    }

    #[test]
    fn should_reject_a_traversal_attempt() {
        assert!(!is_valid_saved_page_path(
            CACHE_DIR,
            &format!("{CACHE_DIR}/read-website/output/../../../etc/passwd")
        ));
    }

    #[test]
    fn should_reject_wrong_length_or_non_hex_or_wrong_extension() {
        assert!(!is_valid_saved_page_path(
            CACHE_DIR,
            &format!("{CACHE_DIR}/read-website/output/abcd.md")
        ));
        assert!(!is_valid_saved_page_path(
            CACHE_DIR,
            &format!(
                "{CACHE_DIR}/read-website/output/{}.md",
                "g".repeat(64) // not hex
            )
        ));
        assert!(!is_valid_saved_page_path(
            CACHE_DIR,
            &format!("{CACHE_DIR}/read-website/output/{VALID_HEX}.txt")
        ));
    }

    #[tokio::test]
    async fn should_reject_a_path_not_matching_the_expected_shape() {
        let fs = InMemoryFileStore::seeded(&valid_path(), "irrelevant");

        let err = read_saved_page(&fs, CACHE_DIR, input("/etc/passwd"))
            .await
            .expect_err("arbitrary path should be rejected");

        assert!(err.contains("savedPath"), "unexpected message: {err}");
    }

    #[tokio::test]
    async fn should_return_error_when_saved_file_is_missing() {
        let fs = InMemoryFileStore::seeded("/cache/read-website/output/other.md", "content");

        let err = read_saved_page(&fs, CACHE_DIR, input(&valid_path()))
            .await
            .expect_err("missing file should error");

        assert!(err.contains("not found"), "unexpected message: {err}");
    }

    #[tokio::test]
    async fn should_paginate_with_line_numbers_and_report_truncated() {
        let content = "line1\nline2\nline3\nline4\nline5";
        let fs = InMemoryFileStore::seeded(&valid_path(), content);

        let output = read_saved_page(
            &fs,
            CACHE_DIR,
            ReadSavedPageInput {
                offset: Some(2),
                limit: Some(2),
                ..input(&valid_path())
            },
        )
        .await
        .expect("read should succeed");

        assert_eq!(output.content, "2: line2\n3: line3");
        assert_eq!(output.total_lines, 5);
        assert!(output.truncated);
    }

    #[tokio::test]
    async fn should_not_be_truncated_when_the_last_page_is_reached() {
        let content = "line1\nline2\nline3";
        let fs = InMemoryFileStore::seeded(&valid_path(), content);

        let output = read_saved_page(&fs, CACHE_DIR, input(&valid_path()))
            .await
            .expect("read should succeed");

        assert_eq!(output.content, "1: line1\n2: line2\n3: line3");
        assert!(!output.truncated);
    }

    #[tokio::test]
    async fn should_search_case_insensitively_with_surrounding_context() {
        let content = "a\nb\nNEEDLE\nc\nd\ne\nf\nneedle again\ng";
        let fs = InMemoryFileStore::seeded(&valid_path(), content);

        let output = read_saved_page(
            &fs,
            CACHE_DIR,
            ReadSavedPageInput {
                query: Some("needle".to_string()),
                context_lines: Some(1),
                ..input(&valid_path())
            },
        )
        .await
        .expect("search should succeed");

        // Two separate matches (lines 3 and 8), far enough apart that their
        // 1-line context windows don't touch — two blocks, "--" separated.
        assert_eq!(
            output.content,
            "2: b\n3: NEEDLE\n4: c\n--\n7: f\n8: needle again\n9: g"
        );
        assert!(!output.truncated);
    }

    #[tokio::test]
    async fn should_merge_overlapping_match_context_into_one_block() {
        let content = "a\nneedle\nb\nneedle\nc";
        let fs = InMemoryFileStore::seeded(&valid_path(), content);

        let output = read_saved_page(
            &fs,
            CACHE_DIR,
            ReadSavedPageInput {
                query: Some("needle".to_string()),
                context_lines: Some(2),
                ..input(&valid_path())
            },
        )
        .await
        .expect("search should succeed");

        assert!(
            !output.content.contains("--"),
            "overlapping context windows should merge into a single block: {}",
            output.content
        );
        assert_eq!(output.content, "1: a\n2: needle\n3: b\n4: needle\n5: c");
    }

    #[tokio::test]
    async fn should_return_empty_content_when_search_has_no_matches() {
        let fs = InMemoryFileStore::seeded(&valid_path(), "a\nb\nc");

        let output = read_saved_page(
            &fs,
            CACHE_DIR,
            ReadSavedPageInput {
                query: Some("nope".to_string()),
                ..input(&valid_path())
            },
        )
        .await
        .expect("search should succeed");

        assert_eq!(output.content, "");
    }
}

#[cfg(test)]
mod same_host_tests {
    // Fully-qualified crate path rather than `use super::same_host` —
    // exercises the same call shape `crates/native/src/vault.rs`'s
    // `lookup_domain` (Epic 3.3, ADR-002) now uses, now that `same_host` is
    // `pub`.
    use crate::tools::webcrawl::same_host;
    use url::Url;

    #[test]
    fn same_host_should_return_true_when_hosts_match_across_module_boundary() {
        let a = Url::parse("https://example.com/login").unwrap();
        let b = Url::parse("https://example.com/").unwrap();
        assert!(same_host(&a, &b));
    }

    #[test]
    fn same_host_should_normalize_ipv6_brackets_when_comparing_hosts() {
        // `Url::host_str()` brackets IPv6 literals (`"[::1]"`); the two
        // inputs below are the same address in compressed vs. fully expanded
        // form, so this also confirms `url::Url` normalizes IPv6 hosts
        // before `same_host` ever compares them — see the analogous
        // allowlist comparison bug this guards against at
        // `blocked_host_reason`'s `EnforceWithAllowlist` arm above.
        let a = Url::parse("https://[::1]/login").unwrap();
        let b = Url::parse("https://[0:0:0:0:0:0:0:1]/").unwrap();
        assert!(same_host(&a, &b));
    }
}

#[cfg(test)]
mod read_website_auth_tests {
    use super::*;
    use crate::ports::{FileStore, PageExtract};
    use crate::tools::test_support::FakeBrowserDriver;
    use std::cell::RefCell;

    struct Http {
        status: u16,
        body: &'static str,
        final_url: &'static str,
        /// `(url suffix, status)` overrides, checked before the defaults.
        overrides: Vec<(&'static str, u16)>,
    }

    impl HttpClient for Http {
        async fn get(&self, url: &str, _: &[(String, String)]) -> Result<HttpResponse, PortError> {
            if url.ends_with("/robots.txt") {
                return Err(PortError::Other("no robots".into()));
            }
            if let Some((_, status)) = self.overrides.iter().find(|(s, _)| url.ends_with(s)) {
                return Ok(HttpResponse {
                    status: *status,
                    body: Vec::new(),
                    final_url: url.to_string(),
                });
            }
            Ok(HttpResponse {
                status: self.status,
                body: self.body.as_bytes().to_vec(),
                final_url: self.final_url.to_string(),
            })
        }
    }

    #[derive(Default)]
    struct Fs {
        writes: RefCell<Vec<String>>,
    }

    impl FileStore for Fs {
        async fn write_file(&self, path: &str, _: &[u8]) -> Result<(), PortError> {
            self.writes.borrow_mut().push(path.to_string());
            Ok(())
        }
        async fn read_file(&self, _: &str) -> Result<Option<Vec<u8>>, PortError> {
            Ok(None)
        }
        async fn delete_file(&self, _: &str) -> Result<(), PortError> {
            Ok(())
        }
    }

    const URL: &str = "https://wiki.example.com/page";
    const LOGIN: &str =
        r#"<html><head><title>Sign in</title></head><body><input type="password"></body></html>"#;
    const CONTENT: &str = "<html><head><title>Doc</title></head><body><article><p>Real documentation content that is long enough for readability to keep it.</p></article></body></html>";

    fn input() -> ReadWebsiteInput {
        ReadWebsiteInput {
            url: URL.to_string(),
            max_depth: Some(0),
            max_pages: Some(1),
            max_inline_chars: None,
            always_save_to_file: None,
        }
    }

    async fn run(http: &Http, browser: &FakeBrowserDriver, fs: &Fs) -> ReadWebsiteOutput {
        read_website(
            http,
            browser,
            fs,
            "/cache",
            input(),
            NetworkPolicy::from_env(None, None),
        )
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn should_report_browser_auth_required_instead_of_empty_pages_on_401() {
        let http = Http {
            status: 401,
            body: "",
            final_url: URL,
            overrides: vec![],
        };
        let info = AuthRequiredInfo {
            requested_url: URL.into(),
            final_url: "https://idp.example.com/login".into(),
            auth_host: "idp.example.com".into(),
            hint: None,
        };
        let browser =
            FakeBrowserDriver::new().with_extract(Err(PortError::AuthRequired(info.clone())));
        let out = run(&http, &browser, &Fs::default()).await;
        assert!(out.pages.is_empty());
        assert_eq!(out.auth_required_urls, vec![info]);
    }

    #[tokio::test]
    async fn should_surface_browser_unavailable_instead_of_reporting_auth_required() {
        let http = Http {
            status: 200,
            body: LOGIN,
            final_url: "https://idp.example.com/login",
            overrides: vec![],
        };
        let browser = FakeBrowserDriver::new()
            .with_extract(Err(PortError::BrowserUnavailable("relaunch failed".into())));
        let err = read_website(
            &http,
            &browser,
            &Fs::default(),
            "/cache",
            input(),
            NetworkPolicy::from_env(None, None),
        )
        .await
        .unwrap_err();
        assert!(err.contains("browser unavailable"), "{err}");
    }

    #[tokio::test]
    async fn should_fall_back_to_http_detection_when_browser_fails() {
        let http = Http {
            status: 200,
            body: LOGIN,
            final_url: "https://idp.example.com/login",
            overrides: vec![],
        };
        let browser = FakeBrowserDriver::new().with_extract(Err(PortError::Timeout));
        let out = run(&http, &browser, &Fs::default()).await;
        assert!(out.pages.is_empty());
        assert_eq!(out.auth_required_urls.len(), 1);
        assert_eq!(out.auth_required_urls[0].auth_host, "idp.example.com");
        assert_eq!(out.auth_required_urls[0].requested_url, URL);
    }

    #[tokio::test]
    async fn should_return_browser_content_uncached_when_session_is_valid() {
        let http = Http {
            status: 403,
            body: "",
            final_url: URL,
            overrides: vec![],
        };
        let browser = FakeBrowserDriver::new().with_extract(Ok(PageExtract {
            title: "Doc".into(),
            html: CONTENT.into(),
            text: String::new(),
            final_url: URL.into(),
        }));
        let fs = Fs::default();
        let out = run(&http, &browser, &fs).await;
        assert_eq!(out.pages.len(), 1);
        assert!(out.auth_required_urls.is_empty());
        assert!(
            fs.writes.borrow().is_empty(),
            "authenticated content must not be cached"
        );
    }

    #[tokio::test]
    async fn should_not_touch_browser_for_ordinary_pages() {
        let http = Http {
            status: 200,
            body: CONTENT,
            final_url: URL,
            overrides: vec![],
        };
        let browser = FakeBrowserDriver::new();
        let out = run(&http, &browser, &Fs::default()).await;
        assert_eq!(out.pages.len(), 1);
        assert!(out.auth_required_urls.is_empty());
        assert_eq!(browser.call_count(), 0);
    }

    #[tokio::test]
    async fn should_try_browser_once_per_host_when_fallback_keeps_failing() {
        const SEED: &str = r#"<html><head><title>Doc</title></head><body><article><p>Real documentation content long enough to keep. <a href="/a">a</a> <a href="/b">b</a></p></article></body></html>"#;
        let http = Http {
            status: 200,
            body: SEED,
            final_url: URL,
            overrides: vec![("/a", 403), ("/b", 403)],
        };
        // The fake allows exactly one navigate_and_extract; a second call panics.
        let browser = FakeBrowserDriver::new().with_extract(Err(PortError::Timeout));
        let mut inp = input();
        inp.max_depth = Some(1);
        inp.max_pages = Some(5);
        let out = read_website(
            &http,
            &browser,
            &Fs::default(),
            "/cache",
            inp,
            NetworkPolicy::from_env(None, None),
        )
        .await
        .unwrap();
        assert_eq!(out.auth_required_urls.len(), 2);
        assert_eq!(browser.call_count(), 1);
    }

    struct RawHttp(Vec<u8>);

    impl HttpClient for RawHttp {
        async fn get(&self, url: &str, _: &[(String, String)]) -> Result<HttpResponse, PortError> {
            if url.ends_with("/robots.txt") {
                return Err(PortError::Other("no robots".into()));
            }
            Ok(HttpResponse {
                status: 200,
                body: self.0.clone(),
                final_url: url.to_string(),
            })
        }
    }

    #[tokio::test]
    async fn should_error_instead_of_returning_garbage_when_body_is_still_gzip() {
        let http = RawHttp(vec![
            0x1f, 0x8b, 0x08, 0, 0, 0, 0, 0, 0, 0xff, 0x9c, 0x41, 0x00,
        ]);
        let err = read_website(
            &http,
            &FakeBrowserDriver::new(),
            &Fs::default(),
            "/cache",
            input(),
            NetworkPolicy::from_env(None, None),
        )
        .await
        .unwrap_err();
        assert!(err.contains("gzip"), "{err}");
    }

    #[tokio::test]
    async fn should_fall_back_to_rendered_browser_html_when_http_page_is_title_only() {
        let shell = "<html><head><title>Docs</title></head><body><div id=app></div></body></html>";
        let http = Http {
            status: 200,
            body: shell,
            final_url: URL,
            overrides: vec![],
        };
        let browser = FakeBrowserDriver::new().with_extract(Ok(PageExtract {
            title: "Doc".into(),
            html: CONTENT.into(),
            text: String::new(),
            final_url: URL.into(),
        }));
        let out = run(&http, &browser, &Fs::default()).await;
        assert!(out.pages[0].markdown.contains("Real documentation content"));
    }

    #[tokio::test]
    async fn should_ignore_rendered_page_when_browser_lands_on_a_blocked_host() {
        let shell = "<html><head><title>Docs</title></head><body><div id=app></div></body></html>";
        let http = Http {
            status: 200,
            body: shell,
            final_url: URL,
            overrides: vec![],
        };
        let browser = FakeBrowserDriver::new().with_extract(Ok(PageExtract {
            title: "Doc".into(),
            html: CONTENT.into(),
            text: String::new(),
            final_url: "http://169.254.169.254/latest/meta-data/".into(),
        }));
        let result = read_website(
            &http,
            &browser,
            &Fs::default(),
            "/cache",
            input(),
            NetworkPolicy::from_env(None, None),
        )
        .await;
        if let Ok(out) = result {
            assert!(
                !out.pages
                    .iter()
                    .any(|p| p.markdown.contains("Real documentation content")),
                "content from a blocked host leaked"
            );
        }
        assert_eq!(browser.call_count(), 1);
    }

    #[tokio::test]
    async fn should_not_flag_utf16_bom_body_as_binary() {
        assert!(non_text_reason(&[0xff, 0xfe, b'<', 0, b'h', 0]).is_none());
        assert!(non_text_reason(b"<html>\0</html>").is_some());
    }

    #[tokio::test]
    async fn should_call_browser_once_and_not_cache_rendered_page() {
        let shell = "<html><head><title>Docs</title></head><body><div id=app></div></body></html>";
        let http = Http {
            status: 200,
            body: shell,
            final_url: URL,
            overrides: vec![],
        };
        let browser = FakeBrowserDriver::new().with_extract(Ok(PageExtract {
            title: "Doc".into(),
            html: CONTENT.into(),
            text: String::new(),
            final_url: URL.into(),
        }));
        let fs = Fs::default();
        let _ = run(&http, &browser, &fs).await;
        assert_eq!(browser.call_count(), 1);
        assert!(
            !fs.writes
                .borrow()
                .iter()
                .any(|p| p.contains("/read-website/") && !p.contains("/output/")),
            "rendered page must not be cached: {:?}",
            fs.writes.borrow()
        );
    }

    struct MapHttp(Vec<(&'static str, Vec<u8>)>);

    impl HttpClient for MapHttp {
        async fn get(&self, url: &str, _: &[(String, String)]) -> Result<HttpResponse, PortError> {
            let hit = self.0.iter().find(|(suffix, _)| url.ends_with(suffix));
            Ok(HttpResponse {
                status: if hit.is_some() { 200 } else { 404 },
                body: hit.map(|(_, b)| b.clone()).unwrap_or_default(),
                final_url: url.to_string(),
            })
        }
    }

    #[tokio::test]
    async fn should_skip_binary_link_mid_crawl_and_keep_other_pages() {
        let seed = r#"<html><head><title>Doc</title></head><body><article><p>Real documentation content that is long enough for readability to keep it. <a href="/a.pdf">pdf</a></p></article></body></html>"#;
        let http = MapHttp(vec![
            ("/a.pdf", b"%PDF-1.4\0\0\0binary".to_vec()),
            ("/page", seed.as_bytes().to_vec()),
        ]);
        let mut inp = input();
        inp.max_depth = Some(1);
        inp.max_pages = Some(5);
        let out = read_website(
            &http,
            &FakeBrowserDriver::new(),
            &Fs::default(),
            "/cache",
            inp,
            NetworkPolicy::from_env(None, None),
        )
        .await
        .expect("a binary link must not abort the crawl");
        assert_eq!(out.pages.len(), 1);
    }

    #[test]
    fn decode_body_should_decode_utf16_le_with_bom() {
        let mut body = vec![0xff, 0xfe];
        for u in "<p>hi</p>".encode_utf16() {
            body.extend_from_slice(&u.to_le_bytes());
        }
        assert_eq!(decode_body(&body), "<p>hi</p>");
    }

    #[tokio::test]
    async fn should_not_return_content_when_auth_fallback_lands_on_blocked_host() {
        let http = Http {
            status: 401,
            body: "",
            final_url: URL,
            overrides: vec![],
        };
        let browser = FakeBrowserDriver::new().with_extract(Ok(PageExtract {
            title: "x".into(),
            html: CONTENT.into(),
            text: String::new(),
            final_url: "http://169.254.169.254/".into(),
        }));
        let out = run(&http, &browser, &Fs::default()).await;
        assert!(out.pages.is_empty());
    }
}
