use std::{
    collections::HashMap,
    fmt,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use axum::{
    extract::{ConnectInfo, Request},
    http::StatusCode,
};

const WINDOW: Duration = Duration::from_secs(60);
const MAX_ATTEMPTS: u32 = 100_000;
const MAX_TRUSTED_PROXIES: usize = 64;
/// Only the last entries of a forwarding chain are read.
const MAX_FORWARDED_ADDRESSES: usize = 32;
/// The longest textual IP address, with some room for surrounding spaces.
const MAX_FORWARDED_ENTRY: usize = 64;
/// Client keys tracked per window and limiter. Further addresses share a budget per reserve
/// network (IPv4 /24, IPv6 /48), so the collateral of a flood stays inside the flooding
/// networks.
const MAX_TRACKED_CLIENTS: usize = 16_384;
/// Network keys tracked per window and limiter after the client keys. Further clients share
/// the one unattributable budget, so a map holds at most one more entry.
const MAX_TRACKED_NETWORKS: usize = 4_096;
/// Scopes, such as protected links, tracked per window and limiter. Further scopes are refused
/// until the window ends.
const MAX_TRACKED_SCOPES: usize = 4_096;
/// Client keys with a recent correct password or token, per limiter. Only a successful
/// verification adds one, so a flood without a password cannot fill the list; when it is full,
/// the oldest entry gives way. Each limiter keeps its own list, so a protected-link password,
/// which visitors share by design, never makes a client known to the admin sign-in, setup, or
/// recovery limiters.
const MAX_KNOWN_CLIENTS: usize = 1_024;
/// How long a successful verification marks its client key as known.
pub(crate) const KNOWN_CLIENT_LIFETIME: Duration = Duration::from_secs(30 * 24 * 60 * 60);

#[derive(Clone, Debug, Default)]
pub struct TrustedProxies(Vec<Network>);

#[derive(Clone, Debug)]
pub(crate) enum Network {
    V4 { address: u32, mask: u32 },
    V6 { address: u128, mask: u128 },
}

impl TrustedProxies {
    /// No trusted proxies.
    pub const NONE: Self = Self(Vec::new());

    /// Accepts a comma-separated list of IP addresses and CIDR networks.
    pub fn parse(value: &str) -> Result<Self, &'static str> {
        if value.trim().is_empty() {
            return Ok(Self::default());
        }
        let networks = value
            .split(',')
            .take(MAX_TRUSTED_PROXIES + 1)
            .map(|network| Network::parse(network.trim(), PROXY_ERROR))
            .collect::<Result<Vec<_>, _>>()?;
        if networks.len() > MAX_TRUSTED_PROXIES {
            return Err("TRUSTED_PROXIES allows at most 64 entries");
        }
        Ok(Self(networks))
    }

    /// Trusted entries that cover more than a few addresses. Every peer inside a trusted range
    /// may choose the client address through `X-Forwarded-For`, so a range that spans a Docker
    /// network also trusts every other container in it.
    pub fn wide_ranges(&self) -> Vec<String> {
        self.0
            .iter()
            .map(Network::base)
            .filter(|(address, prefix)| match address {
                IpAddr::V4(_) => *prefix < 30,
                IpAddr::V6(_) => *prefix < 126,
            })
            .map(|(address, prefix)| format!("{address}/{prefix}"))
            .collect()
    }

    /// The client address for display and logs. An unattributable request reports the TCP
    /// peer.
    pub fn client(&self, request: &Request) -> IpAddr {
        match self.client_key(request) {
            ClientKey::Address(address) => address,
            _ => peer(request).to_canonical(),
        }
    }

    /// The budget key of a request: the TCP peer, or with a trusted peer the first untrusted
    /// address of its `X-Forwarded-For` chain, read from the right. A chain that cannot be
    /// read reliably (several header fields, an unreadable or overlong entry, or more than 32
    /// trusted hops) is unattributable and never charged to the proxy's own key.
    pub(crate) fn client_key(&self, request: &Request) -> ClientKey {
        let address = peer(request).to_canonical();
        if !self.contains(address) {
            return ClientKey::address(address);
        }

        // A trusted ingress must overwrite the field or append the observed sender.
        // Walk back from the connection until the chain crosses the trust boundary.
        let fields = request.headers().get_all("x-forwarded-for");
        let mut values = fields.iter();
        let Some(field) = values.next() else {
            // The proxy itself sent the request.
            return ClientKey::address(address);
        };
        if values.next().is_some() {
            return ClientKey::Unattributable;
        }
        // Read raw bytes: only the entries walked must be valid, so bytes a client put in
        // front of the proxy's entries cannot make the chain unattributable.
        for (index, value) in field.as_bytes().rsplit(|byte| *byte == b',').enumerate() {
            let value = value.trim_ascii();
            if index == MAX_FORWARDED_ADDRESSES || value.len() > MAX_FORWARDED_ENTRY {
                return ClientKey::Unattributable;
            }
            let Some(candidate) = std::str::from_utf8(value)
                .ok()
                .and_then(|value| value.parse::<IpAddr>().ok())
            else {
                return ClientKey::Unattributable;
            };
            let candidate = candidate.to_canonical();
            if !self.contains(candidate) {
                return ClientKey::address(candidate);
            }
        }
        // Every hop is trusted infrastructure.
        ClientKey::address(address)
    }

    pub(crate) fn contains(&self, candidate: IpAddr) -> bool {
        self.0.iter().any(|network| network.contains(candidate))
    }
}

fn peer(request: &Request) -> IpAddr {
    request
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map_or(IpAddr::V4(Ipv4Addr::LOCALHOST), |ConnectInfo(peer)| {
            peer.ip()
        })
}

const PROXY_ERROR: &str =
    "TRUSTED_PROXIES must contain IP addresses or CIDR networks with nonzero prefixes";

/// Charges requests that never reach the router, because the HTTP parser refused their head, to
/// an unauthenticated budget, as malformed credentials are. A trusted proxy is never charged
/// itself: its forwarding header was not read, so such requests share the unattributable budget.
#[derive(Clone)]
pub struct MalformedRequests {
    limiter: Arc<AttemptLimiter>,
    proxies: TrustedProxies,
}

impl MalformedRequests {
    pub(crate) fn new(limiter: Arc<AttemptLimiter>, proxies: TrustedProxies) -> Self {
        Self { limiter, proxies }
    }

    pub(crate) fn charge(&self, peer: IpAddr) {
        let address = peer.to_canonical();
        let key = if self.proxies.contains(address) {
            ClientKey::Unattributable
        } else {
            ClientKey::address(address)
        };
        // The response is already the parser's `400`; the charge only counts.
        let _ = self.limiter.allow(key);
    }
}

impl fmt::Debug for MalformedRequests {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("MalformedRequests")
    }
}

/// IPv6 clients usually control a whole /64, so they share one budget per /64 prefix.
pub(crate) fn budget_key(peer: IpAddr) -> IpAddr {
    match peer.to_canonical() {
        IpAddr::V6(address) => IpAddr::V6(std::net::Ipv6Addr::from(
            u128::from(address) & (u128::MAX << 64),
        )),
        address => address,
    }
}

/// The network that shares one reserve: an IPv4 /24 or an IPv6 /48.
fn reserve_network(address: IpAddr) -> IpAddr {
    match address {
        IpAddr::V4(address) => IpAddr::V4(Ipv4Addr::from(u32::from(address) & 0xffff_ff00)),
        IpAddr::V6(address) => IpAddr::V6(std::net::Ipv6Addr::from(
            u128::from(address) & (u128::MAX << 80),
        )),
    }
}

/// Whose budget a request uses.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum ClientKey {
    /// A client address. IPv6 addresses are reduced to their /64 prefix.
    Address(IpAddr),
    /// An authenticated browser session, by a digest of its token.
    Session(u128),
    /// An authenticated API key, by its ID.
    ApiKey(i64),
    /// All clients of one reserve network, used once the limiter tracks too many client keys.
    Network(IpAddr),
    /// Requests that cannot be attributed to one client. They share one budget and never
    /// receive a reserve.
    Unattributable,
}

impl ClientKey {
    pub(crate) fn address(address: IpAddr) -> Self {
        Self::Address(budget_key(address))
    }

    /// The key to use in a map that already holds `tracked` other keys.
    fn bounded(self, tracked: usize) -> Self {
        if tracked < MAX_TRACKED_CLIENTS {
            return self;
        }
        match self {
            _ if tracked >= MAX_TRACKED_CLIENTS + MAX_TRACKED_NETWORKS => Self::Unattributable,
            Self::Address(address) => Self::Network(reserve_network(address)),
            Self::Network(_) => self,
            _ => Self::Unattributable,
        }
    }

    /// The reserve network of an attributable client.
    fn network(self) -> Option<IpAddr> {
        match self {
            Self::Address(address) => Some(reserve_network(address)),
            Self::Network(network) => Some(network),
            _ => None,
        }
    }
}

impl Network {
    pub(crate) fn contains(&self, candidate: IpAddr) -> bool {
        match (self, candidate.to_canonical()) {
            (Self::V4 { address, mask }, IpAddr::V4(candidate)) => {
                (u32::from(candidate) & *mask) == *address
            }
            (Self::V6 { address, mask }, IpAddr::V6(candidate)) => {
                (u128::from(candidate) & *mask) == *address
            }
            _ => false,
        }
    }

    /// The first address and the prefix length in bits.
    pub(crate) fn base(&self) -> (IpAddr, u32) {
        match self {
            Self::V4 { address, mask } => (IpAddr::V4(Ipv4Addr::from(*address)), mask.count_ones()),
            Self::V6 { address, mask } => (
                IpAddr::V6(std::net::Ipv6Addr::from(*address)),
                mask.count_ones(),
            ),
        }
    }

    pub(crate) fn parse(value: &str, error: &'static str) -> Result<Self, &'static str> {
        let (address, prefix) = match value.split_once('/') {
            Some((address, prefix)) => (address, Some(prefix.parse::<u32>().map_err(|_| error)?)),
            None => (value, None),
        };
        let address = address.parse::<IpAddr>().map_err(|_| error)?;
        match (address, address.to_canonical()) {
            (IpAddr::V6(_), IpAddr::V4(address)) => {
                let prefix = prefix.unwrap_or(128);
                if !(97..=128).contains(&prefix) {
                    return Err(error);
                }
                Ok(Self::v4(address, prefix - 96))
            }
            (IpAddr::V4(address), _) => {
                let prefix = prefix.unwrap_or(32);
                if !(1..=32).contains(&prefix) {
                    return Err(error);
                }
                Ok(Self::v4(address, prefix))
            }
            (IpAddr::V6(address), _) => {
                let prefix = prefix.unwrap_or(128);
                if !(1..=128).contains(&prefix) {
                    return Err(error);
                }
                let mask = u128::MAX << (128 - prefix);
                Ok(Self::V6 {
                    address: u128::from(address) & mask,
                    mask,
                })
            }
        }
    }

    fn v4(address: Ipv4Addr, prefix: u32) -> Self {
        let mask = u32::MAX << (32 - prefix);
        Self::V4 {
            address: u32::from(address) & mask,
            mask,
        }
    }
}

#[derive(Clone, Copy)]
pub struct RateLimit {
    per_peer: u32,
    global: u32,
}

impl RateLimit {
    pub const PASSWORD_DEFAULT: Self = Self {
        per_peer: 8,
        global: 60,
    };
    /// Protected-link passwords per link: attempts per client key and across all clients. The
    /// ceiling stays below the process-wide password budget, so guessing one link's password
    /// leaves attempts for every other link.
    pub const PASSWORD_LINK_DEFAULT: Self = Self {
        per_peer: 5,
        global: 30,
    };
    pub const SENSITIVE_DEFAULT: Self = Self::PASSWORD_DEFAULT;
    pub const ADMIN_DEFAULT: Self = Self {
        per_peer: 240,
        global: 4_000,
    };

    pub fn new(per_peer: u32, global: u32) -> Result<Self, &'static str> {
        if per_peer == 0 || global < per_peer || global > MAX_ATTEMPTS {
            return Err("rate limits require 1 <= per-peer <= global <= 100000");
        }
        Ok(Self { per_peer, global })
    }

    pub fn per_peer(self) -> u32 {
        self.per_peer
    }

    pub fn global(self) -> u32 {
        self.global
    }
}

/// A small budget per client that a full shared ceiling cannot take away.
///
/// While a ceiling is full, a client key whose own record in the window holds fewer than
/// `per_key` charged attempts may still try. Those attempts draw on a separate reserve pool
/// as large as the ceiling, and at most `per_network` reserve charges come from one IPv4 /24
/// or IPv6 /48 network. So an attacker needs many networks to drain the reserve.
///
/// A client key that verified correctly for the same scope within [`KNOWN_CLIENT_LIFETIME`]
/// draws on a second pool of the same size first, with `per_known_network` charges per
/// network, so attackers in its network cannot use up its reserve without the password. The
/// total charged attempts per window stay below twice the ceiling for clients without a
/// recent success, and three times the ceiling in all.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Reserve {
    per_key: u32,
    per_network: u32,
    per_known_network: u32,
}

impl Reserve {
    pub(crate) const NONE: Self = Self {
        per_key: 0,
        per_network: 0,
        per_known_network: 0,
    };
    /// Password and token checks: a client without a failed attempt in the window may try
    /// once more while the ceiling is full.
    pub(crate) const VERIFICATION: Self = Self {
        per_key: 1,
        per_network: 2,
        per_known_network: 8,
    };
    /// Unauthenticated admin API requests, such as the session status of the sign-in page.
    /// Plain request budgets never verify anything, so no client becomes known.
    pub(crate) const REQUESTS: Self = Self {
        per_key: 10,
        per_network: 20,
        per_known_network: 0,
    };
}

/// Fixed one-minute windows with a budget per client key and a shared ceiling, optionally
/// also per scope (such as a protected link).
///
/// Every admitted attempt counts toward its client's budget. It also counts toward the
/// shared ceilings until [`Attempt::release`] is called, which callers do when a password or
/// token was correct or when nothing was verified. So only failed verifications fill a
/// ceiling, and a correct password never uses it up. A refused attempt counts toward no
/// budget.
pub(crate) struct AttemptLimiter {
    name: &'static str,
    limit: RateLimit,
    /// An optional budget per object, such as a protected link.
    scoped: Option<RateLimit>,
    reserve: Reserve,
    window: Mutex<Window>,
    /// Client keys with a recent successful verification, by scope (`None` for unscoped
    /// verifications such as sign-in). A scoped success adds only its scope, so the password of
    /// one protected link earns no known-client reserve against another. The list outlives
    /// windows and is kept in memory only.
    known: Mutex<HashMap<(Option<i64>, ClientKey), Instant>>,
}

#[derive(Default)]
struct Usage {
    /// Admitted attempts, which the client's budget bounds.
    attempts: u32,
    /// Attempts that still count toward a shared ceiling.
    charged: u32,
}

#[derive(Default)]
struct Ceiling {
    charged: u32,
    reserved: u32,
    networks: HashMap<IpAddr, u32>,
    /// Reserve charges of known clients, in their own pool.
    known_reserved: u32,
    known_networks: HashMap<IpAddr, u32>,
}

/// Counters of one window. Each map is bounded: client keys by `MAX_TRACKED_CLIENTS`,
/// scopes by `MAX_TRACKED_SCOPES`, and reserve networks by the reserve pool.
struct Window {
    since: Instant,
    generation: u64,
    clients: HashMap<ClientKey, Usage>,
    process: Ceiling,
    scopes: HashMap<i64, Ceiling>,
    scope_clients: HashMap<(i64, ClientKey), Usage>,
    /// Budgets already reported as exhausted in this window.
    reported: u8,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Charge {
    Ceiling,
    Reserve(IpAddr),
    KnownReserve(IpAddr),
}

#[derive(Clone, Copy)]
enum Exhausted {
    Client = 1,
    Ceiling = 2,
    ScopeClient = 4,
    ScopeCeiling = 8,
}

impl Exhausted {
    fn name(self) -> &'static str {
        match self {
            Self::Client => "client",
            Self::Ceiling => "shared",
            Self::ScopeClient => "client_per_object",
            Self::ScopeCeiling => "shared_per_object",
        }
    }
}

/// An admitted attempt. Dropping it keeps it charged, as a failed attempt.
#[must_use]
pub(crate) struct Attempt<'a> {
    limiter: &'a AttemptLimiter,
    generation: u64,
    /// The client as requested, before a full map coarsened it.
    client: ClientKey,
    key: ClientKey,
    process: Option<Charge>,
    scope: Option<(i64, ClientKey, Option<Charge>)>,
}

impl Attempt<'_> {
    /// Releases the attempt after a correct password or token and marks the client key as
    /// known: for the scope of a scoped attempt, otherwise for the limiter. Returns whether the
    /// key was already known there, as a sign-in notification needs to tell.
    pub(crate) fn succeed(self) -> bool {
        let known = self.limiter.mark_known(self.client, self.scope_id());
        self.release();
        known
    }

    fn scope_id(&self) -> Option<i64> {
        self.scope.map(|(scope, _, _)| scope)
    }

    /// Removes the attempt from the shared ceilings, because nothing was verified. It still
    /// counts toward the client's own budget. A correct password uses [`Self::succeed`].
    pub(crate) fn release(self) {
        let Ok(mut window) = self.limiter.window.lock() else {
            return;
        };
        if window.generation != self.generation {
            return;
        }
        if let Some(usage) = window.clients.get_mut(&self.key) {
            usage.charged = usage.charged.saturating_sub(1);
        }
        if let Some(charge) = self.process {
            window.process.refund(charge);
        }
        if let Some((scope, key, charge)) = self.scope {
            if let Some(usage) = window.scope_clients.get_mut(&(scope, key)) {
                usage.charged = usage.charged.saturating_sub(1);
            }
            if let (Some(charge), Some(ceiling)) = (charge, window.scopes.get_mut(&scope)) {
                ceiling.refund(charge);
            }
        }
    }
}

impl Ceiling {
    /// Whether one more attempt fits, and from which pool. `None` refuses it.
    fn admits(
        &self,
        limit: RateLimit,
        key: ClientKey,
        usage: &Usage,
        reserve: Reserve,
        known: bool,
    ) -> Option<Charge> {
        if self.charged < limit.global {
            return Some(Charge::Ceiling);
        }
        let network = key.network()?;
        if usage.charged >= reserve.per_key {
            return None;
        }
        let count = |networks: &HashMap<IpAddr, u32>| networks.get(&network).copied().unwrap_or(0);
        if known
            && self.known_reserved < limit.global
            && count(&self.known_networks) < reserve.per_known_network
        {
            return Some(Charge::KnownReserve(network));
        }
        (self.reserved < limit.global && count(&self.networks) < reserve.per_network)
            .then_some(Charge::Reserve(network))
    }

    fn charge(&mut self, charge: Charge) {
        match charge {
            Charge::Ceiling => self.charged += 1,
            Charge::Reserve(network) => {
                self.reserved += 1;
                *self.networks.entry(network).or_default() += 1;
            }
            Charge::KnownReserve(network) => {
                self.known_reserved += 1;
                *self.known_networks.entry(network).or_default() += 1;
            }
        }
    }

    fn refund(&mut self, charge: Charge) {
        let (pool, networks, network) = match charge {
            Charge::Ceiling => {
                self.charged = self.charged.saturating_sub(1);
                return;
            }
            Charge::Reserve(network) => (&mut self.reserved, &mut self.networks, network),
            Charge::KnownReserve(network) => {
                (&mut self.known_reserved, &mut self.known_networks, network)
            }
        };
        *pool = pool.saturating_sub(1);
        if let Some(count) = networks.get_mut(&network) {
            *count = count.saturating_sub(1);
            if *count == 0 {
                networks.remove(&network);
            }
        }
    }
}

/// The key a client uses in a map, falling back to coarser keys once the map is full. A known
/// client keeps its own key: only successful verifications make one, so they add at most
/// `MAX_KNOWN_CLIENTS` entries beyond the bound.
fn bounded_key(clients: &HashMap<ClientKey, Usage>, key: ClientKey, known: bool) -> ClientKey {
    if known && clients.len() < MAX_TRACKED_CLIENTS + MAX_TRACKED_NETWORKS + MAX_KNOWN_CLIENTS + 1 {
        return key;
    }
    let mut key = key;
    while !clients.contains_key(&key) {
        let coarser = key.bounded(clients.len());
        if coarser == key {
            break;
        }
        key = coarser;
    }
    key
}

fn bounded_scope_key(
    clients: &HashMap<(i64, ClientKey), Usage>,
    scope: i64,
    key: ClientKey,
    known: bool,
) -> ClientKey {
    if known && clients.len() < MAX_TRACKED_CLIENTS + MAX_TRACKED_NETWORKS + MAX_KNOWN_CLIENTS + 1 {
        return key;
    }
    let mut key = key;
    while !clients.contains_key(&(scope, key)) {
        let coarser = key.bounded(clients.len());
        if coarser == key {
            break;
        }
        key = coarser;
    }
    key
}

impl AttemptLimiter {
    pub(crate) fn with_limit(name: &'static str, limit: RateLimit) -> Self {
        Self {
            name,
            limit,
            scoped: None,
            reserve: Reserve::NONE,
            window: Mutex::new(Window {
                since: Instant::now(),
                generation: 0,
                clients: HashMap::new(),
                process: Ceiling::default(),
                scopes: HashMap::new(),
                scope_clients: HashMap::new(),
                reported: 0,
            }),
            known: Mutex::new(HashMap::new()),
        }
    }

    /// Only a budget per client key, without a shared ceiling.
    #[cfg(test)]
    pub(crate) fn per_client(name: &'static str, per_peer: u32) -> Self {
        Self::with_limit(
            name,
            RateLimit {
                per_peer,
                global: u32::MAX,
            },
        )
    }

    /// Adds a budget per scope: `per_peer` attempts per client key and scope, and `global`
    /// attempts per scope across all clients.
    pub(crate) fn with_scope_limit(
        name: &'static str,
        limit: RateLimit,
        scoped: RateLimit,
    ) -> Self {
        Self {
            scoped: Some(scoped),
            ..Self::with_limit(name, limit)
        }
    }

    pub(crate) fn with_reserve(mut self, reserve: Reserve) -> Self {
        self.reserve = reserve;
        self
    }

    /// Counts one request that stays charged, for plain request budgets.
    pub(crate) fn allow(&self, key: ClientKey) -> Result<(), StatusCode> {
        self.check(key, None).map(|_| ())
    }

    /// Admits one verification attempt. Call [`Attempt::release`] when it succeeded.
    pub(crate) fn begin(&self, key: ClientKey) -> Result<Attempt<'_>, StatusCode> {
        self.check(key, None)
    }

    /// Admits one verification attempt against the client, process, and scope budgets.
    pub(crate) fn begin_scoped(
        &self,
        key: ClientKey,
        scope: i64,
    ) -> Result<Attempt<'_>, StatusCode> {
        self.check(key, Some(scope))
    }

    /// Whether a client key verified correctly for this scope within the known-client lifetime.
    /// Shared and unattributable keys are never known.
    pub(crate) fn is_known(&self, key: ClientKey, scope: Option<i64>) -> bool {
        if !matches!(key, ClientKey::Address(_)) {
            return false;
        }
        self.known.lock().is_ok_and(|known| {
            known
                .get(&(scope, key))
                .is_some_and(|since| since.elapsed() < KNOWN_CLIENT_LIFETIME)
        })
    }

    /// Records a successful verification for its scope, or for the limiter without one, and
    /// returns whether the key was already known there.
    fn mark_known(&self, key: ClientKey, scope: Option<i64>) -> bool {
        if !matches!(key, ClientKey::Address(_)) {
            return false;
        }
        let Ok(mut known) = self.known.lock() else {
            return false;
        };
        let now = Instant::now();
        let entry = (scope, key);
        let was_known = known
            .get(&entry)
            .is_some_and(|since| since.elapsed() < KNOWN_CLIENT_LIFETIME);
        if !known.contains_key(&entry) && known.len() >= MAX_KNOWN_CLIENTS {
            known.retain(|_, since| since.elapsed() < KNOWN_CLIENT_LIFETIME);
            if known.len() >= MAX_KNOWN_CLIENTS
                && let Some(oldest) = known
                    .iter()
                    .min_by_key(|(_, since)| **since)
                    .map(|(entry, _)| *entry)
            {
                known.remove(&oldest);
            }
        }
        known.insert(entry, now);
        was_known
    }

    fn check(&self, key: ClientKey, scope: Option<i64>) -> Result<Attempt<'_>, StatusCode> {
        // A scoped attempt draws on the known-client pools, of the process ceiling and of its
        // scope, only after a success for that same scope.
        let known_scope = self.is_known(key, scope);
        let known_process = known_scope;
        let client = key;
        let mut window = self
            .window
            .lock()
            .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
        if window.since.elapsed() >= WINDOW {
            window.since = Instant::now();
            window.generation = window.generation.wrapping_add(1);
            window.clients.clear();
            window.process = Ceiling::default();
            window.scopes.clear();
            window.scope_clients.clear();
            window.reported = 0;
        }
        let window = &mut *window;
        let key = bounded_key(&window.clients, key, known_process);
        let empty = Usage::default();
        let usage = window.clients.get(&key).unwrap_or(&empty);
        if usage.attempts >= self.limit.per_peer {
            return Err(self.exhausted(window, Exhausted::Client));
        }
        // Without a shared ceiling, nothing is charged to one.
        let process = if self.limit.global == u32::MAX {
            None
        } else {
            Some(
                window
                    .process
                    .admits(self.limit, key, usage, self.reserve, known_process)
                    .ok_or_else(|| self.exhausted(window, Exhausted::Ceiling))?,
            )
        };
        let scope = match scope.zip(self.scoped) {
            None => None,
            Some((scope, limit)) => {
                if !window.scopes.contains_key(&scope) && window.scopes.len() >= MAX_TRACKED_SCOPES
                {
                    return Err(self.exhausted(window, Exhausted::ScopeCeiling));
                }
                let scope_key = if known_scope {
                    bounded_scope_key(&window.scope_clients, scope, client, true)
                } else {
                    bounded_scope_key(&window.scope_clients, scope, key, false)
                };
                let usage = window
                    .scope_clients
                    .get(&(scope, scope_key))
                    .unwrap_or(&empty);
                if usage.attempts >= limit.per_peer {
                    return Err(self.exhausted(window, Exhausted::ScopeClient));
                }
                let empty_ceiling = Ceiling::default();
                let charge = window
                    .scopes
                    .get(&scope)
                    .unwrap_or(&empty_ceiling)
                    .admits(limit, scope_key, usage, self.reserve, known_scope)
                    .ok_or_else(|| self.exhausted(window, Exhausted::ScopeCeiling))?;
                Some((scope, scope_key, limit, charge))
            }
        };

        let usage = window.clients.entry(key).or_default();
        usage.attempts += 1;
        usage.charged += 1;
        if let Some(charge) = process {
            window.process.charge(charge);
            if window.process.charged == self.limit.global && charge == Charge::Ceiling {
                self.report(window, Exhausted::Ceiling);
            }
        }
        let scope = scope.map(|(scope, scope_key, limit, charge)| {
            let usage = window.scope_clients.entry((scope, scope_key)).or_default();
            usage.attempts += 1;
            usage.charged += 1;
            let ceiling = window.scopes.entry(scope).or_default();
            ceiling.charge(charge);
            if ceiling.charged == limit.global && charge == Charge::Ceiling {
                self.report(window, Exhausted::ScopeCeiling);
            }
            (scope, scope_key, Some(charge))
        });
        Ok(Attempt {
            limiter: self,
            generation: window.generation,
            client,
            key,
            process,
            scope,
        })
    }

    /// Logs the first time per window that a budget of this limiter is used up. The event
    /// names neither the client nor the account.
    fn report(&self, window: &mut Window, budget: Exhausted) {
        let bit = budget as u8;
        if window.reported & bit == 0 {
            window.reported |= bit;
            tracing::warn!(
                limiter = self.name,
                budget = budget.name(),
                "rate limit reached for this minute"
            );
        }
    }

    fn exhausted(&self, window: &mut Window, budget: Exhausted) -> StatusCode {
        self.report(window, budget);
        StatusCode::TOO_MANY_REQUESTS
    }
}

#[cfg(test)]
mod tests {
    use super::TrustedProxies as Proxies;

    #[test]
    fn wide_trusted_ranges_are_reported() {
        let proxies =
            Proxies::parse("172.31.53.2, 10.0.0.0/30, 172.18.0.0/16, ::1, fd00::/64").unwrap();
        assert_eq!(proxies.wide_ranges(), ["172.18.0.0/16", "fd00::/64"]);
        assert!(
            Proxies::parse("192.0.2.7")
                .unwrap()
                .wide_ranges()
                .is_empty()
        );
    }

    use super::*;
    use axum::body::Body;

    fn request(peer: &str, forwarded: &str) -> Request {
        let mut request = Request::builder()
            .header("x-forwarded-for", forwarded)
            .body(Body::empty())
            .unwrap();
        request
            .extensions_mut()
            .insert(ConnectInfo(peer.parse::<SocketAddr>().unwrap()));
        request
    }

    fn key(address: &str) -> ClientKey {
        ClientKey::address(address.parse().unwrap())
    }

    /// One distinct client in its own /24 network per index.
    fn spread(index: u32) -> ClientKey {
        ClientKey::address(IpAddr::V4(Ipv4Addr::from(0x0a00_0001 + (index << 8))))
    }

    const LIMITED: Result<(), StatusCode> = Err(StatusCode::TOO_MANY_REQUESTS);

    fn fail(limiter: &AttemptLimiter, key: ClientKey) -> Result<(), StatusCode> {
        limiter.begin(key).map(drop)
    }

    fn succeed(limiter: &AttemptLimiter, key: ClientKey) -> Result<(), StatusCode> {
        limiter.begin(key).map(Attempt::release)
    }

    fn fail_scoped(limiter: &AttemptLimiter, key: ClientKey, scope: i64) -> Result<(), StatusCode> {
        limiter.begin_scoped(key, scope).map(drop)
    }

    #[test]
    fn ipv6_clients_share_a_budget_per_64_prefix() {
        let limiter = AttemptLimiter::with_limit("test", RateLimit::new(2, 100).unwrap());
        assert!(limiter.allow(key("2001:db8:1:2::10")).is_ok());
        assert!(limiter.allow(key("2001:db8:1:2:ffff::1")).is_ok());
        assert_eq!(limiter.allow(key("2001:db8:1:2::10")), LIMITED);
        assert!(limiter.allow(key("2001:db8:1:3::10")).is_ok());
        assert_eq!(key("::ffff:192.0.2.1"), key("192.0.2.1"));
    }

    #[test]
    fn uses_only_forwarding_from_a_trusted_immediate_peer() {
        let proxies = TrustedProxies::parse("192.0.2.0/24, 2001:db8::5").unwrap();
        let direct = request("198.51.100.1:8080", "203.0.113.10");
        assert_eq!(
            proxies.client(&direct),
            "198.51.100.1".parse::<IpAddr>().unwrap()
        );

        let chain = request(
            "192.0.2.4:8080",
            "ignored-prefix, 198.51.100.1, 2001:db8::5",
        );
        assert_eq!(
            proxies.client(&chain),
            "198.51.100.1".parse::<IpAddr>().unwrap()
        );
        assert_eq!(proxies.client_key(&chain), key("198.51.100.1"));
    }

    #[test]
    fn unreadable_chains_from_a_trusted_peer_are_unattributable() {
        let proxies = TrustedProxies::parse("192.0.2.0/24").unwrap();
        let peer = "192.0.2.4".parse::<IpAddr>().unwrap();
        let unreadable = request("[::ffff:192.0.2.4]:8080", "198.51.100.1, unknown");
        assert_eq!(proxies.client_key(&unreadable), ClientKey::Unattributable);
        // Display falls back to the peer.
        assert_eq!(proxies.client(&unreadable), peer);
        let mut duplicate = request("192.0.2.4:8080", "198.51.100.1");
        duplicate
            .headers_mut()
            .append("x-forwarded-for", "203.0.113.10".parse().unwrap());
        assert_eq!(proxies.client_key(&duplicate), ClientKey::Unattributable);
        let hops = format!("198.51.100.1{}", ", 192.0.2.9".repeat(40));
        assert_eq!(
            proxies.client_key(&request("192.0.2.4:8080", &hops)),
            ClientKey::Unattributable
        );
        let long_entry = format!("198.51.100.1, {}", "1".repeat(100));
        assert_eq!(
            proxies.client_key(&request("192.0.2.4:8080", &long_entry)),
            ClientKey::Unattributable
        );
        assert_eq!(
            proxies.client_key(&request("192.0.2.4:8080", "")),
            ClientKey::Unattributable
        );
        // Bytes before the entries the proxy appended do not matter.
        let mut prefixed = request("192.0.2.4:8080", "x");
        prefixed.headers_mut().insert(
            "x-forwarded-for",
            axum::http::HeaderValue::from_bytes(b"\xff\xfe junk, 198.51.100.1").unwrap(),
        );
        assert_eq!(proxies.client_key(&prefixed), key("198.51.100.1"));
        let mut walked = request("192.0.2.4:8080", "x");
        walked.headers_mut().insert(
            "x-forwarded-for",
            axum::http::HeaderValue::from_bytes(b"198.51.100.1, \xff").unwrap(),
        );
        assert_eq!(proxies.client_key(&walked), ClientKey::Unattributable);
        assert!(TrustedProxies::parse("0.0.0.0/0").is_err());
        assert!(TrustedProxies::parse("192.0.2.4,").is_err());
    }

    #[test]
    fn long_chains_use_the_address_the_proxy_appended_and_trusted_chains_the_peer() {
        let proxies = TrustedProxies::parse("192.0.2.0/24").unwrap();
        let padded = format!("{}203.0.113.5", "198.51.100.1, ".repeat(400));
        assert!(padded.len() > 4096);
        assert_eq!(
            proxies.client_key(&request("192.0.2.4:8080", &padded)),
            key("203.0.113.5")
        );
        // A request from trusted infrastructure only, with or without the header.
        assert_eq!(
            proxies.client_key(&request("192.0.2.4:8080", "192.0.2.7")),
            key("192.0.2.4")
        );
        let mut plain = request("192.0.2.4:8080", "x");
        plain.headers_mut().remove("x-forwarded-for");
        assert_eq!(proxies.client_key(&plain), key("192.0.2.4"));
    }

    #[test]
    fn plain_budgets_count_every_request_per_client_and_globally() {
        let limiter = AttemptLimiter::with_limit("test", RateLimit::new(1, 2).unwrap());
        assert_eq!(limiter.allow(key("192.0.2.1")), Ok(()));
        assert_eq!(limiter.allow(key("192.0.2.1")), LIMITED);
        assert_eq!(limiter.allow(key("192.0.2.2")), Ok(()));
        // Without a reserve, the full ceiling refuses everyone.
        assert_eq!(limiter.allow(key("192.0.2.3")), LIMITED);
        assert_eq!(limiter.window.lock().unwrap().clients.len(), 2);
    }

    #[test]
    fn only_failed_verifications_fill_the_shared_ceiling() {
        let limiter = AttemptLimiter::with_limit(
            "test",
            RateLimit {
                per_peer: 3,
                global: 2,
            },
        )
        .with_reserve(Reserve::VERIFICATION);
        let owner = key("203.0.113.9");
        for _ in 0..3 {
            assert_eq!(succeed(&limiter, owner), Ok(()));
        }
        // Successes still count toward the client's own budget.
        assert_eq!(succeed(&limiter, owner), LIMITED);
        assert_eq!(limiter.window.lock().unwrap().process.charged, 0);
        assert_eq!(fail(&limiter, key("192.0.2.1")), Ok(()));
        assert_eq!(fail(&limiter, key("192.0.2.1")), Ok(()));
        assert_eq!(limiter.window.lock().unwrap().process.charged, 2);
    }

    #[test]
    fn a_full_ceiling_keeps_a_reserve_for_clients_without_failures() {
        let limiter = AttemptLimiter::with_limit("test", RateLimit::new(8, 60).unwrap())
            .with_reserve(Reserve::VERIFICATION);
        // Eight clients with eight failures each fill the ceiling of 60.
        for client in 0..8 {
            for _ in 0..8 {
                let _ = fail(&limiter, spread(client));
            }
        }
        assert_eq!(limiter.window.lock().unwrap().process.charged, 60);
        // A client that already failed gets no reserve.
        assert_eq!(fail(&limiter, spread(7)), LIMITED);
        // A fresh client with the correct password still signs in, repeatedly.
        let owner = key("203.0.113.9");
        assert_eq!(succeed(&limiter, owner), Ok(()));
        assert_eq!(succeed(&limiter, owner), Ok(()));
        // A fresh client gets one failed attempt from the reserve, then waits.
        let guesser = key("198.51.100.20");
        assert_eq!(fail(&limiter, guesser), Ok(()));
        assert_eq!(fail(&limiter, guesser), LIMITED);
        // The unattributable key never has a reserve.
        assert_eq!(fail(&limiter, ClientKey::Unattributable), LIMITED);
    }

    #[test]
    fn the_reserve_is_bounded_per_network_and_in_total() {
        let limiter = AttemptLimiter::with_limit("test", RateLimit::new(8, 60).unwrap())
            .with_reserve(Reserve::VERIFICATION);
        for client in 0..8 {
            for _ in 0..8 {
                let _ = fail(&limiter, spread(client));
            }
        }
        // Two failing clients per /24 use up that network's reserve.
        assert_eq!(fail(&limiter, key("198.51.100.1")), Ok(()));
        assert_eq!(fail(&limiter, key("198.51.100.2")), Ok(()));
        assert_eq!(fail(&limiter, key("198.51.100.3")), LIMITED);
        // A /48 shares one reserve across its /64 prefixes.
        assert_eq!(fail(&limiter, key("2001:db8:1:1::1")), Ok(()));
        assert_eq!(fail(&limiter, key("2001:db8:1:2::1")), Ok(()));
        assert_eq!(fail(&limiter, key("2001:db8:1:3::1")), LIMITED);
        // Thousands of fresh clients across networks get at most the ceiling again.
        let admitted = (100..5_000)
            .filter(|client| fail(&limiter, spread(*client)).is_ok())
            .count();
        assert_eq!(admitted, 60 - 4);
        let window = limiter.window.lock().unwrap();
        assert_eq!(window.process.charged + window.process.reserved, 120);
        assert!(window.process.networks.len() <= 60);
        drop(window);
        // Once the reserve is gone, a fresh client waits for the next window.
        assert_eq!(succeed(&limiter, key("203.0.113.9")), LIMITED);
    }

    #[test]
    fn released_reserve_attempts_return_to_the_pool() {
        let limiter = AttemptLimiter::with_limit("test", RateLimit::new(2, 2).unwrap())
            .with_reserve(Reserve::VERIFICATION);
        assert_eq!(fail(&limiter, key("192.0.2.1")), Ok(()));
        assert_eq!(fail(&limiter, key("192.0.2.1")), Ok(()));
        let attempt = limiter.begin(key("198.51.100.1")).unwrap();
        assert_eq!(limiter.window.lock().unwrap().process.reserved, 1);
        attempt.release();
        let window = limiter.window.lock().unwrap();
        assert_eq!(window.process.reserved, 0);
        assert!(window.process.networks.is_empty());
        assert_eq!(window.clients[&key("198.51.100.1")].attempts, 1);
    }

    #[test]
    fn an_attempt_from_an_earlier_window_releases_nothing() {
        let limiter = AttemptLimiter::with_limit("test", RateLimit::new(2, 2).unwrap());
        let attempt = limiter.begin(key("192.0.2.1")).unwrap();
        {
            let mut window = limiter.window.lock().unwrap();
            window.since -= WINDOW;
        }
        assert_eq!(fail(&limiter, key("192.0.2.2")), Ok(()));
        attempt.release();
        assert_eq!(limiter.window.lock().unwrap().process.charged, 1);
    }

    #[test]
    fn client_only_budgets_have_no_shared_ceiling() {
        let limiter = AttemptLimiter::per_client("test", 2);
        for client in 0..1_000 {
            assert_eq!(fail(&limiter, spread(client)), Ok(()));
        }
        assert_eq!(fail(&limiter, spread(1)), Ok(()));
        assert_eq!(fail(&limiter, spread(1)), LIMITED);
    }

    #[test]
    fn scoped_budgets_bound_one_link_per_client_and_across_clients() {
        let limiter = AttemptLimiter::with_scope_limit(
            "test",
            RateLimit::new(8, 60).unwrap(),
            RateLimit::new(2, 3).unwrap(),
        )
        .with_reserve(Reserve::VERIFICATION);
        let first = key("192.0.2.1");
        let second = key("2001:db8:1:2::1");
        let neighbor = key("2001:db8:1:2::2");
        assert_eq!(fail_scoped(&limiter, first, 1), Ok(()));
        assert_eq!(fail_scoped(&limiter, first, 1), Ok(()));
        // The client exhausted its budget for link 1, but not for link 2.
        assert_eq!(fail_scoped(&limiter, first, 1), LIMITED);
        assert_eq!(fail_scoped(&limiter, first, 2), Ok(()));
        // A second client fills the link's ceiling.
        assert_eq!(fail_scoped(&limiter, second, 1), Ok(()));
        // A client that failed on the link is refused; a fresh one still gets its reserve.
        assert_eq!(fail_scoped(&limiter, second, 1), LIMITED);
        let fresh = key("198.51.100.7");
        let attempt = limiter.begin_scoped(fresh, 1).unwrap();
        attempt.release();
        assert_eq!(fail_scoped(&limiter, fresh, 2), Ok(()));
        // A /64 neighbor shares the client's budget for a link.
        assert_eq!(fail_scoped(&limiter, second, 3), Ok(()));
        assert_eq!(fail_scoped(&limiter, neighbor, 3), Ok(()));
        assert_eq!(fail_scoped(&limiter, second, 3), LIMITED);
        // Refused and released attempts count toward no shared ceiling.
        let window = limiter.window.lock().unwrap();
        assert_eq!(window.process.charged, 7);
        assert_eq!(window.scopes[&1].charged, 3);
        assert_eq!(window.scopes[&1].reserved, 0);
        assert_eq!(window.scopes[&2].charged, 2);
        assert_eq!(window.scopes[&3].charged, 2);
        assert_eq!(window.clients[&fresh].attempts, 2);
    }

    #[test]
    fn eight_clients_cannot_lock_every_protected_link() {
        let limiter = AttemptLimiter::with_scope_limit(
            "test",
            RateLimit::PASSWORD_DEFAULT,
            RateLimit::PASSWORD_LINK_DEFAULT,
        )
        .with_reserve(Reserve::VERIFICATION);
        for client in 0..8 {
            for link in 0..8 {
                let _ = fail_scoped(&limiter, spread(client), link);
            }
        }
        assert_eq!(limiter.window.lock().unwrap().process.charged, 60);
        for link in 0..8 {
            let visitor = key(&format!("203.0.{link}.9"));
            let attempt = limiter.begin_scoped(visitor, link).unwrap();
            attempt.release();
        }

        // Six clients with five failures each fill one link's ceiling of 30.
        let limiter = AttemptLimiter::with_scope_limit(
            "test",
            RateLimit::PASSWORD_DEFAULT,
            RateLimit::PASSWORD_LINK_DEFAULT,
        )
        .with_reserve(Reserve::VERIFICATION);
        for client in 0..6 {
            for _ in 0..5 {
                assert_eq!(fail_scoped(&limiter, spread(client), 1), Ok(()));
            }
        }
        assert_eq!(fail_scoped(&limiter, spread(6), 1), Ok(()));
        assert_eq!(fail_scoped(&limiter, spread(6), 1), LIMITED);
        let attempt = limiter.begin_scoped(key("203.0.113.9"), 1).unwrap();
        attempt.release();
    }

    #[test]
    fn each_exhausted_budget_is_logged_once_per_window_without_the_client() {
        #[derive(Clone, Default)]
        struct Buffer(std::sync::Arc<Mutex<Vec<u8>>>);
        impl std::io::Write for Buffer {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(bytes);
                Ok(bytes.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let buffer = Buffer::default();
        let writer = buffer.clone();
        let subscriber = tracing_subscriber::fmt()
            .json()
            .with_writer(move || writer.clone())
            .finish();
        tracing::subscriber::with_default(subscriber, || {
            let limiter = AttemptLimiter::with_limit("sign_in", RateLimit::new(1, 2).unwrap());
            for _ in 0..3 {
                let _ = fail(&limiter, key("192.0.2.77"));
            }
            for client in 0..3 {
                let _ = fail(&limiter, spread(client));
            }
        });
        let output = String::from_utf8(buffer.0.lock().unwrap().clone()).unwrap();
        let events: Vec<serde_json::Value> = output
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        let budgets: Vec<&str> = events
            .iter()
            .map(|event| event["fields"]["budget"].as_str().unwrap())
            .collect();
        assert_eq!(budgets, ["client", "shared"]);
        assert!(
            events
                .iter()
                .all(|event| event["level"] == "WARN" && event["fields"]["limiter"] == "sign_in")
        );
        assert!(!output.contains("192.0.2") && !output.contains("10.0."));
    }

    #[test]
    fn known_clients_keep_a_reserve_that_their_network_cannot_drain() {
        let limiter = AttemptLimiter::with_limit("test", RateLimit::new(8, 60).unwrap())
            .with_reserve(Reserve::VERIFICATION);
        let owner = key("198.51.100.210");
        // The first success makes the client known; the answer says whether it already was.
        assert!(!limiter.begin(owner).unwrap().succeed());
        assert!(limiter.begin(owner).unwrap().succeed());
        assert!(limiter.is_known(owner, None));
        // Shared and unattributable keys never become known.
        assert!(!limiter.begin(ClientKey::Unattributable).unwrap().succeed());
        assert!(!limiter.is_known(ClientKey::Unattributable, None));
        for client in 0..8 {
            for _ in 0..8 {
                let _ = fail(&limiter, spread(client));
            }
        }
        // Neighbors use up the network's reserve for unknown clients.
        assert_eq!(fail(&limiter, key("198.51.100.1")), Ok(()));
        assert_eq!(fail(&limiter, key("198.51.100.2")), Ok(()));
        assert_eq!(fail(&limiter, key("198.51.100.3")), LIMITED);
        assert_eq!(succeed(&limiter, key("198.51.100.4")), LIMITED);
        // The known owner still gets its attempt, from the pool of known clients.
        assert_eq!(succeed(&limiter, owner), Ok(()));
        let window = limiter.window.lock().unwrap();
        assert_eq!(window.process.reserved, 2);
        assert_eq!(window.process.known_reserved, 0);
        drop(window);
        assert_eq!(fail(&limiter, owner), Ok(()));
        assert_eq!(fail(&limiter, owner), LIMITED);
        let window = limiter.window.lock().unwrap();
        assert_eq!(window.process.known_reserved, 1);
        drop(window);
        // Known clients of one network share at most eight attempts of that pool.
        let known: Vec<_> = (10..30)
            .map(|host| key(&format!("203.0.113.{host}")))
            .collect();
        let fresh = AttemptLimiter::with_limit("test", RateLimit::new(2, 20).unwrap())
            .with_reserve(Reserve::VERIFICATION);
        for client in &known {
            fresh.begin(*client).unwrap().succeed();
        }
        for client in 0..10 {
            for _ in 0..2 {
                let _ = fail(&fresh, spread(client));
            }
        }
        assert_eq!(fresh.window.lock().unwrap().process.charged, 20);
        let admitted = known
            .iter()
            .filter(|client| fail(&fresh, **client).is_ok())
            .count();
        // Eight from the pool of known clients for this network, then the two any network gets.
        assert_eq!(admitted, 8 + 2);
    }

    #[test]
    fn one_link_password_earns_no_known_reserve_for_other_links() {
        let limiter = AttemptLimiter::with_scope_limit(
            "test",
            RateLimit::PASSWORD_DEFAULT,
            RateLimit::PASSWORD_LINK_DEFAULT,
        )
        .with_reserve(Reserve::VERIFICATION);
        // Twenty addresses of one network know the shared password of link 1.
        let visitors: Vec<_> = (10..30)
            .map(|host| key(&format!("198.51.100.{host}")))
            .collect();
        for visitor in &visitors {
            limiter.begin_scoped(*visitor, 1).unwrap().succeed();
        }
        // Failures on links 10 to 17 fill the process ceiling.
        for client in 0..8 {
            for link in 10..18 {
                let _ = fail_scoped(&limiter, spread(client), link);
            }
        }
        assert_eq!(
            limiter.window.lock().unwrap().process.charged,
            RateLimit::PASSWORD_DEFAULT.global()
        );
        // Against link 2 they are unknown clients: two reserve attempts for their network.
        let admitted = visitors
            .iter()
            .filter(|visitor| fail_scoped(&limiter, **visitor, 2).is_ok())
            .count();
        assert_eq!(admitted, 2);
        let window = limiter.window.lock().unwrap();
        assert_eq!(window.process.known_reserved, 0);
        drop(window);
        // Against link 1, whose password they know, the pool of known clients still applies.
        let admitted = visitors
            .iter()
            .filter(|visitor| fail_scoped(&limiter, **visitor, 1).is_ok())
            .count();
        assert_eq!(admitted, 8);
        assert_eq!(limiter.window.lock().unwrap().process.known_reserved, 8);
    }

    #[test]
    fn known_clients_keep_their_own_key_when_the_map_is_full_and_the_list_is_bounded() {
        let limiter = AttemptLimiter::per_client("test", 2);
        let owner = key("198.51.100.210");
        limiter.begin(owner).unwrap().succeed();
        limiter.window.lock().unwrap().since -= WINDOW;
        for index in 0..MAX_TRACKED_CLIENTS as u32 {
            let _ = limiter.allow(ClientKey::address(IpAddr::V4(Ipv4Addr::from(index))));
        }
        assert_eq!(limiter.allow(key("198.51.100.1")), Ok(()));
        assert_eq!(limiter.allow(owner), Ok(()));
        let window = limiter.window.lock().unwrap();
        assert!(window.clients.contains_key(&owner));
        assert!(
            window
                .clients
                .contains_key(&ClientKey::Network("198.51.100.0".parse().unwrap()))
        );
        drop(window);
        // Only successes add known clients, and the list stays bounded.
        let crowded = AttemptLimiter::per_client("test", 2);
        for index in 0..(MAX_KNOWN_CLIENTS as u32 + 100) {
            crowded
                .begin(ClientKey::address(IpAddr::V4(Ipv4Addr::from(
                    0x0a00_0000 + index,
                ))))
                .unwrap()
                .succeed();
        }
        assert_eq!(crowded.known.lock().unwrap().len(), MAX_KNOWN_CLIENTS);
        assert!(crowded.is_known(
            ClientKey::address(IpAddr::V4(Ipv4Addr::from(
                0x0a00_0000 + MAX_KNOWN_CLIENTS as u32 + 99
            ))),
            None
        ));
        // A scoped success makes the client known for that scope only.
        let scoped = AttemptLimiter::with_scope_limit(
            "test",
            RateLimit::new(8, 60).unwrap(),
            RateLimit::new(5, 30).unwrap(),
        );
        assert!(!scoped.begin_scoped(owner, 7).unwrap().succeed());
        assert!(scoped.begin_scoped(owner, 7).unwrap().succeed());
        assert!(!scoped.is_known(owner, None));
        assert!(scoped.is_known(owner, Some(7)));
        assert!(!scoped.is_known(owner, Some(8)));
    }

    #[test]
    fn maps_stay_bounded() {
        let limiter = AttemptLimiter::with_scope_limit(
            "test",
            RateLimit::new(1, 50).unwrap(),
            RateLimit::new(1, 1).unwrap(),
        )
        .with_reserve(Reserve::VERIFICATION);
        for index in 0..500_i64 {
            let _ = fail_scoped(&limiter, spread(index as u32), index);
        }
        let window = limiter.window.lock().unwrap();
        assert_eq!(window.process.charged + window.process.reserved, 100);
        assert!(window.clients.len() <= 100);
        assert!(window.scopes.len() <= 100);
        assert!(window.scope_clients.len() <= 100);
        drop(window);
        // Successful attempts from many clients stop adding keys at the tracking bound and
        // then share the unattributable budget.
        let plain = AttemptLimiter::per_client("test", 1);
        for index in 0..MAX_TRACKED_CLIENTS as u32 {
            let _ = plain.allow(ClientKey::address(IpAddr::V4(Ipv4Addr::from(index))));
        }
        // Further clients share a budget per /24 network, so one flooding network does not
        // lock out clients elsewhere.
        assert_eq!(plain.allow(key("198.51.100.1")), Ok(()));
        assert_eq!(plain.allow(key("198.51.100.2")), LIMITED);
        assert_eq!(plain.allow(key("203.0.113.1")), Ok(()));
        // Clients already tracked keep their own budget.
        assert_eq!(
            plain.allow(ClientKey::address(IpAddr::V4(Ipv4Addr::from(7)))),
            LIMITED
        );
        for index in 0..(MAX_TRACKED_NETWORKS as u32 + 10) {
            let _ = plain.allow(ClientKey::address(IpAddr::V4(Ipv4Addr::from(
                0xc000_0000 + (index << 8),
            ))));
        }
        let window = plain.window.lock().unwrap();
        assert_eq!(
            window.clients.len(),
            MAX_TRACKED_CLIENTS + MAX_TRACKED_NETWORKS + 1
        );
        assert_eq!(window.clients[&ClientKey::Unattributable].attempts, 1);
        assert_eq!(
            window.clients[&ClientKey::Network("198.51.100.0".parse().unwrap())].attempts,
            1
        );
        drop(window);
        // Without a scope limit, scoped calls apply only the client and process budgets.
        let unscoped = AttemptLimiter::with_limit("test", RateLimit::new(1, 2).unwrap());
        assert_eq!(fail_scoped(&unscoped, key("192.0.2.9"), 7), Ok(()));
        assert!(unscoped.window.lock().unwrap().scopes.is_empty());
    }
}
