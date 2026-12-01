//! The one outgoing HTTP client of the process.
//!
//! Health checks, domain checks, title lookups, preview images, and webhook deliveries all go
//! through one shared `Fetcher`. It validates every URL and every redirect hop, resolves names
//! through a bounded lookup pool, pins each connection to the validated addresses with
//! `resolve_to_addrs` and a resolver that refuses every other name, and bounds concurrency
//! across all jobs and per destination host. A name that resolves to a refused address and a
//! name that does not resolve are both reported as `blocked`; the detailed reason is written
//! only to the server log. Internally they stay apart, so health checks can still report a
//! destination whose name no longer resolves.

use std::{
    collections::HashMap,
    io,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, ToSocketAddrs},
    sync::{Arc, Mutex, PoisonError},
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
use tokio::{
    sync::{Semaphore, SemaphorePermit},
    time::timeout,
};
use url::{Host, Url};

use crate::{destinations::Compiled, input::hidden_format, rate_limit::Network};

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
/// Requests in flight across every outbound job.
const FETCH_PERMITS: usize = 4;
/// Requests in flight to one destination host.
const PER_DESTINATION: usize = 2;
/// Blocking DNS lookups in flight. A lookup cannot be cancelled once it runs, so a lookup that
/// outlives its request keeps its slot until the system resolver returns, and new lookups are
/// refused as `busy` while every slot is taken.
const MAX_LOOKUPS: usize = 4;
/// Fetch permits and lookup slots that only webhook deliveries may use, on top of the shared
/// ones. Health checks, title lookups, and lookups stuck in a slow resolver can fill the shared
/// pool, but they cannot keep a notification from being sent.
const DELIVERY_RESERVE: usize = 1;
const MAX_DENY_NETWORKS: usize = 64;
/// How often the networks of the container's own interfaces and gateways are read again, so a
/// network attached while the process runs is refused soon after.
const LOCAL_REFRESH: Duration = Duration::from_secs(60);
/// The connector may only pin ranges inside RFC 1918, RFC 6598 (shared address space), and
/// unique local IPv6 addresses.
const CONNECTOR_RANGES: [&str; 5] = [
    "10.0.0.0/8",
    "172.16.0.0/12",
    "192.168.0.0/16",
    "100.64.0.0/10",
    "fc00::/7",
];

/// The shared outbound client. Clones share the permits, the per-destination limit, the lookup
/// pool, and the deny list.
#[derive(Clone)]
pub(crate) struct Fetcher(Arc<Shared>);

struct Shared {
    permits: Semaphore,
    /// `DELIVERY_RESERVE` permits for webhook deliveries.
    reserved: Semaphore,
    /// Requests in flight per destination host. An entry exists only while a request holds it,
    /// so the map never has more than `FETCH_PERMITS + DELIVERY_RESERVE` entries.
    destinations: Mutex<HashMap<String, usize>>,
    deny: DenyList,
    resolver: Resolver,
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

/// Why an outgoing request failed, as administrators see it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Failure {
    /// Refused by the address policy.
    Blocked,
    /// The name did not resolve, or its answer was empty or too large. Reported as `blocked`
    /// like a refusal, so a failure code cannot tell which internal names exist. Only health
    /// checks treat it differently: a destination that no longer resolves is a broken link.
    #[serde(rename = "blocked")]
    Unresolved,
    Busy,
    Timeout,
    Connection,
    Protocol,
    /// The response was not an HTML document.
    NotHtml,
    /// A URL on the way, including a redirect hop, is refused by the destination policy.
    Policy,
}

/// Records why a destination was refused in the server log, without the destination, and
/// returns the failure for it.
fn refused(reason: &'static str) -> Failure {
    tracing::info!(reason, "outbound destination refused");
    if reason.starts_with("dns_") && reason != "dns_port" {
        Failure::Unresolved
    } else {
        Failure::Blocked
    }
}

#[derive(serde::Serialize)]
pub(crate) struct Probe {
    pub(crate) status: u16,
    pub(crate) redirects: u8,
    pub(crate) elapsed_ms: u64,
}

/// Which permits and lookup slots a request may take.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Lane {
    /// The pool shared by every job.
    Shared,
    /// A webhook delivery: the reserve first, then the shared pool.
    Delivery,
}

/// Holds one fetch permit and one slot of a destination host until it is dropped.
struct Slot<'a> {
    _permit: SemaphorePermit<'a>,
    shared: &'a Shared,
    host: String,
}

impl Drop for Slot<'_> {
    fn drop(&mut self) {
        let mut destinations = self
            .shared
            .destinations
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(count) = destinations.get_mut(&self.host) {
            *count -= 1;
            if *count == 0 {
                destinations.remove(&self.host);
            }
        }
    }
}

impl Fetcher {
    pub(crate) fn new(deny: DenyList) -> Self {
        Self::build(deny, Resolver::system(), Reach::default())
    }

    fn build(deny: DenyList, resolver: Resolver, reach: Reach) -> Self {
        Self(Arc::new(Shared {
            permits: Semaphore::new(FETCH_PERMITS),
            reserved: Semaphore::new(DELIVERY_RESERVE),
            destinations: Mutex::new(HashMap::new()),
            deny,
            resolver,
            reach,
        }))
    }

    /// A fetcher that also reaches `http://127.0.0.1:<port>`, for synthetic local servers in unit
    /// tests. Every other address, including other loopback ports, stays refused.
    #[cfg(test)]
    pub(crate) fn with_test_port(port: u16) -> Self {
        Self::build(
            DenyList::default(),
            Resolver::system(),
            Reach {
                test_port: Some(port),
            },
        )
    }

    /// A fetcher with a synthetic resolver and deny list, for unit tests.
    #[cfg(test)]
    fn with_resolver(deny: DenyList, resolver: Resolver) -> Self {
        Self::build(deny, resolver, Reach::default())
    }

    /// Takes every fetch permit, shared and reserved, so each request reports `busy` until the
    /// permits are dropped.
    #[cfg(test)]
    pub(crate) fn hold_permits(&self) -> [SemaphorePermit<'_>; 2] {
        [
            self.0
                .permits
                .try_acquire_many(FETCH_PERMITS as u32)
                .unwrap(),
            self.0
                .reserved
                .try_acquire_many(DELIVERY_RESERVE as u32)
                .unwrap(),
        ]
    }

    /// Takes a permit and a slot for the URL's host, or reports `busy`. A delivery that holds a
    /// reserved permit may exceed the per-destination limit by that permit, so health checks of
    /// the receiver's host cannot block it either.
    fn slot(&self, url: &Url, lane: Lane) -> Result<Slot<'_>, Failure> {
        let reserved = match lane {
            Lane::Delivery => self.0.reserved.try_acquire().ok(),
            Lane::Shared => None,
        };
        let limit = match reserved {
            Some(_) => PER_DESTINATION + DELIVERY_RESERVE,
            None => PER_DESTINATION,
        };
        let permit = match reserved {
            Some(permit) => permit,
            None => self.0.permits.try_acquire().map_err(|_| Failure::Busy)?,
        };
        let host = url
            .host_str()
            .unwrap_or_default()
            .trim_end_matches('.')
            .to_ascii_lowercase();
        let mut destinations = self
            .0
            .destinations
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let count = destinations.entry(host.clone()).or_insert(0);
        if *count >= limit {
            return Err(Failure::Busy);
        }
        *count += 1;
        Ok(Slot {
            _permit: permit,
            shared: &self.0,
            host,
        })
    }

    /// Checks a URL with HEAD, or a one-byte GET where HEAD is refused. With a destination
    /// policy, every hop must pass it.
    pub(crate) async fn probe(
        &self,
        target: &str,
        policy: Option<&Compiled>,
    ) -> Result<Probe, Failure> {
        let started = Instant::now();
        let url = parse_url(target)?;
        let _slot = self.slot(&url, Lane::Shared)?;
        let (response, redirects) = timeout(DEADLINE, self.follow(url, Mode::Probe, policy))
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
    /// revalidated and must pass the destination policy, and at most `MAX_TITLE_BYTES` are read.
    pub(crate) async fn fetch_page(
        &self,
        target: &str,
        head: bool,
        policy: &Compiled,
    ) -> Result<Page, Failure> {
        let url = self.0.reach.parse(target)?;
        let _slot = self.slot(&url, Lane::Shared)?;
        timeout(DEADLINE, async {
            let (mut response, _) = self.follow(url, Mode::Page, Some(policy)).await?;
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
    /// revalidated and checked against the destination policy. Only raster image responses of
    /// at most `MAX_IMAGE_BYTES` are read; SVG, HTML, and other documents are refused before
    /// their body is read.
    pub(crate) async fn fetch_image(
        &self,
        target: &str,
        policy: &Compiled,
    ) -> Result<Vec<u8>, ImageFailure> {
        let url = self.0.reach.parse(target)?;
        let _slot = self.slot(&url, Lane::Shared)?;
        timeout(DEADLINE, async {
            let (mut response, _) = self.follow(url, Mode::Image, Some(policy)).await?;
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
        let _slot = self.slot(&webhook.url, Lane::Delivery)?;
        timeout(DEADLINE, async {
            let client = match &webhook.connector {
                Some(connector) => self.connector_client(&webhook.url, connector).await?,
                None => self.pinned_client(&webhook.url, Lane::Delivery).await?,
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

    async fn follow(
        &self,
        mut url: Url,
        mode: Mode,
        policy: Option<&Compiled>,
    ) -> Result<(Response, u8), Failure> {
        let mut method = match mode {
            Mode::Probe => Method::HEAD,
            Mode::Page | Mode::Image => Method::GET,
        };
        for hops in 0..=MAX_HOPS {
            // The destination policy applies to every hop, so a permitted destination cannot
            // redirect the server to a host the policy refuses.
            if policy.is_some_and(|policy| !policy.permits(url.as_str())) {
                return Err(Failure::Policy);
            }
            let client = self.client(&url).await?;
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
            url = self.0.reach.validate(next)?;
        }
        Err(Failure::Protocol)
    }

    async fn client(&self, url: &Url) -> Result<Client, Failure> {
        if self.0.reach.test_origin(url) {
            return base_builder().build().map_err(|_| Failure::Protocol);
        }
        self.pinned_client(url, Lane::Shared).await
    }

    /// Why the public policy refuses an address, or `None` if it may be reached.
    fn refusal(&self, ip: IpAddr) -> Option<&'static str> {
        let public = match ip {
            IpAddr::V4(ip) => public_ipv4(ip),
            IpAddr::V6(ip) => public_ipv6(ip),
        };
        if !public {
            Some("nonpublic_address")
        } else if self.0.deny.denies(ip) {
            Some("denied_network")
        } else {
            None
        }
    }

    /// A client restricted to validated public addresses on port 80 or 443.
    async fn pinned_client(&self, url: &Url, lane: Lane) -> Result<Client, Failure> {
        let port = url.port_or_known_default().ok_or(Failure::Blocked)?;
        self.0.deny.refresh().await;
        let builder = base_builder();
        let literal = match url.host().ok_or(Failure::Blocked)? {
            Host::Ipv4(ip) => IpAddr::V4(ip),
            Host::Ipv6(ip) => IpAddr::V6(ip),
            Host::Domain(name) => {
                let canonical = name.trim_end_matches('.');
                if !canonical.contains('.')
                    || canonical.ends_with(".localhost")
                    || canonical.ends_with(".local")
                {
                    return Err(refused("local_name"));
                }
                let absolute = format!("{canonical}.");
                let candidates = self.0.resolver.resolve(&absolute, port, lane).await?;
                let addresses =
                    approved_addresses(candidates, |ip| self.refusal(ip)).map_err(refused)?;
                return builder
                    .resolve_to_addrs(name, &addresses)
                    .build()
                    .map_err(|_| Failure::Protocol);
            }
        };
        if let Some(reason) = self.refusal(literal) {
            return Err(refused(reason));
        }
        builder.build().map_err(|_| Failure::Protocol)
    }

    /// Why a connector refuses an address, or `None` if it may be reached.
    fn connector_refusal(&self, connector: &Connector, ip: IpAddr) -> Option<&'static str> {
        if !connector.permits(ip) {
            Some("outside_connector_networks")
        } else if self.0.deny.denies_configured(ip) {
            Some("denied_network")
        } else {
            None
        }
    }

    /// A client restricted to the connector's pinned origin and address ranges. Only webhook
    /// deliveries use a connector, so its lookup takes the delivery lane. The operator's
    /// deny list applies here too; the automatically denied local networks do not, because a
    /// connector exists to reach a receiver on the local network.
    async fn connector_client(&self, url: &Url, connector: &Connector) -> Result<Client, Failure> {
        if !connector.matches(url) {
            return Err(Failure::Blocked);
        }
        let mut builder = base_builder();
        for root in &connector.roots {
            builder = builder.add_root_certificate(root.clone());
        }
        let refusal = |ip: IpAddr| self.connector_refusal(connector, ip);
        let literal = match url.host().ok_or(Failure::Blocked)? {
            Host::Ipv4(ip) => IpAddr::V4(ip),
            Host::Ipv6(ip) => IpAddr::V6(ip),
            Host::Domain(name) => {
                let absolute = format!("{}.", name.trim_end_matches('.'));
                let candidates = self
                    .0
                    .resolver
                    .resolve(&absolute, connector.port, Lane::Delivery)
                    .await?;
                let addresses = approved_addresses(candidates, refusal).map_err(refused)?;
                return builder
                    .resolve_to_addrs(name, &addresses)
                    .build()
                    .map_err(|_| Failure::Protocol);
            }
        };
        if let Some(reason) = refusal(literal) {
            return Err(refused(reason));
        }
        builder.build().map_err(|_| Failure::Protocol)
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
}

/// Networks that outgoing requests never reach, on top of the built-in public address policy:
/// the operator's `OUTBOUND_DENY_NETWORKS` and the networks of the container's own interfaces
/// and its default gateways. Clones share the local networks and their refresh.
#[derive(Clone, Debug, Default)]
pub(crate) struct DenyList {
    configured: Vec<Network>,
    local: Arc<LocalNetworks>,
}

/// Reads the local networks, or `None` when they cannot be read.
type LocalSource = dyn Fn() -> Option<Vec<Network>> + Send + Sync;

/// The automatically denied networks, read again at most once per `interval` before an outgoing
/// request. One request does the read on a blocking thread while the others use the current
/// list, and a read that fails or finds no network keeps the last known list.
struct LocalNetworks {
    /// The list, when it was last read, and whether that read failed.
    current: Mutex<(Arc<Vec<Network>>, Instant, bool)>,
    refreshing: std::sync::atomic::AtomicBool,
    interval: Duration,
    source: Option<Arc<LocalSource>>,
}

impl Default for LocalNetworks {
    fn default() -> Self {
        Self::fixed(Vec::new())
    }
}

impl std::fmt::Debug for LocalNetworks {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_list()
            .entries(self.networks().iter())
            .finish()
    }
}

impl LocalNetworks {
    /// A list that never changes.
    fn fixed(networks: Vec<Network>) -> Self {
        Self {
            current: Mutex::new((Arc::new(networks), Instant::now(), false)),
            refreshing: std::sync::atomic::AtomicBool::new(false),
            interval: LOCAL_REFRESH,
            source: None,
        }
    }

    fn refreshed(networks: Vec<Network>, interval: Duration, source: Arc<LocalSource>) -> Self {
        Self {
            interval,
            source: Some(source),
            ..Self::fixed(networks)
        }
    }

    fn networks(&self) -> Arc<Vec<Network>> {
        Arc::clone(
            &self
                .current
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .0,
        )
    }

    /// Reads the networks again if the interval has passed and no other request is reading them.
    async fn refresh(&self) {
        use std::sync::atomic::Ordering;
        let Some(source) = &self.source else {
            return;
        };
        let due = self
            .current
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .1
            .elapsed()
            >= self.interval;
        if !due || self.refreshing.swap(true, Ordering::AcqRel) {
            return;
        }
        // Cleared also when the request is cancelled during the read.
        struct Reading<'a>(&'a std::sync::atomic::AtomicBool);
        impl Drop for Reading<'_> {
            fn drop(&mut self) {
                self.0.store(false, Ordering::Release);
            }
        }
        let _reading = Reading(&self.refreshing);
        let source = Arc::clone(source);
        let read = tokio::task::spawn_blocking(move || source())
            .await
            .ok()
            .flatten();
        self.apply(read);
    }

    fn apply(&self, read: Option<Vec<Network>>) {
        let mut current = self.current.lock().unwrap_or_else(PoisonError::into_inner);
        current.1 = Instant::now();
        match read {
            Some(networks) if !networks.is_empty() => {
                if describe_networks(&networks) != describe_networks(&current.0) {
                    tracing::info!(
                        local = %describe_networks(&networks),
                        "the local networks that outbound requests deny changed"
                    );
                }
                current.0 = Arc::new(networks);
                current.2 = false;
            }
            // Logged once until a read succeeds again.
            _ if !current.2 => {
                current.2 = true;
                tracing::warn!("could not read the local networks; keeping the last known list");
            }
            _ => {}
        }
    }
}

impl DenyList {
    /// A deny list whose local networks never change, for unit tests.
    #[cfg(test)]
    pub(crate) fn new(configured: Vec<Network>, local: Vec<Network>) -> Self {
        Self {
            configured,
            local: Arc::new(LocalNetworks::fixed(local)),
        }
    }

    /// A deny list whose local networks come from `source`, read again every `interval`.
    fn refreshed(
        configured: Vec<Network>,
        local: Vec<Network>,
        interval: Duration,
        source: Arc<LocalSource>,
    ) -> Self {
        Self {
            configured,
            local: Arc::new(LocalNetworks::refreshed(local, interval, source)),
        }
    }

    /// Brings the local networks up to date when they are due to be read again.
    async fn refresh(&self) {
        self.local.refresh().await;
    }

    /// Parses `OUTBOUND_DENY_NETWORKS` and adds the local networks of this system, which are
    /// read again every `LOCAL_REFRESH`. The log lists the automatically denied networks, so an
    /// operator can see why a destination in a network of the host is refused; they are
    /// interface and gateway prefixes, not secrets.
    pub(crate) fn from_env(value: Option<&str>) -> Result<Self, String> {
        let configured = parse_deny_networks(value.unwrap_or_default())?;
        let local = local_networks();
        tracing::info!(
            configured = configured.len(),
            local = %describe_networks(&local),
            "outbound requests deny the configured and local networks"
        );
        Ok(Self::refreshed(
            configured,
            local,
            LOCAL_REFRESH,
            Arc::new(read_local_networks),
        ))
    }

    fn denies(&self, ip: IpAddr) -> bool {
        self.denies_configured(ip)
            || self
                .local
                .networks()
                .iter()
                .any(|network| network.contains(ip))
    }

    fn denies_configured(&self, ip: IpAddr) -> bool {
        self.configured.iter().any(|network| network.contains(ip))
    }
}

/// Networks in CIDR notation, separated by commas, each once and in order.
fn describe_networks(networks: &[Network]) -> String {
    let mut listed: Vec<String> = Vec::with_capacity(networks.len());
    for network in networks {
        let (address, prefix) = network.base();
        let entry = format!("{address}/{prefix}");
        if !listed.contains(&entry) {
            listed.push(entry);
        }
    }
    listed.join(", ")
}

fn parse_deny_networks(value: &str) -> Result<Vec<Network>, String> {
    let error = "OUTBOUND_DENY_NETWORKS must list up to 64 IP addresses or CIDR networks";
    let networks = value
        .split(',')
        .map(str::trim)
        .filter(|entry| !entry.is_empty())
        .take(MAX_DENY_NETWORKS + 1)
        .map(|entry| Network::parse(entry, error))
        .collect::<Result<Vec<_>, _>>()?;
    if networks.len() > MAX_DENY_NETWORKS {
        return Err(error.into());
    }
    Ok(networks)
}

/// The networks of this system's interfaces and its default gateways, read from `/proc`. A
/// container sees only its own network namespace. Unreadable files add nothing.
fn local_networks() -> Vec<Network> {
    let read = |path: &str| std::fs::read_to_string(path).unwrap_or_default();
    parse_local_networks(
        &read("/proc/net/route"),
        &read("/proc/net/fib_trie"),
        &read("/proc/net/if_inet6"),
        &read("/proc/net/ipv6_route"),
    )
}

/// The local networks for a refresh, or `None` if a file that exists cannot be read. The IPv6
/// files are missing without IPv6, which is not a failure.
fn read_local_networks() -> Option<Vec<Network>> {
    let read = |path: &str, optional: bool| match std::fs::read_to_string(path) {
        Ok(text) => Some(text),
        Err(error) if optional && error.kind() == io::ErrorKind::NotFound => Some(String::new()),
        Err(_) => None,
    };
    Some(parse_local_networks(
        &read("/proc/net/route", false)?,
        &read("/proc/net/fib_trie", false)?,
        &read("/proc/net/if_inet6", true)?,
        &read("/proc/net/ipv6_route", true)?,
    ))
}

fn parse_local_networks(route: &str, trie: &str, inet6: &str, route6: &str) -> Vec<Network> {
    let mut networks = ipv4_routes(route);
    networks.extend(ipv4_addresses(trie));
    networks.extend(ipv6_addresses(inet6));
    networks.extend(ipv6_gateways(route6));
    networks
}

/// A network for an address and prefix, unless the prefix is so short that it would deny a
/// large part of the internet: a misread or unusual route must not disable every fetch.
fn local_network(address: IpAddr, prefix: u32) -> Option<Network> {
    let minimum = match address {
        IpAddr::V4(_) => 8,
        IpAddr::V6(_) => 16,
    };
    if prefix < minimum {
        return None;
    }
    Network::parse(&format!("{address}/{prefix}"), "").ok()
}

/// On-link IPv4 networks and the gateways of all routes from `/proc/net/route`. Addresses are
/// printed as the in-memory bytes of a network-order value, so native byte order recovers them.
fn ipv4_routes(text: &str) -> Vec<Network> {
    let hex = |value: &str| u32::from_str_radix(value, 16).ok();
    let mut networks = Vec::new();
    for line in text.lines().skip(1) {
        let fields: Vec<&str> = line.split_whitespace().collect();
        let (Some(destination), Some(gateway), Some(mask)) = (
            fields.get(1).and_then(|value| hex(value)),
            fields.get(2).and_then(|value| hex(value)),
            fields.get(7).and_then(|value| hex(value)),
        ) else {
            continue;
        };
        let address = |value: u32| IpAddr::V4(Ipv4Addr::from(value.to_ne_bytes()));
        if gateway != 0 {
            networks.extend(local_network(address(gateway), 32));
        }
        let prefix = u32::from_be_bytes(mask.to_ne_bytes());
        let contiguous = prefix.leading_ones() + prefix.trailing_zeros() == 32;
        if gateway == 0 && destination != 0 && contiguous {
            networks.extend(local_network(address(destination), prefix.leading_ones()));
        }
    }
    networks
}

/// This system's own IPv4 addresses, the `/32 host LOCAL` leaves of `/proc/net/fib_trie`. An
/// address can be local without an on-link route, for example a point-to-point public address.
fn ipv4_addresses(text: &str) -> Vec<Network> {
    let mut networks = Vec::new();
    let mut leaf = None;
    for line in text.lines() {
        let line = line.trim_start();
        if let Some(address) = line.strip_prefix("|-- ") {
            leaf = address.trim().parse::<Ipv4Addr>().ok();
        } else if line.starts_with("/32 host LOCAL")
            && let Some(address) = leaf
        {
            let network = local_network(IpAddr::V4(address), 32);
            if network.is_some()
                && !networks
                    .iter()
                    .any(|known: &Network| known.contains(address.into()))
            {
                networks.extend(network);
            }
        }
    }
    networks
}

fn ipv6_hex(value: &str) -> Option<Ipv6Addr> {
    (value.len() == 32)
        .then(|| u128::from_str_radix(value, 16).ok())
        .flatten()
        .map(Ipv6Addr::from)
}

/// The prefixes of this system's IPv6 addresses from `/proc/net/if_inet6`.
fn ipv6_addresses(text: &str) -> Vec<Network> {
    text.lines()
        .filter_map(|line| {
            let fields: Vec<&str> = line.split_whitespace().collect();
            let address = ipv6_hex(fields.first()?)?;
            let prefix = u32::from_str_radix(fields.get(2)?, 16).ok()?;
            local_network(IpAddr::V6(address), prefix)
        })
        .collect()
}

/// The next hops of IPv6 default routes from `/proc/net/ipv6_route`.
fn ipv6_gateways(text: &str) -> Vec<Network> {
    text.lines()
        .filter_map(|line| {
            let fields: Vec<&str> = line.split_whitespace().collect();
            let destination = ipv6_hex(fields.first()?)?;
            let prefix = u32::from_str_radix(fields.get(1)?, 16).ok()?;
            let gateway = ipv6_hex(fields.get(4)?)?;
            (destination.is_unspecified() && prefix == 0 && !gateway.is_unspecified())
                .then(|| local_network(IpAddr::V6(gateway), 128))
                .flatten()
        })
        .collect()
}

/// Resolves names on blocking threads, at most `MAX_LOOKUPS` shared lookups and
/// `DELIVERY_RESERVE` delivery lookups at a time.
#[derive(Clone)]
struct Resolver {
    slots: Arc<Semaphore>,
    reserved: Arc<Semaphore>,
    lookup: Arc<Lookup>,
}

type Lookup = dyn Fn(&str, u16) -> io::Result<Vec<SocketAddr>> + Send + Sync;

impl Resolver {
    fn system() -> Self {
        Self::new(
            MAX_LOOKUPS,
            Arc::new(|name: &str, port| (name, port).to_socket_addrs().map(Iterator::collect)),
        )
    }

    fn new(limit: usize, lookup: Arc<Lookup>) -> Self {
        Self {
            slots: Arc::new(Semaphore::new(limit)),
            reserved: Arc::new(Semaphore::new(DELIVERY_RESERVE)),
            lookup,
        }
    }

    /// The addresses of `name`. The slot moves into the blocking task, so a lookup whose
    /// request already timed out still holds it until the system resolver returns. A delivery
    /// takes a reserved slot first, so lookups of other jobs cannot use up its slots.
    async fn resolve(&self, name: &str, port: u16, lane: Lane) -> Result<Vec<SocketAddr>, Failure> {
        let reserved = match lane {
            Lane::Delivery => Arc::clone(&self.reserved).try_acquire_owned().ok(),
            Lane::Shared => None,
        };
        let Some(slot) = reserved.or_else(|| Arc::clone(&self.slots).try_acquire_owned().ok())
        else {
            tracing::warn!("outbound DNS lookups are saturated; refusing a new lookup");
            return Err(Failure::Busy);
        };
        let lookup = Arc::clone(&self.lookup);
        let name = name.to_owned();
        let task = tokio::task::spawn_blocking(move || {
            let _slot = slot;
            lookup(&name, port)
        });
        match task.await {
            Ok(Ok(addresses)) => Ok(addresses),
            _ => Err(refused("dns_failed")),
        }
    }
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

/// The resolved addresses of a connector host, accepted only if all of them lie in its ranges.
#[cfg(test)]
fn connector_addresses(
    connector: &Connector,
    candidates: Vec<SocketAddr>,
) -> Result<Vec<SocketAddr>, &'static str> {
    approved_addresses(candidates, |ip| {
        (!connector.permits(ip)).then_some("outside_connector_networks")
    })
}

/// Accepts a DNS answer only if no address has a `refusal`. Otherwise returns the reason.
fn approved_addresses(
    values: Vec<SocketAddr>,
    refusal: impl Fn(IpAddr) -> Option<&'static str>,
) -> Result<Vec<SocketAddr>, &'static str> {
    let mut addresses = Vec::new();
    for address in values {
        if let Some(reason) = refusal(address.ip()) {
            return Err(reason);
        }
        if address.port() == 0 {
            return Err("dns_port");
        }
        if !addresses.contains(&address) {
            if addresses.len() == MAX_ADDRESSES {
                return Err("dns_too_many");
            }
            addresses.push(address);
        }
    }
    if addresses.is_empty() {
        return Err("dns_empty");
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

    /// Whether deliveries send an `Authorization` header.
    #[cfg(test)]
    pub(crate) fn sends_authorization(&self) -> bool {
        self.authorization.is_some()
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
        let invalid_networks = "NOTIFICATION_CONNECTOR_NETWORKS must list 1 to 16 private CIDR \
             networks inside 10.0.0.0/8, 172.16.0.0/12, 192.168.0.0/16, 100.64.0.0/10, or fc00::/7";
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
            if broad || never_connector(base) || !private_range(network) {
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

    /// Whether a URL uses the connector origin.
    pub(crate) fn matches_text(&self, url: &str) -> bool {
        Url::parse(url).is_ok_and(|url| self.matches(&url))
    }

    fn permits(&self, ip: IpAddr) -> bool {
        let ip = ip.to_canonical();
        !never_connector(ip) && self.networks.iter().any(|network| network.contains(ip))
    }
}

/// Whether a network lies entirely inside one of the private `CONNECTOR_RANGES`.
fn private_range(network: &Network) -> bool {
    let (base, prefix) = network.base();
    CONNECTOR_RANGES.iter().any(|range| {
        let range = Network::parse(range, "").expect("valid connector range");
        range.contains(base) && prefix >= range.base().1
    })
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

/// Extracts the first `<title>` element as normalized plain text of at most 160 characters,
/// without control characters, bidirectional controls, or invisible format characters.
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
        let word: String = word
            .chars()
            .filter(|ch| !ch.is_control() && !hidden_format(*ch))
            .collect();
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

    fn refusal(ip: IpAddr) -> Option<&'static str> {
        Fetcher::new(DenyList::default()).refusal(ip)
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
                connector_addresses(&connector, answer.clone()),
                Err("outside_connector_networks"),
                "{answer:?}"
            );
        }
        assert_eq!(
            connector_addresses(&connector, vec![address("10.0.0.5:443")]).unwrap(),
            [address("10.0.0.5:443")]
        );
        assert_eq!(
            connector_addresses(&connector, Vec::new()),
            Err("dns_empty")
        );
        // A public webhook cannot reach a private literal address.
        let public = Webhook::new("https://10.0.0.1/notify", None, None).unwrap();
        assert_eq!(
            Fetcher::new(DenyList::default())
                .deliver(&public, b"{}".to_vec())
                .await,
            Err(Failure::Blocked)
        );
    }

    #[test]
    fn blocks_mixed_answers_and_nonpublic_literal_addresses() {
        let approved: SocketAddr = "93.184.216.34:443".parse().unwrap();
        let refused: SocketAddr = "127.0.0.1:443".parse().unwrap();
        assert_eq!(
            approved_addresses(vec![approved, refused], refusal),
            Err("nonpublic_address")
        );
        assert_eq!(
            approved_addresses(vec![approved, approved], refusal).unwrap(),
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

    #[test]
    fn titles_drop_bidirectional_and_invisible_format_characters() {
        let body =
            "<title>A\u{202e}evil\u{202c} \u{200b}zw &#8238;x&#x2066;y \u{feff}B\u{2060}</title>";
        assert_eq!(
            extract_title(body.as_bytes(), false).as_deref(),
            Some("Aevil zw xy B")
        );
        // Joiners stay: emoji sequences and scripts such as Persian need them.
        let joined = "<title>\u{1f469}\u{200d}\u{1f4bb} \u{645}\u{200c}\u{6cc}</title>";
        assert_eq!(
            extract_title(joined.as_bytes(), false).as_deref(),
            Some("\u{1f469}\u{200d}\u{1f4bb} \u{645}\u{200c}\u{6cc}")
        );
        assert_eq!(
            extract_title("<title>\u{202e}\u{200b}</title>".as_bytes(), false),
            None
        );
        let mut inputs = generated::Inputs::new(0x5eed_0024);
        for _ in 0..5_000 {
            let mut wrapped = b"<title>".to_vec();
            wrapped.extend_from_slice(&inputs.bytes(16));
            wrapped.extend_from_slice("\u{202e}&#x202E;</title>".as_bytes());
            if let Some(title) = extract_title(&wrapped, false) {
                assert!(!title.chars().any(crate::input::hidden_format), "{title:?}");
            }
        }
    }

    #[test]
    fn connector_networks_must_lie_in_private_ranges() {
        for networks in [
            "8.0.0.0/8",
            "255.0.0.0/8",
            "0.1.0.0/16",
            "2001:db8::/32",
            "2606:4700::/32",
            "10.0.0.0/8, 93.184.216.0/24",
            "172.32.0.0/16",
            "192.169.0.0/16",
            "100.128.0.0/16",
            "fe00::/16",
        ] {
            let error = Connector::new("https://hooks.lan", networks, None)
                .err()
                .unwrap_or_else(|| panic!("{networks} accepted"));
            assert!(error.contains("fc00::/7"), "{error}");
        }
        for networks in [
            "10.0.0.0/8",
            "172.16.0.0/12",
            "192.168.1.0/24",
            "100.64.0.0/10",
            "fd12:3456::/32",
            "::ffff:10.0.0.0/104",
            "10.1.2.3",
        ] {
            assert!(
                Connector::new("https://hooks.lan", networks, None).is_ok(),
                "{networks}"
            );
        }
    }

    fn networks(values: &[&str]) -> Vec<Network> {
        values
            .iter()
            .map(|value| Network::parse(value, "").unwrap())
            .collect()
    }

    /// A resolver that answers every name with `answer`.
    fn answering(answer: &[&str]) -> Resolver {
        let answer: Vec<SocketAddr> = answer.iter().map(|value| value.parse().unwrap()).collect();
        Resolver::new(
            MAX_LOOKUPS,
            Arc::new(move |_: &str, _: u16| Ok(answer.clone())),
        )
    }

    #[tokio::test]
    async fn denied_networks_apply_to_every_candidate_literal_and_webhook() {
        let deny = DenyList::new(
            networks(&["93.184.216.0/24", "2606:4700::/32"]),
            networks(&["198.18.0.0/15", "2a01:db9:1:2::/64"]),
        );
        let policy = Compiled::permissive();
        for answer in [
            &["93.184.216.34:80"][..],
            &["[2606:4700::1111]:80"],
            &["1.1.1.1:80", "93.184.216.34:80"],
            &["[2a01:db9:1:2::5]:80"],
        ] {
            let fetcher = Fetcher::with_resolver(deny.clone(), answering(answer));
            assert_eq!(
                fetcher.probe("http://site.example/", None).await.err(),
                Some(Failure::Blocked),
                "{answer:?}"
            );
            assert_eq!(
                fetcher
                    .fetch_page("http://site.example/", false, &policy)
                    .await
                    .err(),
                Some(Failure::Blocked),
                "{answer:?}"
            );
        }
        let fetcher = Fetcher::with_resolver(deny.clone(), answering(&[]));
        for literal in [
            "http://93.184.216.34/",
            "http://[2606:4700::1111]/",
            "http://[::ffff:93.184.216.34]/",
            "http://[2a01:db9:1:2::1]/",
        ] {
            assert_eq!(
                fetcher.probe(literal, None).await.err(),
                Some(Failure::Blocked),
                "{literal}"
            );
            assert_eq!(
                fetcher.fetch_image(literal, &policy).await.err(),
                Some(ImageFailure::Fetch(Failure::Blocked)),
                "{literal}"
            );
        }
        let webhook = Webhook::new("https://hooks.example/notify", None, None).unwrap();
        let fetcher = Fetcher::with_resolver(deny.clone(), answering(&["93.184.216.34:443"]));
        assert_eq!(
            fetcher.deliver(&webhook, b"{}".to_vec()).await,
            Err(Failure::Blocked)
        );
        // The connector keeps the configured list but not the automatic local networks.
        let connector = Connector::new("https://hooks.lan", "10.0.0.0/8", None).unwrap();
        let deny = DenyList::new(networks(&["10.9.0.0/16"]), networks(&["10.0.0.0/8"]));
        let fetcher = Fetcher::with_resolver(deny.clone(), answering(&["10.9.0.5:443"]));
        let refusal = |ip: &str| fetcher.connector_refusal(&connector, ip.parse().unwrap());
        assert_eq!(refusal("10.9.0.5"), Some("denied_network"));
        assert_eq!(refusal("10.1.0.5"), None);
        assert_eq!(refusal("192.168.0.5"), Some("outside_connector_networks"));
        let hook = Webhook::new("https://hooks.lan/notify", None, Some(connector.clone())).unwrap();
        assert_eq!(
            fetcher.deliver(&hook, b"{}".to_vec()).await,
            Err(Failure::Blocked)
        );
    }

    #[tokio::test]
    async fn unresolvable_and_private_names_report_the_same_failure_code() {
        let failing = Resolver::new(
            MAX_LOOKUPS,
            Arc::new(|_: &str, _: u16| Err(io::Error::other("no such name"))),
        );
        let many: Vec<String> = (1..=17).map(|host| format!("1.1.1.{host}:80")).collect();
        let many: Vec<&str> = many.iter().map(String::as_str).collect();
        let policy = Compiled::permissive();
        for (resolver, expected) in [
            (failing, Failure::Unresolved),
            (answering(&[]), Failure::Unresolved),
            (answering(&many), Failure::Unresolved),
            (answering(&["10.0.0.5:80"]), Failure::Blocked),
            (answering(&["127.0.0.1:80"]), Failure::Blocked),
        ] {
            let fetcher = Fetcher::with_resolver(DenyList::default(), resolver);
            assert_eq!(
                fetcher.probe("http://intranet.example/", None).await.err(),
                Some(expected)
            );
            assert_eq!(
                fetcher
                    .fetch_page("http://intranet.example/", false, &policy)
                    .await
                    .err(),
                Some(expected)
            );
        }
        // Administrators see one code for both.
        for failure in [Failure::Blocked, Failure::Unresolved] {
            assert_eq!(
                serde_json::to_value(failure).unwrap(),
                serde_json::json!("blocked")
            );
            assert_eq!(crate::previews::failure_code(failure), "blocked");
        }
    }

    #[tokio::test]
    async fn the_destination_policy_applies_to_every_redirect_hop() {
        use crate::previews::test_server::{Route, start};
        let server = start(vec![
            ("/start", Route::redirect("http://blocked.example/next")),
            (
                "/page",
                Route::ok("text/html", "<html><head><title>Fine</title></head></html>"),
            ),
        ])
        .await;
        let fetcher = Fetcher::with_test_port(server.port);
        let blocking = Compiled::blocking("blocked.example");
        assert_eq!(
            fetcher
                .fetch_page(&server.url("/start"), false, &blocking)
                .await
                .err(),
            Some(Failure::Policy)
        );
        assert_eq!(
            fetcher.fetch_image(&server.url("/start"), &blocking).await,
            Err(ImageFailure::Fetch(Failure::Policy))
        );
        assert_eq!(
            fetcher
                .probe("http://blocked.example/", Some(&blocking))
                .await
                .err(),
            Some(Failure::Policy)
        );
        assert_eq!(
            fetcher
                .fetch_page(&server.url("/page"), false, &blocking)
                .await
                .unwrap()
                .title
                .as_deref(),
            Some("Fine")
        );
        // The policy stopped the hop before any lookup or connection for it.
        assert_eq!(*server.requests.lock().await, ["/start", "/start", "/page"]);
    }

    #[tokio::test]
    async fn fetches_share_permits_and_a_per_destination_limit() {
        let fetcher = Fetcher::new(DenyList::default());
        let clone = fetcher.clone();
        let url = |value: &str| Url::parse(value).unwrap();
        let first = fetcher
            .slot(&url("https://a.example/"), Lane::Shared)
            .unwrap();
        let second = clone
            .slot(&url("https://A.example./x"), Lane::Shared)
            .unwrap();
        assert_eq!(
            fetcher.slot(&url("https://a.example/"), Lane::Shared).err(),
            Some(Failure::Busy)
        );
        let third = fetcher
            .slot(&url("https://b.example/"), Lane::Shared)
            .unwrap();
        let fourth = clone
            .slot(&url("https://c.example/"), Lane::Shared)
            .unwrap();
        // Four permits are shared by every clone of the fetcher.
        assert_eq!(
            fetcher.slot(&url("https://d.example/"), Lane::Shared).err(),
            Some(Failure::Busy)
        );
        // A delivery still gets the reserved permit, even to a host at its limit, and the
        // shared lane can never take it.
        let delivery = fetcher
            .slot(&url("https://a.example/hook"), Lane::Delivery)
            .unwrap();
        assert_eq!(
            fetcher
                .slot(&url("https://e.example/"), Lane::Delivery)
                .err(),
            Some(Failure::Busy)
        );
        drop(delivery);
        assert_eq!(
            fetcher.slot(&url("https://e.example/"), Lane::Shared).err(),
            Some(Failure::Busy)
        );
        drop(first);
        let again = fetcher
            .slot(&url("https://a.example/"), Lane::Shared)
            .unwrap();
        drop((second, third, fourth, again));
        assert!(fetcher.0.destinations.lock().unwrap().is_empty());
        assert_eq!(fetcher.0.permits.available_permits(), FETCH_PERMITS);
        assert_eq!(fetcher.0.reserved.available_permits(), DELIVERY_RESERVE);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn timed_out_lookups_keep_their_slot_and_cannot_pile_up_threads() {
        use std::sync::{
            Condvar,
            atomic::{AtomicUsize, Ordering},
        };
        let gate = Arc::new((Mutex::new(false), Condvar::new()));
        let active = Arc::new(AtomicUsize::new(0));
        let peak = Arc::new(AtomicUsize::new(0));
        let calls = Arc::new(AtomicUsize::new(0));
        let lookup = {
            let (gate, active, peak, calls) =
                (gate.clone(), active.clone(), peak.clone(), calls.clone());
            move |_: &str, port: u16| {
                calls.fetch_add(1, Ordering::SeqCst);
                let now = active.fetch_add(1, Ordering::SeqCst) + 1;
                peak.fetch_max(now, Ordering::SeqCst);
                let (open, wake) = &*gate;
                let mut opened = open.lock().unwrap();
                while !*opened {
                    opened = wake.wait(opened).unwrap();
                }
                active.fetch_sub(1, Ordering::SeqCst);
                Ok(vec![SocketAddr::from(([1, 1, 1, 1], port))])
            }
        };
        let resolver = Resolver::new(2, Arc::new(lookup));
        for _ in 0..2 {
            assert!(
                timeout(
                    Duration::from_millis(50),
                    resolver.resolve("slow.example.", 80, Lane::Shared)
                )
                .await
                .is_err()
            );
        }
        // Both timed-out lookups still run and hold their slots.
        for _ in 0..3 {
            assert_eq!(
                resolver.resolve("slow.example.", 80, Lane::Shared).await,
                Err(Failure::Busy)
            );
        }
        let fetcher = Fetcher::with_resolver(DenyList::default(), resolver.clone());
        assert_eq!(
            fetcher.probe("http://other.example/", None).await.err(),
            Some(Failure::Busy)
        );
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        {
            let (open, wake) = &*gate;
            *open.lock().unwrap() = true;
            wake.notify_all();
        }
        let started = Instant::now();
        while resolver.slots.available_permits() < 2 {
            assert!(started.elapsed() < Duration::from_secs(5));
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(
            resolver
                .resolve("slow.example.", 80, Lane::Shared)
                .await
                .unwrap(),
            [SocketAddr::from(([1, 1, 1, 1], 80))]
        );
        assert_eq!(peak.load(Ordering::SeqCst), 2);
        assert_eq!(calls.load(Ordering::SeqCst), 3);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn stuck_lookups_of_other_jobs_leave_a_lookup_for_deliveries() {
        use std::sync::Condvar;
        let gate = Arc::new((Mutex::new(false), Condvar::new()));
        let lookup = {
            let gate = gate.clone();
            move |name: &str, port: u16| {
                if name.starts_with("slow.") {
                    let (open, wake) = &*gate;
                    let mut opened = open.lock().unwrap();
                    while !*opened {
                        opened = wake.wait(opened).unwrap();
                    }
                }
                // A private answer is refused after the lookup, without any connection.
                Ok(vec![SocketAddr::from(([10, 0, 0, 5], port))])
            }
        };
        let resolver = Resolver::new(MAX_LOOKUPS, Arc::new(lookup));
        let fetcher = Fetcher::with_resolver(DenyList::default(), resolver.clone());
        // Health checks of a slowly resolving destination time out and keep every shared slot.
        for _ in 0..MAX_LOOKUPS {
            assert!(
                timeout(
                    Duration::from_millis(50),
                    fetcher.probe("http://slow.example/", None)
                )
                .await
                .is_err()
            );
        }
        assert_eq!(resolver.slots.available_permits(), 0);
        assert_eq!(
            fetcher.probe("http://fast.example/", None).await.err(),
            Some(Failure::Busy)
        );
        // A delivery still resolves its receiver: the refusal comes after the lookup.
        let webhook = Webhook::new("https://hooks.example/notify", None, None).unwrap();
        assert_eq!(
            fetcher.deliver(&webhook, b"{}".to_vec()).await,
            Err(Failure::Blocked)
        );
        assert_eq!(resolver.reserved.available_permits(), DELIVERY_RESERVE);
        // Only a stuck lookup of a delivery itself holds the reserve; the next delivery is busy
        // until the resolver returns, and the notification worker retries it without spending
        // an attempt.
        let stuck = Webhook::new("https://slow.example/notify", None, None).unwrap();
        assert!(
            timeout(
                Duration::from_millis(50),
                fetcher.deliver(&stuck, b"{}".to_vec())
            )
            .await
            .is_err()
        );
        assert_eq!(
            fetcher.deliver(&webhook, b"{}".to_vec()).await,
            Err(Failure::Busy)
        );
        {
            let (open, wake) = &*gate;
            *open.lock().unwrap() = true;
            wake.notify_all();
        }
        let started = Instant::now();
        while resolver.slots.available_permits() < MAX_LOOKUPS
            || resolver.reserved.available_permits() < DELIVERY_RESERVE
        {
            assert!(started.elapsed() < Duration::from_secs(5));
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(
            fetcher.deliver(&webhook, b"{}".to_vec()).await,
            Err(Failure::Blocked)
        );
    }

    #[test]
    fn local_networks_come_from_interfaces_routes_and_gateways() {
        let route = "Iface\tDestination\tGateway \tFlags\tRefCnt\tUse\tMetric\tMask\t\tMTU\tWindow\tIRTT\n\
            eth0\t00000000\t010011AC\t0003\t0\t0\t0\t00000000\t0\t0\t0\n\
            eth0\t000011AC\t00000000\t0001\t0\t0\t0\t0000FFFF\t0\t0\t0\n\
            eth1\t000733C6\t00000000\t0001\t0\t0\t0\t00FFFFFF\t0\t0\t0\n\
            tun0\t00000000\t00000000\t0001\t0\t0\t0\t00000080\t0\t0\t0\n\
            tun0\t00000080\t00000000\t0001\t0\t0\t0\t00000080\t0\t0\t0\n\
            broken line\n";
        let mut parsed: Vec<String> = ipv4_routes(route)
            .iter()
            .map(|network| format!("{:?}", network.base()))
            .collect();
        parsed.sort();
        let expected = |values: &[(&str, u32)]| {
            let mut values: Vec<String> = values
                .iter()
                .map(|(ip, prefix)| format!("{:?}", (ip.parse::<IpAddr>().unwrap(), *prefix)))
                .collect();
            values.sort();
            values
        };
        if cfg!(target_endian = "little") {
            assert_eq!(
                parsed,
                expected(&[("172.17.0.1", 32), ("172.17.0.0", 16), ("198.51.7.0", 24)])
            );
        }
        let trie = [
            "Main:",
            "  +-- 0.0.0.0/0 3 0 5",
            "     |-- 0.0.0.0",
            "        /0 universe UNICAST",
            "     |-- 198.51.7.0",
            "        /24 link UNICAST",
            "     |-- 198.51.7.9",
            "        /32 host LOCAL",
            "Local:",
            "     |-- 198.51.7.9",
            "        /32 host LOCAL",
        ]
        .join("\n");
        let local: Vec<_> = ipv4_addresses(&trie).iter().map(Network::base).collect();
        assert_eq!(local, [("198.51.7.9".parse().unwrap(), 32)]);
        let inet6 = "20010db9000100020000000000000005 02 40 00 00 eth0\n\
            00000000000000000000000000000001 01 80 10 80 lo\n\
            20010db9000000000000000000000001 03 08 00 00 odd\n";
        let local: Vec<_> = ipv6_addresses(inet6).iter().map(Network::base).collect();
        assert_eq!(
            local,
            [
                ("2001:db9:1:2::".parse().unwrap(), 64),
                ("::1".parse().unwrap(), 128)
            ]
        );
        let route6 = "00000000000000000000000000000000 00 00000000000000000000000000000000 00 20010db9000100020000000000000001 00000400 00000001 00000000 00000003 eth0\n\
            20010db9000100020000000000000000 40 00000000000000000000000000000000 00 00000000000000000000000000000000 00000100 00000001 00000000 00000001 eth0\n";
        let gateways: Vec<_> = ipv6_gateways(route6).iter().map(Network::base).collect();
        assert_eq!(gateways, [("2001:db9:1:2::1".parse().unwrap(), 128)]);
        // The live system adds only well-formed networks; reading it never fails.
        let _ = local_networks();
    }

    #[tokio::test]
    async fn local_networks_are_read_again_and_a_failed_read_keeps_the_last_list() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let answers: Arc<Mutex<Vec<Option<Vec<Network>>>>> = Arc::new(Mutex::new(vec![
            Some(networks(&["198.51.7.0/24"])),
            None,
            Some(Vec::new()),
            Some(networks(&["203.0.114.0/24"])),
        ]));
        let reads = Arc::new(AtomicUsize::new(0));
        let source = {
            let (answers, reads) = (answers.clone(), reads.clone());
            move || {
                reads.fetch_add(1, Ordering::SeqCst);
                answers.lock().unwrap().remove(0)
            }
        };
        let deny = DenyList::refreshed(
            Vec::new(),
            networks(&["172.17.0.0/16"]),
            Duration::ZERO,
            Arc::new(source),
        );
        let fetcher = Fetcher::with_resolver(deny.clone(), answering(&["198.51.7.9:80"]));
        let attached: IpAddr = "198.51.7.9".parse().unwrap();
        assert!(!deny.denies(attached));
        // A network attached after startup is refused after the next read, which every clone of
        // the list shares.
        assert_eq!(
            fetcher.probe("http://site.example/", None).await.err(),
            Some(Failure::Blocked)
        );
        assert!(deny.denies(attached));
        assert!(!deny.denies("172.17.0.5".parse().unwrap()));
        // A failed read and a read without any network keep the last known list.
        deny.refresh().await;
        deny.refresh().await;
        assert!(deny.denies(attached));
        deny.refresh().await;
        assert!(!deny.denies(attached));
        assert!(deny.denies("203.0.114.5".parse().unwrap()));
        assert_eq!(reads.load(Ordering::SeqCst), 4);

        // Within the interval nothing is read again, however many requests check it.
        let reads = Arc::new(AtomicUsize::new(0));
        let counted = {
            let reads = reads.clone();
            move || {
                reads.fetch_add(1, Ordering::SeqCst);
                Some(networks(&["198.51.7.0/24"]))
            }
        };
        let deny = DenyList::refreshed(
            Vec::new(),
            networks(&["172.17.0.0/16"]),
            LOCAL_REFRESH,
            Arc::new(counted),
        );
        for _ in 0..10 {
            deny.refresh().await;
        }
        assert_eq!(reads.load(Ordering::SeqCst), 0);
        deny.local.current.lock().unwrap().1 -= LOCAL_REFRESH;
        tokio::join!(deny.refresh(), deny.refresh());
        assert_eq!(reads.load(Ordering::SeqCst), 1);
        assert!(deny.denies(attached));
        // The live system's files can be read for a refresh.
        let _ = read_local_networks();
    }

    #[test]
    fn the_startup_log_lists_the_denied_local_networks() {
        let local = networks(&[
            "172.17.0.0/16",
            "172.17.0.1/32",
            "172.17.0.0/16",
            "2001:db9:1:2::/64",
        ]);
        assert_eq!(
            describe_networks(&local),
            "172.17.0.0/16, 172.17.0.1/32, 2001:db9:1:2::/64"
        );
        assert_eq!(describe_networks(&[]), "");
    }

    #[test]
    fn the_deny_list_variable_is_bounded_and_validated() {
        assert!(parse_deny_networks("").unwrap().is_empty());
        assert_eq!(
            parse_deny_networks(" 203.0.114.0/24 , 2001:db9::/48,198.51.7.9 ")
                .unwrap()
                .len(),
            3
        );
        for invalid in ["not-a-network", "10.0.0.0/33", "0.0.0.0/0", "::/0"] {
            assert!(parse_deny_networks(invalid).is_err(), "{invalid}");
        }
        let many = vec!["10.0.0.1"; 65].join(",");
        assert!(parse_deny_networks(&many).is_err());
        assert_eq!(
            parse_deny_networks(&vec!["10.0.0.1"; 64].join(","))
                .unwrap()
                .len(),
            64
        );
    }
}
