use std::{
    io,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    sync::Arc,
    time::{Duration, Instant},
};

use reqwest::{
    Certificate, Client, ClientBuilder, Method, Response, StatusCode,
    dns::{Name, Resolve, Resolving},
    header::{
        ACCEPT, ACCEPT_ENCODING, AUTHORIZATION, CONTENT_ENCODING, CONTENT_TYPE, HeaderValue,
        LOCATION,
    },
};
use tokio::{net::lookup_host, sync::Semaphore, time::timeout};
use url::{Host, Url};

use crate::rate_limit::Network;

const DEADLINE: Duration = Duration::from_secs(8);
const MAX_HOPS: u8 = 3;
const MAX_ADDRESSES: usize = 16;
const MAX_URL: usize = 4096;
const MAX_HEADERS: usize = 16 * 1024;
/// Response bytes read when looking for a page title and preview metadata.
pub(crate) const MAX_TITLE_BYTES: usize = 128 * 1024;
/// Largest image response read for a preview thumbnail.
pub(crate) const MAX_IMAGE_BYTES: usize = 2 * 1024 * 1024;
const MAX_TITLE_CHARS: usize = 160;
const MAX_CONNECTOR_NETWORKS: usize = 16;

pub(crate) struct Fetcher {
    permits: Semaphore,
    reach: Reach,
}

/// The start of a fetched HTML page.
pub(crate) struct Page {
    pub(crate) title: Option<String>,
    /// The final URL after redirects. Relative preview URLs resolve against it.
    pub(crate) url: Url,
    /// The bytes read up to the end of the document head, for preview metadata. Empty unless
    /// requested.
    pub(crate) head: Vec<u8>,
}

/// Why a preview image could not be fetched.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ImageFailure {
    Fetch(Failure),
    /// The response exceeds `MAX_IMAGE_BYTES`.
    TooLarge,
    /// The response is not a raster image type that previews accept, for example SVG or HTML.
    Unsupported,
}

impl From<Failure> for ImageFailure {
    fn from(failure: Failure) -> Self {
        Self::Fetch(failure)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Failure {
    Blocked,
    Busy,
    Dns,
    Timeout,
    Connection,
    Protocol,
    /// The response was not an HTML document.
    NotHtml,
}

#[derive(serde::Serialize)]
pub(crate) struct Probe {
    pub(crate) status: u16,
    pub(crate) redirects: u8,
    pub(crate) elapsed_ms: u64,
}

impl Fetcher {
    pub(crate) fn new() -> Self {
        Self {
            permits: Semaphore::new(4),
            reach: Reach::default(),
        }
    }

    /// A fetcher that also reaches `http://127.0.0.1:<port>`, for synthetic local servers in unit
    /// tests. Every other address, including other loopback ports, stays refused.
    #[cfg(test)]
    pub(crate) fn with_test_port(port: u16) -> Self {
        Self {
            permits: Semaphore::new(4),
            reach: Reach {
                test_port: Some(port),
            },
        }
    }

    pub(crate) async fn probe(&self, target: &str) -> Result<Probe, Failure> {
        let _permit = self.permits.try_acquire().map_err(|_| Failure::Busy)?;
        let started = Instant::now();
        let url = parse_url(target)?;
        let (response, redirects) = timeout(DEADLINE, follow(url, Mode::Probe, self.reach))
            .await
            .map_err(|_| Failure::Timeout)??;
        Ok(Probe {
            status: response.status().as_u16(),
            redirects,
            elapsed_ms: started.elapsed().as_millis() as u64,
        })
    }

    /// Fetches the start of an HTML page and extracts its title as plain text. With `head`, it
    /// keeps reading to the end of the document head and returns those bytes for preview
    /// metadata, so the title and the preview share one page request. Each redirect hop is
    /// revalidated, and at most `MAX_TITLE_BYTES` are read.
    pub(crate) async fn fetch_page(&self, target: &str, head: bool) -> Result<Page, Failure> {
        let _permit = self.permits.try_acquire().map_err(|_| Failure::Busy)?;
        let url = self.reach.parse(target)?;
        timeout(DEADLINE, async {
            let (mut response, _) = follow(url, Mode::Page, self.reach).await?;
            if !response.status().is_success() {
                return Err(Failure::Protocol);
            }
            if response
                .headers()
                .get(CONTENT_ENCODING)
                .is_some_and(|value| !value.as_bytes().eq_ignore_ascii_case(b"identity"))
            {
                return Err(Failure::Protocol);
            }
            let content_type = media_type(&response);
            let media = content_type.split(';').next().unwrap_or_default().trim();
            if !matches!(media, "text/html" | "application/xhtml+xml") {
                return Err(Failure::NotHtml);
            }
            let latin1 = content_type
                .split(';')
                .filter_map(|parameter| parameter.trim().strip_prefix("charset="))
                .any(|charset| {
                    matches!(
                        charset.trim_matches('"'),
                        "iso-8859-1" | "latin1" | "windows-1252"
                    )
                });
            let final_url = response.url().clone();
            let mut body = Vec::new();
            while body.len() < MAX_TITLE_BYTES {
                let Some(chunk) = response.chunk().await.map_err(request_failure)? else {
                    break;
                };
                let room = MAX_TITLE_BYTES - body.len();
                // Search only the new bytes and a short overlap for the end marker.
                let from = body.len().saturating_sub(8);
                body.extend_from_slice(&chunk[..chunk.len().min(room)]);
                let rest = &body[from..];
                let done = if head {
                    find_ignore_case(rest, b"</head").is_some()
                        || find_ignore_case(rest, b"<body").is_some()
                } else {
                    find_ignore_case(rest, b"</title").is_some()
                };
                if done {
                    break;
                }
            }
            Ok(Page {
                title: extract_title(&body, latin1),
                url: final_url,
                head: if head { body } else { Vec::new() },
            })
        })
        .await
        .map_err(|_| Failure::Timeout)?
    }

    /// Fetches one preview image through the same public address policy, with every redirect
    /// revalidated. Only raster image responses of at most `MAX_IMAGE_BYTES` are read; SVG,
    /// HTML, and other documents are refused before their body is read.
    pub(crate) async fn fetch_image(&self, target: &str) -> Result<Vec<u8>, ImageFailure> {
        let _permit = self.permits.try_acquire().map_err(|_| Failure::Busy)?;
        let url = self.reach.parse(target)?;
        timeout(DEADLINE, async {
            let (mut response, _) = follow(url, Mode::Image, self.reach).await?;
            if !response.status().is_success() {
                return Err(Failure::Protocol.into());
            }
            if response
                .headers()
                .get(CONTENT_ENCODING)
                .is_some_and(|value| !value.as_bytes().eq_ignore_ascii_case(b"identity"))
            {
                return Err(Failure::Protocol.into());
            }
            let content_type = media_type(&response);
            let media = content_type.split(';').next().unwrap_or_default().trim();
            let raster = (media.starts_with("image/") && !media.contains("svg"))
                || matches!(media, "" | "application/octet-stream");
            if !raster {
                return Err(ImageFailure::Unsupported);
            }
            if response
                .content_length()
                .is_some_and(|length| length > MAX_IMAGE_BYTES as u64)
            {
                return Err(ImageFailure::TooLarge);
            }
            let mut body = Vec::new();
            while let Some(chunk) = response.chunk().await.map_err(request_failure)? {
                if body.len() + chunk.len() > MAX_IMAGE_BYTES {
                    return Err(ImageFailure::TooLarge);
                }
                body.extend_from_slice(&chunk);
            }
            Ok(body)
        })
        .await
        .map_err(|_| Failure::Timeout)?
    }

    /// Posts JSON to a configured webhook. Redirects are never followed.
    pub(crate) async fn deliver(&self, webhook: &Webhook, json: Vec<u8>) -> Result<(), Failure> {
        let _permit = self.permits.try_acquire().map_err(|_| Failure::Busy)?;
        timeout(DEADLINE, async {
            let client = match &webhook.connector {
                Some(connector) => connector_client(&webhook.url, connector).await?,
                None => pinned_client(&webhook.url).await?,
            };
            let mut request = client
                .post(webhook.url.clone())
                .header(CONTENT_TYPE, "application/json")
                .body(json);
            if let Some(authorization) = &webhook.authorization {
                request = request.header(AUTHORIZATION, authorization.clone());
            }
            let response = request.send().await.map_err(request_failure)?;
            check_headers(&response)?;
            if response.status().is_success() {
                Ok(())
            } else {
                Err(Failure::Protocol)
            }
        })
        .await
        .map_err(|_| Failure::Timeout)?
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    /// HEAD with a one-byte GET fallback for health checks.
    Probe,
    /// A GET request for an HTML page.
    Page,
    /// A GET request for a preview image.
    Image,
}

/// Addresses beyond the public policy that a fetcher may reach. Production fetchers reach
/// none; the field exists only in unit tests, so release builds carry no exception.
#[derive(Clone, Copy, Default)]
struct Reach {
    #[cfg(test)]
    test_port: Option<u16>,
}

impl Reach {
    #[cfg(test)]
    fn test_origin(self, url: &Url) -> bool {
        self.test_port.is_some()
            && url.scheme() == "http"
            && url.host() == Some(Host::Ipv4(Ipv4Addr::LOCALHOST))
            && url.port() == self.test_port
            && url.username().is_empty()
            && url.password().is_none()
    }

    #[cfg(not(test))]
    fn test_origin(self, _: &Url) -> bool {
        false
    }

    fn parse(self, value: &str) -> Result<Url, Failure> {
        match Url::parse(value) {
            Ok(url) if self.test_origin(&url) => Ok(url),
            _ => parse_url(value),
        }
    }

    fn validate(self, url: Url) -> Result<Url, Failure> {
        if self.test_origin(&url) {
            return Ok(url);
        }
        validate_url(url)
    }

    async fn client(self, url: &Url) -> Result<Client, Failure> {
        if self.test_origin(url) {
            return base_builder().build().map_err(|_| Failure::Protocol);
        }
        pinned_client(url).await
    }
}

async fn follow(mut url: Url, mode: Mode, reach: Reach) -> Result<(Response, u8), Failure> {
    let mut method = match mode {
        Mode::Probe => Method::HEAD,
        Mode::Page | Mode::Image => Method::GET,
    };
    for hops in 0..=MAX_HOPS {
        let client = reach.client(&url).await?;
        let mut response = send(&client, method.clone(), url.clone(), mode).await?;
        if method == Method::HEAD
            && matches!(
                response.status(),
                StatusCode::METHOD_NOT_ALLOWED | StatusCode::NOT_IMPLEMENTED
            )
        {
            method = Method::GET;
            drop(response);
            response = send(&client, method.clone(), url.clone(), mode).await?;
        }
        if !matches!(response.status().as_u16(), 301 | 302 | 303 | 307 | 308) {
            return Ok((response, hops));
        }
        if hops == MAX_HOPS {
            return Err(Failure::Protocol);
        }
        let mut locations = response.headers().get_all(LOCATION).iter();
        let location = locations
            .next()
            .and_then(|value| value.to_str().ok())
            .filter(|value| !value.is_empty() && value.len() <= MAX_URL)
            .ok_or(Failure::Protocol)?;
        if locations.next().is_some() {
            return Err(Failure::Protocol);
        }
        let next = url.join(location).map_err(|_| Failure::Protocol)?;
        url = reach.validate(next)?;
    }
    Err(Failure::Protocol)
}

async fn send(client: &Client, method: Method, url: Url, mode: Mode) -> Result<Response, Failure> {
    let mut request = client.request(method.clone(), url);
    match mode {
        Mode::Probe if method == Method::GET => request = request.header("range", "bytes=0-0"),
        Mode::Probe => {}
        Mode::Page => request = request.header(ACCEPT, "text/html, application/xhtml+xml"),
        Mode::Image => {
            request = request.header(ACCEPT, "image/png, image/jpeg, image/webp, image/gif")
        }
    }
    let response = request.send().await.map_err(request_failure)?;
    check_headers(&response)?;
    Ok(response)
}

/// The lowercase `Content-Type` value, or an empty string.
fn media_type(response: &Response) -> String {
    response
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_ascii_lowercase()
}

fn check_headers(response: &Response) -> Result<(), Failure> {
    let size: usize = response
        .headers()
        .iter()
        .map(|(name, value)| name.as_str().len() + value.len() + 4)
        .sum();
    if size <= MAX_HEADERS {
        Ok(())
    } else {
        Err(Failure::Protocol)
    }
}

fn request_failure(error: reqwest::Error) -> Failure {
    if error.is_timeout() {
        Failure::Timeout
    } else if error.is_connect() {
        Failure::Connection
    } else {
        Failure::Protocol
    }
}

fn parse_url(value: &str) -> Result<Url, Failure> {
    if !crate::input::valid_target(value) {
        return Err(Failure::Blocked);
    }
    validate_url(Url::parse(value).map_err(|_| Failure::Blocked)?)
}

fn validate_url(mut url: Url) -> Result<Url, Failure> {
    let expected_port = match url.scheme() {
        "http" => 80,
        "https" => 443,
        _ => return Err(Failure::Blocked),
    };
    if url.as_str().len() > MAX_URL
        || !url.username().is_empty()
        || url.password().is_some()
        || url.port_or_known_default() != Some(expected_port)
        || url.host().is_none()
    {
        return Err(Failure::Blocked);
    }
    url.set_fragment(None);
    Ok(url)
}

struct DenyUnpinned;

impl Resolve for DenyUnpinned {
    fn resolve(&self, _: Name) -> Resolving {
        Box::pin(async { Err(io::Error::other("unpinned resolver request").into()) })
    }
}

fn base_builder() -> ClientBuilder {
    Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .referer(false)
        .http1_only()
        .http1_max_headers(64)
        .pool_max_idle_per_host(0)
        .dns_resolver(Arc::new(DenyUnpinned))
        .connect_timeout(Duration::from_secs(2))
        .read_timeout(Duration::from_secs(3))
        .user_agent("ShortCircuit")
        .default_headers(
            [(ACCEPT_ENCODING, "identity".parse().expect("valid encoding"))]
                .into_iter()
                .collect(),
        )
}

/// A client restricted to validated public addresses on port 80 or 443.
async fn pinned_client(url: &Url) -> Result<Client, Failure> {
    let port = url.port_or_known_default().ok_or(Failure::Blocked)?;
    let mut builder = base_builder();
    match url.host().ok_or(Failure::Blocked)? {
        Host::Ipv4(ip) if public_ipv4(ip) => {}
        Host::Ipv6(ip) if public_ipv6(ip) => {}
        Host::Domain(name) => {
            let canonical = name.trim_end_matches('.');
            if !canonical.contains('.')
                || canonical.ends_with(".localhost")
                || canonical.ends_with(".local")
            {
                return Err(Failure::Blocked);
            }
            let absolute = format!("{canonical}.");
            let candidates = lookup_host((absolute.as_str(), port))
                .await
                .map_err(|_| Failure::Dns)?;
            let addresses = approved_addresses(candidates, |ip| match ip {
                IpAddr::V4(ip) => public_ipv4(ip),
                IpAddr::V6(ip) => public_ipv6(ip),
            })?;
            builder = builder.resolve_to_addrs(name, &addresses);
        }
        _ => return Err(Failure::Blocked),
    }
    builder.build().map_err(|_| Failure::Protocol)
}

/// A client restricted to the connector's pinned origin and address ranges.
async fn connector_client(url: &Url, connector: &Connector) -> Result<Client, Failure> {
    if !connector.matches(url) {
        return Err(Failure::Blocked);
    }
    let mut builder = base_builder();
    for root in &connector.roots {
        builder = builder.add_root_certificate(root.clone());
    }
    match url.host().ok_or(Failure::Blocked)? {
        Host::Ipv4(ip) if connector.permits(IpAddr::V4(ip)) => {}
        Host::Ipv6(ip) if connector.permits(IpAddr::V6(ip)) => {}
        Host::Domain(name) => {
            let absolute = format!("{}.", name.trim_end_matches('.'));
            let candidates = lookup_host((absolute.as_str(), connector.port))
                .await
                .map_err(|_| Failure::Dns)?;
            let addresses = connector_addresses(connector, candidates)?;
            builder = builder.resolve_to_addrs(name, &addresses);
        }
        _ => return Err(Failure::Blocked),
    }
    builder.build().map_err(|_| Failure::Protocol)
}

/// The resolved addresses of a connector host, accepted only if all of them lie in its ranges.
fn connector_addresses(
    connector: &Connector,
    candidates: impl Iterator<Item = SocketAddr>,
) -> Result<Vec<SocketAddr>, Failure> {
    approved_addresses(candidates, |ip| connector.permits(ip))
}

/// Accepts a DNS answer only if every address passes `allowed`.
fn approved_addresses(
    values: impl Iterator<Item = SocketAddr>,
    allowed: impl Fn(IpAddr) -> bool,
) -> Result<Vec<SocketAddr>, Failure> {
    let mut addresses = Vec::new();
    for address in values {
        if !allowed(address.ip()) || address.port() == 0 {
            return Err(Failure::Blocked);
        }
        if !addresses.contains(&address) {
            if addresses.len() == MAX_ADDRESSES {
                return Err(Failure::Dns);
            }
            addresses.push(address);
        }
    }
    if addresses.is_empty() {
        return Err(Failure::Dns);
    }
    Ok(addresses)
}

fn public_ipv4(ip: Ipv4Addr) -> bool {
    !matches!(
        ip.octets(),
        [0 | 10 | 127 | 224..=255, ..]
            | [100, 64..=127, ..]
            | [169, 254, ..]
            | [172, 16..=31, ..]
            | [192, 0, 0 | 2, _]
            | [192, 31, 196, _]
            | [192, 52, 193, _]
            | [192, 88, 99, _]
            | [192, 168, ..]
            | [192, 175, 48, _]
            | [198, 18 | 19, ..]
            | [198, 51, 100, _]
            | [203, 0, 113, _]
    )
}

fn public_ipv6(ip: Ipv6Addr) -> bool {
    if let Some(mapped) = ip.to_ipv4_mapped() {
        return public_ipv4(mapped);
    }
    let [first, second, third, ..] = ip.segments();
    (0x2000..=0x3fff).contains(&first)
        && !matches!(
            (first, second, third),
            (0x2001, 0..=0x01ff | 0x0db8, _)
                | (0x2002, _, _)
                | (0x3fff, 0..=0x0fff, _)
                | (0x2620, 0x004f, 0x8000)
        )
}

/// A webhook destination. Without a connector it follows the public address policy.
pub(crate) struct Webhook {
    url: Url,
    authorization: Option<HeaderValue>,
    connector: Option<Connector>,
}

impl std::fmt::Debug for Webhook {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Webhook")
            .field("origin", &self.origin())
            .field("connector", &self.connector.is_some())
            .finish_non_exhaustive()
    }
}

impl Webhook {
    pub(crate) fn new(
        url: &str,
        authorization: Option<&str>,
        connector: Option<Connector>,
    ) -> Result<Self, &'static str> {
        let invalid = "the notification webhook requires a valid HTTPS URL";
        if !crate::input::valid_target(url) {
            return Err(invalid);
        }
        let mut url = Url::parse(url).map_err(|_| invalid)?;
        if url.scheme() != "https" || !url.username().is_empty() || url.password().is_some() {
            return Err(invalid);
        }
        url.set_fragment(None);
        match &connector {
            Some(connector) if !connector.matches(&url) => {
                return Err("the notification webhook must use the connector origin");
            }
            Some(_) => {}
            None => {
                url = validate_url(url).map_err(|_| {
                    "the notification webhook must use port 443 unless a connector is configured"
                })?;
            }
        }
        let authorization = authorization
            .map(|value| {
                let mut header = HeaderValue::from_str(value)
                    .map_err(|_| "the webhook authorization contains invalid characters")?;
                header.set_sensitive(true);
                Ok::<_, &'static str>(header)
            })
            .transpose()?;
        Ok(Self {
            url,
            authorization,
            connector,
        })
    }

    /// The scheme, host, and port only, for display.
    pub(crate) fn origin(&self) -> String {
        self.url.origin().ascii_serialization()
    }

    pub(crate) fn uses_connector(&self) -> bool {
        self.connector.is_some()
    }

    /// Whether a webhook without a connector names a literal address that delivery would refuse.
    /// Names are resolved and checked when each delivery connects.
    pub(crate) fn targets_private_literal(&self) -> bool {
        self.connector.is_none()
            && match self.url.host() {
                Some(Host::Ipv4(ip)) => !public_ipv4(ip),
                Some(Host::Ipv6(ip)) => !public_ipv6(ip),
                Some(Host::Domain(name)) => {
                    let name = name.trim_end_matches('.');
                    !name.contains('.') || name.ends_with(".localhost") || name.ends_with(".local")
                }
                None => true,
            }
    }
}

/// Whether a value can be sent as an `Authorization` header.
pub(crate) fn valid_authorization(value: &str) -> bool {
    !value.is_empty() && value.len() <= 4096 && HeaderValue::from_str(value).is_ok()
}

/// One explicitly trusted internal HTTPS origin and the address ranges it may resolve to.
/// The connector applies only to webhook delivery. Probes and title lookups never use it.
#[derive(Clone)]
pub(crate) struct Connector {
    host: String,
    port: u16,
    networks: Vec<Network>,
    roots: Vec<Certificate>,
}

impl Connector {
    pub(crate) fn new(
        origin: &str,
        networks: &str,
        certificates: Option<&[u8]>,
    ) -> Result<Self, &'static str> {
        let invalid_origin = "NOTIFICATION_CONNECTOR_ORIGIN must be a bare HTTPS origin";
        let url = Url::parse(origin).map_err(|_| invalid_origin)?;
        if url.scheme() != "https"
            || !url.username().is_empty()
            || url.password().is_some()
            || url.path() != "/"
            || url.query().is_some()
            || url.fragment().is_some()
        {
            return Err(invalid_origin);
        }
        let host = url.host_str().ok_or(invalid_origin)?.to_owned();
        let port = url.port_or_known_default().ok_or(invalid_origin)?;
        let invalid_networks =
            "NOTIFICATION_CONNECTOR_NETWORKS must list 1 to 16 private CIDR networks";
        let networks = networks
            .split(',')
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(|value| Network::parse(value, invalid_networks))
            .collect::<Result<Vec<_>, _>>()?;
        if networks.is_empty() || networks.len() > MAX_CONNECTOR_NETWORKS {
            return Err(invalid_networks);
        }
        for network in &networks {
            let (base, prefix) = network.base();
            let broad = match base {
                IpAddr::V4(_) => prefix < 8,
                IpAddr::V6(_) => prefix < 16,
            };
            if broad || never_connector(base) {
                return Err(invalid_networks);
            }
        }
        let invalid_roots = "NOTIFICATION_CONNECTOR_CA_FILE must contain PEM certificates";
        let roots = match certificates {
            Some(pem) => {
                let roots = Certificate::from_pem_bundle(pem).map_err(|_| invalid_roots)?;
                if roots.is_empty() {
                    return Err(invalid_roots);
                }
                roots
            }
            None => Vec::new(),
        };
        let connector = Self {
            host,
            port,
            networks,
            roots,
        };
        // A literal address must already fall inside the pinned ranges.
        let literal = match url.host() {
            Some(Host::Ipv4(ip)) => Some(IpAddr::V4(ip)),
            Some(Host::Ipv6(ip)) => Some(IpAddr::V6(ip)),
            _ => None,
        };
        if literal.is_some_and(|ip| !connector.permits(ip)) {
            return Err(
                "NOTIFICATION_CONNECTOR_ORIGIN must resolve inside NOTIFICATION_CONNECTOR_NETWORKS",
            );
        }
        Ok(connector)
    }

    fn matches(&self, url: &Url) -> bool {
        url.scheme() == "https"
            && url.host_str() == Some(self.host.as_str())
            && url.port_or_known_default() == Some(self.port)
    }

    fn permits(&self, ip: IpAddr) -> bool {
        let ip = ip.to_canonical();
        !never_connector(ip) && self.networks.iter().any(|network| network.contains(ip))
    }
}

/// Loopback, link-local, unspecified, and multicast addresses are never connector targets.
fn never_connector(ip: IpAddr) -> bool {
    match ip.to_canonical() {
        IpAddr::V4(ip) => {
            ip.is_loopback() || ip.is_link_local() || ip.is_unspecified() || ip.is_multicast()
        }
        IpAddr::V6(ip) => {
            ip.is_loopback()
                || ip.is_unspecified()
                || ip.is_multicast()
                || (ip.segments()[0] & 0xffc0) == 0xfe80
        }
    }
}

pub(crate) fn find_ignore_case(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window.eq_ignore_ascii_case(needle))
}

/// Extracts the first `<title>` element as normalized plain text of at most 160 characters.
pub(crate) fn extract_title(body: &[u8], latin1: bool) -> Option<String> {
    let mut start = 0;
    let open = loop {
        let found = start + find_ignore_case(&body[start..], b"<title")?;
        let next = body.get(found + 6).copied();
        if matches!(next, Some(b'>' | b' ' | b'\t' | b'\n' | b'\r' | b'/')) {
            break found;
        }
        start = found + 6;
    };
    let content = open + body[open..].iter().position(|byte| *byte == b'>')? + 1;
    let end = content + find_ignore_case(&body[content..], b"</title")?;
    let raw = &body[content..end];
    let text: String = if latin1 {
        raw.iter().map(|byte| char::from(*byte)).collect()
    } else {
        String::from_utf8_lossy(raw).into_owned()
    };
    let decoded = decode_entities(&text);
    let mut normalized = String::with_capacity(decoded.len().min(4 * MAX_TITLE_CHARS));
    let mut count = 0;
    for word in decoded.split_whitespace() {
        let word: String = word.chars().filter(|ch| !ch.is_control()).collect();
        if word.is_empty() {
            continue;
        }
        if !normalized.is_empty() {
            if count == MAX_TITLE_CHARS {
                break;
            }
            normalized.push(' ');
            count += 1;
        }
        for ch in word.chars() {
            if count == MAX_TITLE_CHARS {
                break;
            }
            normalized.push(ch);
            count += 1;
        }
    }
    let normalized = normalized.trim().to_owned();
    (!normalized.is_empty()).then_some(normalized)
}

/// Decodes the named entities `&amp;`, `&lt;`, `&gt;`, `&quot;`, `&apos;`, and `&nbsp;` and
/// numeric character references that name a printable character. Anything else is kept as
/// written. The input is untrusted page text, so offsets are only taken at ASCII bytes, which
/// are always character boundaries.
pub(crate) fn decode_entities(text: &str) -> String {
    let mut output = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(position) = rest.find('&') {
        output.push_str(&rest[..position]);
        rest = &rest[position..];
        // The longest accepted reference, `&#x10FFFF;`, ends within the first 12 bytes.
        let Some(end) = rest.bytes().take(12).position(|byte| byte == b';') else {
            output.push('&');
            rest = &rest[1..];
            continue;
        };
        let entity = &rest[1..end];
        let decoded = match entity {
            "amp" => Some('&'),
            "lt" => Some('<'),
            "gt" => Some('>'),
            "quot" => Some('"'),
            "apos" => Some('\''),
            "nbsp" => Some(' '),
            _ => entity
                .strip_prefix("#x")
                .or_else(|| entity.strip_prefix("#X"))
                .map(|hex| u32::from_str_radix(hex, 16))
                .or_else(|| entity.strip_prefix('#').map(str::parse::<u32>))
                .and_then(Result::ok)
                .and_then(char::from_u32)
                .filter(|ch| !ch.is_control()),
        };
        match decoded {
            Some(ch) => {
                output.push(ch);
                rest = &rest[end + 1..];
            }
            None => {
                output.push('&');
                rest = &rest[1..];
            }
        }
    }
    output.push_str(rest);
    output
}

/// Deterministic pseudo-random inputs for the property tests of the HTML helpers here and in
/// `previews`. The parts mix markup tokens, entity fragments, ASCII, multi-byte UTF-8, and stray
/// bytes that are invalid UTF-8 or Latin-1 text.
#[cfg(test)]
pub(crate) mod generated {
    const PARTS: &[&[u8]] = &[
        b"&",
        b";",
        b"#",
        b"#x",
        b"#X",
        b"amp",
        b"lt",
        b"nbsp",
        b"quot",
        b"x1F600",
        b"65",
        b"<title>",
        b"</title>",
        b"<TITLE lang=en>",
        b"<title",
        b"<meta ",
        b"property=",
        b"name=",
        b"content=",
        b"og:image",
        b"twitter:image",
        b"<link ",
        b"rel=icon ",
        b"rel=\"apple-touch-icon\" ",
        b"href=",
        b"type=image/svg+xml ",
        b"\"",
        b"'",
        b"=",
        b">",
        b"<",
        b"/",
        b"<!--",
        b"-->",
        b"<script>",
        b"</script>",
        b"</head>",
        b"<body>",
        b" ",
        b"\t",
        b"\n",
        b"\r",
        b"\0",
        b"\x7f",
        b"a",
        b"aaaaaaaaaa",
        b"https://img.example/a.png",
        "\u{20ac}".as_bytes(),
        "\u{e9}".as_bytes(),
        "\u{1f600}".as_bytes(),
        "\u{202e}".as_bytes(),
        "\u{fffd}".as_bytes(),
        "\u{80}".as_bytes(),
        b"\xc3",
        b"\xe2\x82",
        b"\xe9",
        b"\xff",
        b"\x80",
    ];

    pub(crate) struct Inputs(u64);

    impl Inputs {
        pub(crate) fn new(seed: u64) -> Self {
            Self(seed | 1)
        }

        /// xorshift64*.
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 >> 12;
            self.0 ^= self.0 << 25;
            self.0 ^= self.0 >> 27;
            self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
        }

        pub(crate) fn below(&mut self, bound: usize) -> usize {
            (self.next() % bound as u64) as usize
        }

        /// Up to `parts` parts of markup-like bytes, not necessarily valid UTF-8.
        pub(crate) fn bytes(&mut self, parts: usize) -> Vec<u8> {
            let mut bytes = Vec::new();
            for _ in 0..self.below(parts + 1) {
                match self.below(20) {
                    0..=13 => bytes.extend_from_slice(PARTS[self.below(PARTS.len())]),
                    14..=16 => bytes.push(0x20 + self.below(0x5f) as u8),
                    17 | 18 => bytes.push(self.below(256) as u8),
                    _ => {
                        let scalar =
                            char::from_u32(self.below(0x11_0000) as u32).unwrap_or('\u{fffd}');
                        bytes.extend_from_slice(scalar.encode_utf8(&mut [0; 4]).as_bytes());
                    }
                }
            }
            bytes
        }

        /// Up to `parts` parts of valid UTF-8 text.
        pub(crate) fn text(&mut self, parts: usize) -> String {
            String::from_utf8_lossy(&self.bytes(parts)).into_owned()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn entity_decoding_keeps_text_with_multibyte_characters_near_an_ampersand() {
        for text in [
            "&aaaaaaaaaa\u{20ac} x",
            "&abcdefghij\u{20ac}x",
            "&abcdefghij\u{e9}\u{e9}",
            "&abcdefghijk\u{1f600};",
            "&\u{20ac};",
            "&#\u{e9};",
            "&",
            "&&&;",
        ] {
            assert_eq!(decode_entities(text), text, "{text:?}");
        }
        assert_eq!(
            decode_entities("\u{e9}&amp;\u{20ac}&#x1F600;"),
            "\u{e9}&\u{20ac}\u{1f600}"
        );
        assert_eq!(
            decode_entities("&#1114111;&#x10FFFF;"),
            "\u{10ffff}\u{10ffff}"
        );
        assert_eq!(
            extract_title("<title>&aaaaaaaaaa\u{20ac}</title>".as_bytes(), false).as_deref(),
            Some("&aaaaaaaaaa\u{20ac}")
        );
        assert_eq!(
            extract_title(b"<title>&abcdefghij\xe9\xe9</title>", true).as_deref(),
            Some("&abcdefghij\u{e9}\u{e9}")
        );
        assert_eq!(
            extract_title(b"<title>&abcdefghij\xe9\xe9</title>", false).as_deref(),
            Some("&abcdefghij\u{fffd}\u{fffd}")
        );
    }

    #[test]
    fn entity_decoding_and_title_extraction_accept_arbitrary_input() {
        let mut inputs = generated::Inputs::new(0x5eed_0001);
        for _ in 0..20_000 {
            let text = inputs.text(24);
            let decoded = decode_entities(&text);
            assert!(decoded.chars().count() <= text.chars().count(), "{text:?}");
            if !text.contains('&') {
                assert_eq!(decoded, text);
            }

            let body = inputs.bytes(32);
            for latin1 in [false, true] {
                let Some(title) = extract_title(&body, latin1) else {
                    continue;
                };
                assert!(title.chars().count() <= MAX_TITLE_CHARS, "{body:?}");
                assert!(!title.chars().any(char::is_control), "{body:?}");
                assert_eq!(title.trim(), title, "{body:?}");
            }
            // Every input that contains a complete title element is examined.
            let mut wrapped = b"<title>".to_vec();
            wrapped.extend_from_slice(&body);
            wrapped.extend_from_slice(b"</title>");
            let _ = extract_title(&wrapped, false);
            let _ = extract_title(&wrapped, true);
        }
    }

    fn public(ip: IpAddr) -> bool {
        match ip {
            IpAddr::V4(ip) => public_ipv4(ip),
            IpAddr::V6(ip) => public_ipv6(ip),
        }
    }

    #[test]
    fn titles_are_bounded_plain_text_from_the_first_title_element() {
        for (body, expected) in [
            (
                &b"<html><head><title>Docs &amp; Guides</title>"[..],
                Some("Docs & Guides"),
            ),
            (
                b"<TITLE lang=en>\n  Line\n\tbreaks  </TITLE>",
                Some("Line breaks"),
            ),
            (
                b"<titlebar>x</titlebar><title>&lt;b&gt;Real&lt;/b&gt; &#x1F600; &#65;</title>",
                Some("<b>Real</b> \u{1F600} A"),
            ),
            (
                b"<title>Unknown &bogus; &#0; &</title>",
                Some("Unknown &bogus; &#0; &"),
            ),
            (b"<title></title>", None),
            (b"<title>   </title>", None),
            (b"<title>never closed", None),
            (b"<p>no title</p>", None),
            (
                b"<title><script>alert(1)</script></title>",
                Some("<script>alert(1)</script>"),
            ),
        ] {
            assert_eq!(extract_title(body, false).as_deref(), expected, "{body:?}");
        }
        assert_eq!(
            extract_title(b"<title>Caf\xe9</title>", true).as_deref(),
            Some("Caf\u{e9}")
        );
        assert_eq!(
            extract_title(b"<title>Caf\xe9</title>", false).as_deref(),
            Some("Caf\u{fffd}")
        );
        let long = format!("<title>{}</title>", "word ".repeat(100));
        let title = extract_title(long.as_bytes(), false).unwrap();
        assert_eq!(title.chars().count(), 160 - 1);
        assert!(!title.ends_with(' '));
    }

    #[test]
    fn connectors_pin_one_https_origin_to_private_ranges() {
        let connector =
            Connector::new("https://hooks.lan:8443", "10.20.0.0/16, fd00:1::/32", None).unwrap();
        assert!(connector.matches(&Url::parse("https://hooks.lan:8443/notify").unwrap()));
        for other in [
            "https://hooks.lan/notify",
            "https://other.lan:8443/",
            "http://hooks.lan:8443/",
        ] {
            assert!(!connector.matches(&Url::parse(other).unwrap()), "{other}");
        }
        assert!(connector.permits("10.20.3.4".parse().unwrap()));
        assert!(connector.permits("::ffff:10.20.3.4".parse().unwrap()));
        assert!(connector.permits("fd00:1::5".parse().unwrap()));
        assert!(!connector.permits("10.21.0.1".parse().unwrap()));
        assert!(!connector.permits("93.184.216.34".parse().unwrap()));
        for (origin, networks) in [
            ("http://hooks.lan", "10.0.0.0/8"),
            ("https://hooks.lan/path", "10.0.0.0/8"),
            ("https://user@hooks.lan", "10.0.0.0/8"),
            ("https://hooks.lan", ""),
            ("https://hooks.lan", "0.0.0.0/0"),
            ("https://hooks.lan", "127.0.0.0/8"),
            ("https://hooks.lan", "169.254.0.0/16"),
            ("https://hooks.lan", "fe80::/10"),
            ("https://hooks.lan", "::/8"),
            ("https://hooks.lan", "not-a-network"),
        ] {
            assert!(
                Connector::new(origin, networks, None).is_err(),
                "{origin} {networks}"
            );
        }
        assert!(Connector::new("https://hooks.lan", "10.0.0.0/8", Some(b"not pem")).is_err());

        let webhook = Webhook::new(
            "https://hooks.lan:8443/notify?topic=a#ignored",
            Some("Bearer synthetic"),
            Some(Connector::new("https://hooks.lan:8443", "10.20.0.0/16", None).unwrap()),
        )
        .unwrap();
        assert_eq!(webhook.origin(), "https://hooks.lan:8443");
        assert!(webhook.uses_connector());
        assert!(!format!("{webhook:?}").contains("synthetic"));
        assert!(
            Webhook::new(
                "https://elsewhere.example/notify",
                None,
                Some(Connector::new("https://hooks.lan", "10.0.0.0/8", None).unwrap())
            )
            .is_err()
        );
        assert!(Webhook::new("https://hooks.example:8443/notify", None, None).is_err());
        assert!(Webhook::new("http://hooks.example/notify", None, None).is_err());
        assert!(Webhook::new("https://hooks.example/notify", Some("bad\nvalue"), None).is_err());
        assert!(
            !Webhook::new("https://hooks.example/notify", None, None)
                .unwrap()
                .uses_connector()
        );
    }

    #[tokio::test]
    async fn connector_delivery_refuses_addresses_outside_the_pinned_ranges() {
        let connector = Connector::new("https://127.0.0.2", "10.0.0.0/8", None);
        assert!(connector.is_err());
        assert!(Connector::new("https://10.255.255.1", "10.0.0.0/24", None).is_err());
        // A name that resolves outside the pinned ranges is refused before connecting, even
        // when only one of its addresses lies outside them.
        let connector = Connector::new("https://hooks.lan", "10.0.0.0/24", None).unwrap();
        let address = |value: &str| value.parse::<SocketAddr>().unwrap();
        for answer in [
            vec![address("127.0.0.1:443")],
            vec![address("[::1]:443")],
            vec![address("10.0.1.5:443")],
            vec![address("10.0.0.5:443"), address("127.0.0.1:443")],
            vec![address("10.0.0.5:443"), address("93.184.216.34:443")],
        ] {
            assert_eq!(
                connector_addresses(&connector, answer.clone().into_iter()),
                Err(Failure::Blocked),
                "{answer:?}"
            );
        }
        assert_eq!(
            connector_addresses(&connector, [address("10.0.0.5:443")].into_iter()).unwrap(),
            [address("10.0.0.5:443")]
        );
        assert_eq!(
            connector_addresses(&connector, std::iter::empty()),
            Err(Failure::Dns)
        );
        // A public webhook cannot reach a private literal address.
        let public = Webhook::new("https://10.0.0.1/notify", None, None).unwrap();
        assert_eq!(
            Fetcher::new().deliver(&public, b"{}".to_vec()).await,
            Err(Failure::Blocked)
        );
    }

    #[test]
    fn blocks_mixed_answers_and_nonpublic_literal_addresses() {
        let approved: SocketAddr = "93.184.216.34:443".parse().unwrap();
        let refused: SocketAddr = "127.0.0.1:443".parse().unwrap();
        assert_eq!(
            approved_addresses([approved, refused].into_iter(), public),
            Err(Failure::Blocked)
        );
        assert_eq!(
            approved_addresses([approved, approved].into_iter(), public).unwrap(),
            [approved]
        );
        for input in [
            "::1",
            "::ffff:127.0.0.1",
            "fe80::1",
            "fc00::1",
            "2001:db8::1",
            "3fff::f",
        ] {
            assert!(!public_ipv6(input.parse().unwrap()), "{input}");
        }
        assert!(public_ipv6("2606:4700::1111".parse().unwrap()));
    }

    #[test]
    fn validates_the_outbound_scheme_ports_and_credentials() {
        for target in [
            "file:///tmp/value",
            "https://user:password@example.test/",
            "https://example.test:8443/",
            "http://example.test:443/",
        ] {
            assert_eq!(parse_url(target), Err(Failure::Blocked), "{target}");
        }
        assert_eq!(
            parse_url("https://example.test/?a=1#part")
                .unwrap()
                .as_str(),
            "https://example.test/?a=1"
        );
    }
}
