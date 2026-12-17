//! Chooses a link for each new connection and opens the connection on it.
//!
//! A connection stays on the link it was opened on for its whole life. Combining comes from
//! spreading many connections over the links, so one connection is never faster than one link.
//!
//! In Smart mode the router also measures, a second at a time, how fast each link carries
//! data each way and how many connections are busy on it, and whether each destination is
//! mostly sending or mostly receiving. A new connection to a destination in the middle of a
//! heavy transfer goes where a new connection should get the most: a phone hotspot that
//! downloads well but uploads slowly still takes its part of a download, but not of an upload.
//! Only transfers that stay heavy count as a measurement: loading a page says how big the page
//! was, not how fast the link is.

use crate::limiter::Limiter;
use crate::model::{LinkInfo, LinkStatus, Mode};
use socket2::{Domain, Protocol, SockAddr, Socket, Type};
use std::collections::{HashMap, VecDeque};
use std::io;
use std::net::{Ipv4Addr, SocketAddrV4};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::net::{TcpSocket, TcpStream};
use tokio::time::Instant;

/// One link as the router should use it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Route {
    pub info: LinkInfo,
    pub weight: u8,
    pub limit_mbps: u32,
}

#[derive(Clone, Copy, Debug)]
pub struct RouterOptions {
    /// How long one link gets to open a connection before the next is tried.
    pub connect_timeout: Duration,
    /// In Smart mode, how long after switching on only the first link is used, so programs
    /// that sign in at startup do so from one address.
    pub warmup: Duration,
    /// In Smart mode, how long a destination stays on the link it last used.
    pub affinity: Duration,
    pub max_remembered: usize,
}

impl Default for RouterOptions {
    fn default() -> Self {
        RouterOptions {
            connect_timeout: Duration::from_secs(4),
            warmup: Duration::from_secs(15),
            affinity: Duration::from_secs(600),
            max_remembered: 4096,
        }
    }
}

/// Told about the local port of every connection the router opens, before it is used, so a
/// packet engine can leave the router's own traffic alone.
pub trait PortWatcher: Send + Sync {
    fn opened(&self, port: u16);
    fn closed(&self, port: u16);
}

/// Smart mode keeps a destination on the link it used before only while fewer than this many
/// other connections to it are open. A download that opens several connections at once to one
/// server is spread over the links instead; a sign-in, which opens them one after another,
/// stays on one address.
const SPREAD_FROM: u32 = 2;

/// Which way bytes go.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Way {
    Down = 0,
    Up = 1,
}

/// A connection counts as busy on its link for a second in which it carried this much one way.
const BUSY_BYTES: u64 = 64 * 1024;
/// A destination is in a heavy transfer while its connections move this much a second one way.
const HEAVY_BYTES_PER_SEC: f32 = 256.0 * 1024.0;
/// A link's measured pace is forgotten after this long without a busy connection.
const FORGET: Duration = Duration::from_secs(60);
/// A transfer is sustained once it has been heavy for this many seconds in a row.
const SUSTAINED_WINDOWS: u32 = 2;
/// How long connections that joined heavy transfers are remembered on their link, so the next
/// ones allow for them before they show up in a measurement.
const JOINED: Duration = Duration::from_secs(3);
/// How many connections at a time are put on a link to find out how fast it is.
const TRIAL: u32 = 2;
/// Measurements over a longer gap than this say nothing about a link's pace.
const LONGEST_WINDOW: f32 = 2.5;
/// Paces within this factor of each other count as the same, so the usual choice decides.
const PACE_STEP: f32 = 1.5;

/// The traffic to one destination: how many connections are open to it and which way its
/// bytes have been going.
#[derive(Default)]
struct Flow {
    open: AtomicU32,
    moved: [AtomicU64; 2],
    /// Whether a transfer has stayed heavy each way, so it says something about its links.
    sustained: [AtomicBool; 2],
    window: Mutex<FlowWindow>,
}

struct FlowWindow {
    at: Instant,
    from: [u64; 2],
    /// Bytes a second each way over the last full window.
    rate: [f32; 2],
    /// How many windows in a row were heavy each way.
    run: [u32; 2],
    /// When a sustained transfer was last seen.
    sustained_at: Option<Instant>,
}

impl Default for FlowWindow {
    fn default() -> Self {
        FlowWindow { at: Instant::now(), from: [0; 2], rate: [0.0; 2], run: [0; 2], sustained_at: None }
    }
}

impl Flow {
    fn roll(&self, window: &mut FlowWindow, now: Instant) {
        let secs = now.duration_since(window.at).as_secs_f32();
        if secs < 1.0 {
            return;
        }
        for way in 0..2 {
            let total = self.moved[way].load(Ordering::Relaxed);
            window.rate[way] = total.saturating_sub(window.from[way]) as f32 / secs;
            window.from[way] = total;
            let heavy = window.rate[way] >= HEAVY_BYTES_PER_SEC && secs <= LONGEST_WINDOW;
            window.run[way] = if heavy { window.run[way] + 1 } else { 0 };
            let sustained = window.run[way] >= SUSTAINED_WINDOWS;
            self.sustained[way].store(sustained, Ordering::Relaxed);
            if sustained {
                window.sustained_at = Some(now);
            }
        }
        window.at = now;
    }

    /// Whether this destination carried a sustained transfer within the last `period`: a
    /// download or speed test server, rather than somewhere to sign in.
    fn carries_transfers(&self, now: Instant, period: Duration) -> bool {
        self.window.lock().unwrap().sustained_at.is_some_and(|at| now.duration_since(at) < period)
    }

    /// Which way a heavy transfer to this destination is going, if one is.
    fn heavy(&self, now: Instant) -> Option<Way> {
        let mut window = self.window.lock().unwrap();
        self.roll(&mut window, now);
        let secs = now.duration_since(window.at).as_secs_f32();
        let rate = |way: usize| {
            let current = self.moved[way].load(Ordering::Relaxed).saturating_sub(window.from[way]) as f32 / secs.max(0.25);
            window.rate[way].max(current)
        };
        let (down, up) = (rate(Way::Down as usize), rate(Way::Up as usize));
        match down.max(up) {
            most if most < HEAVY_BYTES_PER_SEC => None,
            _ if up > down => Some(Way::Up),
            _ => Some(Way::Down),
        }
    }
}

/// Traffic to each destination with connections open, or that carried some lately.
type Flows = Arc<Mutex<HashMap<SocketAddrV4, Arc<Flow>>>>;
/// Past this many destinations, ones with nothing open and no recent traffic are dropped.
const MOST_FLOWS: usize = 512;

/// One connection's place in [Flows]; dropping it gives the place up.
struct OpenGuard {
    flow: Arc<Flow>,
}

impl OpenGuard {
    /// Counts one more connection to destination and says how many were already open.
    fn new(flows: &Flows, destination: SocketAddrV4) -> (OpenGuard, u32) {
        let mut map = flows.lock().unwrap();
        if map.len() >= MOST_FLOWS && !map.contains_key(&destination) {
            let now = Instant::now();
            map.retain(|_, flow| {
                flow.open.load(Ordering::Relaxed) > 0 || flow.window.lock().unwrap().at + Duration::from_secs(30) > now
            });
        }
        let flow = map.entry(destination).or_default().clone();
        let before = flow.open.fetch_add(1, Ordering::Relaxed);
        (OpenGuard { flow }, before)
    }
}

impl Drop for OpenGuard {
    fn drop(&mut self) {
        self.flow.open.fetch_sub(1, Ordering::Relaxed);
    }
}

/// How a link has been carrying traffic one way.
#[derive(Clone, Copy, Debug, Default)]
struct Pace {
    /// Mbps the link carried this way, smoothed over the seconds it had busy connections.
    mbps: f32,
    /// Connections busy this way in the last second.
    busy: u32,
    /// When it last had a busy connection this way.
    seen: Option<Instant>,
}

struct Meter {
    at: Instant,
    from: [u64; 2],
    pace: [Pace; 2],
}

pub struct Router {
    open: Flows,
    options: RouterOptions,
    watcher: Option<Arc<dyn PortWatcher>>,
    state: Mutex<State>,
    turn: AtomicU64,
    #[cfg(test)]
    remembered_scans: AtomicU64,
}

struct State {
    mode: Mode,
    /// Links in use, in priority order.
    active: Vec<Arc<Link>>,
    /// Every link seen since the router was made, so totals survive a link going away.
    known: HashMap<String, Arc<Link>>,
    remembered: HashMap<SocketAddrV4, (Arc<Link>, Instant)>,
    started: Instant,
}

struct Link {
    id: String,
    route: Mutex<Route>,
    limiter: Limiter,
    accepting: Mutex<bool>,
    active: AtomicU32,
    total: AtomicU64,
    failures: AtomicU32,
    resting_until: Mutex<Option<Instant>>,
    latency_ms: Mutex<Option<f32>>,
    downloaded: AtomicU64,
    uploaded: AtomicU64,
    /// Bytes each way since the link was first used; never reset, for measuring its pace.
    moved: [AtomicU64; 2],
    /// Counts the link's one-second windows, so each connection knows when a new one starts.
    window: AtomicU64,
    /// Connections that became busy each way in the current window.
    busy_now: [AtomicU32; 2],
    meter: Mutex<Meter>,
    /// When connections lately joined heavy transfers on this link, oldest first.
    joined: Mutex<VecDeque<Instant>>,
}

impl Link {
    fn new(route: Route) -> Self {
        Link {
            id: route.info.id.clone(),
            limiter: Limiter::new(route.limit_mbps),
            route: Mutex::new(route),
            accepting: Mutex::new(true),
            active: AtomicU32::new(0),
            total: AtomicU64::new(0),
            failures: AtomicU32::new(0),
            resting_until: Mutex::new(None),
            latency_ms: Mutex::new(None),
            downloaded: AtomicU64::new(0),
            uploaded: AtomicU64::new(0),
            moved: Default::default(),
            window: AtomicU64::new(0),
            busy_now: Default::default(),
            meter: Mutex::new(Meter { at: Instant::now(), from: [0; 2], pace: [Pace::default(); 2] }),
            joined: Mutex::default(),
        }
    }

    /// Closes the current one-second window once a second has passed: notes how fast the link
    /// carried each way and how many connections were busy.
    fn roll(&self, meter: &mut Meter, now: Instant) {
        let secs = now.duration_since(meter.at).as_secs_f32();
        if secs < 1.0 {
            return;
        }
        for way in 0..2 {
            let total = self.moved[way].load(Ordering::Relaxed);
            let bytes = total.saturating_sub(meter.from[way]);
            meter.from[way] = total;
            let busy = self.busy_now[way].swap(0, Ordering::Relaxed);
            let pace = &mut meter.pace[way];
            let fair = secs <= LONGEST_WINDOW;
            if busy > 0 && fair {
                let mbps = bytes as f32 * 8.0 / 1_000_000.0 / secs;
                pace.mbps = if pace.seen.is_some() { (pace.mbps + mbps) / 2.0 } else { mbps };
                pace.seen = Some(now);
            }
            pace.busy = if fair { busy } else { 0 };
            if pace.seen.is_some_and(|seen| now.duration_since(seen) > FORGET) {
                *pace = Pace::default();
            }
        }
        meter.at = now;
        self.window.fetch_add(1, Ordering::Relaxed);
    }

    /// How the link has been carrying traffic `way`, if it has been measured.
    fn pace(&self, way: Way, now: Instant) -> Option<Pace> {
        let mut meter = self.meter.lock().unwrap();
        self.roll(&mut meter, now);
        Some(meter.pace[way as usize]).filter(|pace| pace.seen.is_some())
    }

    /// Notes a connection joining a heavy transfer on this link.
    fn join(&self, now: Instant) {
        self.joined.lock().unwrap().push_back(now);
    }

    /// How many connections joined heavy transfers on this link in the last few seconds.
    fn joined(&self, now: Instant) -> u32 {
        let mut joined = self.joined.lock().unwrap();
        while joined.front().is_some_and(|at| now.duration_since(*at) >= JOINED) {
            joined.pop_front();
        }
        joined.len() as u32
    }

    fn route(&self) -> Route {
        self.route.lock().unwrap().clone()
    }

    fn weight(&self) -> u32 {
        u32::from(self.route.lock().unwrap().weight.max(1))
    }

    fn healthy(&self, now: Instant) -> bool {
        self.resting_until.lock().unwrap().is_none_or(|until| until <= now)
    }

    /// Counts a connection against the link unless it has just been switched off.
    fn reserve(&self) -> bool {
        let accepting = self.accepting.lock().unwrap();
        if *accepting {
            self.active.fetch_add(1, Ordering::Relaxed);
        }
        *accepting
    }

    fn release(&self) {
        self.active.fetch_sub(1, Ordering::Relaxed);
    }

    fn succeeded(&self, took: Duration) {
        self.failures.store(0, Ordering::Relaxed);
        *self.resting_until.lock().unwrap() = None;
        self.total.fetch_add(1, Ordering::Relaxed);
        let ms = took.as_secs_f32() * 1000.0;
        let mut latency = self.latency_ms.lock().unwrap();
        *latency = Some(latency.map_or(ms, |old| old * 0.75 + ms * 0.25));
    }

    /// Rests the link for 3 s, doubling with each failure in a row up to a minute.
    fn failed(&self) {
        let failures = self.failures.fetch_add(1, Ordering::Relaxed) + 1;
        let secs = (3u64 << (failures - 1).min(5)).min(60);
        *self.resting_until.lock().unwrap() = Some(Instant::now() + Duration::from_secs(secs));
    }

    /// Lower is better: how busy the link is for its share, how slowly it connects, and how
    /// often it has just failed.
    fn score(&self) -> f32 {
        let busy = self.active.load(Ordering::Relaxed) as f32 / self.weight() as f32;
        let latency = self.latency_ms.lock().unwrap().unwrap_or(60.0) / 250.0;
        busy + latency + self.failures.load(Ordering::Relaxed) as f32 * 2.0
    }

    fn status(&self, enabled: bool, now: Instant) -> LinkStatus {
        let route = self.route();
        LinkStatus {
            info: route.info,
            enabled,
            weight: route.weight,
            limit_mbps: route.limit_mbps,
            healthy: self.healthy(now),
            active_connections: self.active.load(Ordering::Relaxed),
            total_connections: self.total.load(Ordering::Relaxed),
            failures: self.failures.load(Ordering::Relaxed),
            latency_ms: *self.latency_ms.lock().unwrap(),
            downloaded: self.downloaded.load(Ordering::Relaxed),
            uploaded: self.uploaded.load(Ordering::Relaxed),
        }
    }
}

/// A connection's hold on its link. Dropping it frees the link's slot.
pub struct Lease {
    link: Arc<Link>,
    port: u16,
    watcher: Option<Arc<dyn PortWatcher>>,
    open: OpenGuard,
    /// The link window this connection last carried bytes in, each way.
    window: [AtomicU64; 2],
    /// Bytes it has carried each way in that window.
    in_window: [AtomicU64; 2],
}

impl Lease {
    pub fn link_id(&self) -> &str {
        &self.link.id
    }

    pub async fn throttle(&self, bytes: usize) {
        self.link.limiter.take(bytes).await;
    }

    pub fn downloaded(&self, bytes: usize) {
        self.link.downloaded.fetch_add(bytes as u64, Ordering::Relaxed);
        self.carried(Way::Down, bytes as u64);
    }

    pub fn uploaded(&self, bytes: usize) {
        self.link.uploaded.fetch_add(bytes as u64, Ordering::Relaxed);
        self.carried(Way::Up, bytes as u64);
    }

    /// Counts bytes towards the link's and the destination's pace. Cheap enough for every
    /// read: a few atomic adds, and the windows are closed by whoever finds them due.
    fn carried(&self, way: Way, bytes: u64) {
        let w = way as usize;
        self.link.moved[w].fetch_add(bytes, Ordering::Relaxed);
        self.open.flow.moved[w].fetch_add(bytes, Ordering::Relaxed);
        let window = self.link.window.load(Ordering::Relaxed);
        if self.window[w].swap(window, Ordering::Relaxed) != window {
            self.in_window[w].store(0, Ordering::Relaxed);
        }
        let before = self.in_window[w].fetch_add(bytes, Ordering::Relaxed);
        if before < BUSY_BYTES && before + bytes >= BUSY_BYTES && self.open.flow.sustained[w].load(Ordering::Relaxed) {
            self.link.busy_now[w].fetch_add(1, Ordering::Relaxed);
        }
        let now = Instant::now();
        if let Ok(mut meter) = self.link.meter.try_lock() {
            self.link.roll(&mut meter, now);
        }
        if let Ok(mut flow) = self.open.flow.window.try_lock() {
            self.open.flow.roll(&mut flow, now);
        }
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        self.link.release();
        if let Some(watcher) = &self.watcher {
            watcher.closed(self.port);
        }
    }
}

impl Router {
    pub fn new(options: RouterOptions, watcher: Option<Arc<dyn PortWatcher>>) -> Self {
        Router {
            open: Arc::new(Mutex::new(HashMap::new())),
            options,
            watcher,
            state: Mutex::new(State {
                mode: Mode::Smart,
                active: Vec::new(),
                known: HashMap::new(),
                remembered: HashMap::new(),
                started: Instant::now(),
            }),
            turn: AtomicU64::new(0),
            #[cfg(test)]
            remembered_scans: AtomicU64::new(0),
        }
    }

    /// Replaces the links in use. Connections already open stay where they are; a link left
    /// out takes no new ones.
    pub fn set_routes(&self, routes: Vec<Route>, mode: Mode) {
        let mut state = self.state.lock().unwrap();
        if state.mode == mode
            && state.active.len() == routes.len()
            && state.active.iter().zip(&routes).all(|(link, route)| *link.route.lock().unwrap() == *route)
        {
            return;
        }
        let mut active = Vec::with_capacity(routes.len());
        for route in routes {
            let link = match state.known.get(&route.info.id) {
                Some(link) => {
                    link.limiter.set_mbps(route.limit_mbps);
                    let mut current = link.route.lock().unwrap();
                    if current.info.address != route.info.address || current.info.if_index != route.info.if_index {
                        // The adapter came back with a new address: old failures say nothing.
                        link.failures.store(0, Ordering::Relaxed);
                        *link.resting_until.lock().unwrap() = None;
                    }
                    *current = route;
                    drop(current);
                    link.clone()
                }
                None => {
                    let link = Arc::new(Link::new(route));
                    state.known.insert(link.id.clone(), link.clone());
                    link
                }
            };
            *link.accepting.lock().unwrap() = true;
            active.push(link);
        }
        for link in state.known.values() {
            if !active.iter().any(|a| Arc::ptr_eq(a, link)) {
                *link.accepting.lock().unwrap() = false;
            }
        }
        let removed_any = state.active.iter().any(|old| !active.iter().any(|new| Arc::ptr_eq(old, new)));
        if removed_any {
            #[cfg(test)]
            self.remembered_scans.fetch_add(1, Ordering::Relaxed);
            state.remembered.retain(|_, (link, _)| active.iter().any(|a| Arc::ptr_eq(a, link)));
        }
        state.active = active;
        state.mode = mode;
    }

    /// Restarts the Smart-mode warm-up and zeroes the session's byte and connection totals.
    pub fn begin_session(&self) {
        let mut state = self.state.lock().unwrap();
        state.started = Instant::now();
        state.remembered.clear();
        let State { known, active, .. } = &mut *state;
        known.retain(|_, link| active.iter().any(|a| Arc::ptr_eq(a, link)) || link.active.load(Ordering::Relaxed) > 0);
        for link in known.values() {
            link.total.store(0, Ordering::Relaxed);
            link.downloaded.store(0, Ordering::Relaxed);
            link.uploaded.store(0, Ordering::Relaxed);
        }
    }

    pub fn has_routes(&self) -> bool {
        !self.state.lock().unwrap().active.is_empty()
    }

    pub fn active_connections(&self) -> u32 {
        self.state.lock().unwrap().known.values().map(|l| l.active.load(Ordering::Relaxed)).sum()
    }

    /// Links in use first, in priority order, then links that still carry old connections.
    pub fn statuses(&self) -> Vec<LinkStatus> {
        let state = self.state.lock().unwrap();
        let now = Instant::now();
        let mut out: Vec<LinkStatus> = state.active.iter().map(|l| l.status(true, now)).collect();
        let mut retired: Vec<&Arc<Link>> =
            state.known.values().filter(|l| !state.active.iter().any(|a| Arc::ptr_eq(a, l))).collect();
        retired.sort_by(|a, b| a.id.cmp(&b.id));
        out.extend(retired.into_iter().map(|l| l.status(false, now)));
        out
    }

    /// Opens a connection to `destination` on the best link, trying the others if it fails.
    pub async fn connect(&self, destination: SocketAddrV4) -> io::Result<(TcpStream, Lease)> {
        let (open, already) = OpenGuard::new(&self.open, destination);
        let now = Instant::now();
        let heavy = open.flow.heavy(now);
        let transfers = heavy.is_some() || open.flow.carries_transfers(now, self.options.affinity);
        let mut open = Some(open);
        let mut last = None;
        // Links can be replaced between choosing and reserving; choose once more if every
        // candidate had just been switched off.
        for _ in 0..2 {
            let mut reserved_any = false;
            for link in self.candidates(destination, already, heavy, transfers) {
                if !link.reserve() {
                    continue;
                }
                if transfers {
                    link.join(Instant::now());
                }
                reserved_any = true;
                let started = Instant::now();
                match self.dial(&link, destination).await {
                    Ok((stream, port)) => {
                        link.succeeded(started.elapsed());
                        self.remember(destination, &link);
                        let open = open.take().expect("taken only on success");
                        let lease = Lease {
                            link,
                            port,
                            watcher: self.watcher.clone(),
                            open,
                            window: [AtomicU64::new(u64::MAX), AtomicU64::new(u64::MAX)],
                            in_window: Default::default(),
                        };
                        return Ok((stream, lease));
                    }
                    Err(error) => {
                        link.release();
                        if link_is_at_fault(&error) {
                            link.failed();
                            self.forget(destination, &link);
                        }
                        last = Some(error);
                    }
                }
            }
            if reserved_any {
                break;
            }
        }
        Err(last.unwrap_or_else(|| io::Error::new(io::ErrorKind::NotConnected, "no connection is available")))
    }

    async fn dial(&self, link: &Link, destination: SocketAddrV4) -> io::Result<(TcpStream, u16)> {
        let route = link.route();
        let socket = Socket::new(Domain::IPV4, Type::STREAM, Some(Protocol::TCP))?;
        socket.set_tcp_nodelay(true)?;
        bind_to_adapter(&socket, route.info.if_index)?;
        socket.bind(&SockAddr::from(SocketAddrV4::new(route.info.address, 0)))?;
        let port = socket.local_addr()?.as_socket().map_or(0, |a| a.port());
        socket.set_nonblocking(true)?;
        if let Some(watcher) = &self.watcher {
            watcher.opened(port);
        }
        let socket = TcpSocket::from_std_stream(socket.into());
        let connected = tokio::time::timeout(self.options.connect_timeout, socket.connect(destination.into())).await;
        let result = match connected {
            Ok(Ok(stream)) => return Ok((stream, port)),
            Ok(Err(error)) => error,
            Err(_) => io::Error::new(io::ErrorKind::TimedOut, "the connection timed out"),
        };
        if let Some(watcher) = &self.watcher {
            watcher.closed(port);
        }
        Err(result)
    }

    /// The links to try, best first. `already` is how many connections to `destination` are
    /// open or opening besides this one, `heavy` which way a heavy transfer to it is going, and
    /// `transfers` whether it carries heavy transfers at all, now or lately.
    fn candidates(&self, destination: SocketAddrV4, already: u32, heavy: Option<Way>, transfers: bool) -> Vec<Arc<Link>> {
        let mut state = self.state.lock().unwrap();
        let now = Instant::now();
        let (mut pool, mut resting): (Vec<_>, Vec<_>) = state.active.iter().cloned().partition(|l| l.healthy(now));
        if pool.is_empty() {
            // Everything is resting: try anyway, soonest back first, in case the rest was unlucky.
            resting.sort_by_key(|l| *l.resting_until.lock().unwrap());
            return resting;
        }
        let turn = self.turn.fetch_add(1, Ordering::Relaxed) as usize;
        match state.mode {
            Mode::Backup => {}
            Mode::Balanced => {
                let shares: Vec<usize> =
                    pool.iter().enumerate().flat_map(|(i, l)| std::iter::repeat_n(i, l.weight() as usize)).collect();
                let first = shares[turn % shares.len()];
                pool.rotate_left(first);
            }
            Mode::Smart => {
                // While warming up, connections opened one after another (a sign-in) stay on
                // the first link, but a download that opens several at once to one server is
                // spread straight away. A download moved over just after switching on is one,
                // and so is anything joining a heavy transfer.
                let warming = now.duration_since(state.started) < self.options.warmup;
                if heavy.is_some() || transfers {
                    let start = turn % pool.len();
                    pool.rotate_left(start);
                    pool.sort_by(|a, b| a.score().total_cmp(&b.score()));
                    // A heavy transfer isn't a sign-in, so it isn't kept on its link. Links that
                    // took fewer of the latest connections come first, which shares out a burst
                    // of them, to one server or several, before any has carried much.
                    let share = |link: &Link| link.joined(now) as f32 / link.weight() as f32;
                    pool.sort_by(|a, b| share(a).total_cmp(&share(b)));
                    if let Some(way) = heavy {
                        pool = by_expected_pace(pool, way, now);
                    }
                } else if !warming || already >= SPREAD_FROM {
                    let start = turn % pool.len();
                    pool.rotate_left(start);
                    pool.sort_by(|a, b| a.score().total_cmp(&b.score()));
                    match state.remembered.get(&destination) {
                        Some((link, until)) if *until > now && already < SPREAD_FROM => {
                            if let Some(at) = pool.iter().position(|l| Arc::ptr_eq(l, link)) {
                                let link = pool.remove(at);
                                pool.insert(0, link);
                            }
                        }
                        Some((_, until)) if *until <= now => {
                            state.remembered.remove(&destination);
                        }
                        Some(_) => {}
                        None => {}
                    }
                }
            }
        }
        pool.extend(resting);
        pool
    }

    fn remember(&self, destination: SocketAddrV4, link: &Arc<Link>) {
        let mut state = self.state.lock().unwrap();
        if state.mode != Mode::Smart || state.active.len() < 2 {
            return;
        }
        let now = Instant::now();
        if state.remembered.len() >= self.options.max_remembered {
            state.remembered.retain(|_, (_, until)| *until > now);
            if state.remembered.len() >= self.options.max_remembered
                && let Some(oldest) = state.remembered.iter().min_by_key(|(_, (_, until))| *until).map(|(k, _)| *k) {
                    state.remembered.remove(&oldest);
                }
        }
        state.remembered.insert(destination, (link.clone(), now + self.options.affinity));
    }

    fn forget(&self, destination: SocketAddrV4, link: &Arc<Link>) {
        let mut state = self.state.lock().unwrap();
        if state.remembered.get(&destination).is_some_and(|(l, _)| Arc::ptr_eq(l, link)) {
            state.remembered.remove(&destination);
        }
    }
}

/// Orders links by about how many Mbps one more connection would get going `way`: what a link
/// carries shared among its busy connections, the ones that just joined, and the new one.
/// Links that come out about the same keep their order.
fn by_expected_pace(pool: Vec<Arc<Link>>, way: Way, now: Instant) -> Vec<Arc<Link>> {
    let paces: Vec<Option<Pace>> = pool.iter().map(|link| link.pace(way, now)).collect();
    let known: Vec<f32> = paces.iter().flatten().map(|pace| pace.mbps).collect();
    let typical = known.iter().sum::<f32>() / known.len().max(1) as f32;
    let mut ranked: Vec<(i32, Arc<Link>)> = pool
        .into_iter()
        .zip(paces)
        .map(|(link, pace)| {
            let joined = link.joined(now);
            let mbps = match pace {
                // Not measured that way yet: a few connections are tried on it first, and any
                // more wait for what those show, taking it for a typical link until then.
                None if joined < TRIAL => f32::INFINITY,
                None => typical / (joined + 1) as f32,
                // One connection may have had no use for more than it got, so it doesn't show
                // what the link can do; one more is tried beside it.
                Some(pace) if pace.busy + joined < TRIAL => f32::INFINITY,
                Some(pace) => pace.mbps / (pace.busy + joined + 1) as f32,
            };
            let rank = if mbps.is_finite() { -(mbps.max(0.01).ln() / PACE_STEP.ln()).floor() as i32 } else { i32::MIN };
            (rank, link)
        })
        .collect();
    ranked.sort_by_key(|(rank, _)| *rank);
    ranked.into_iter().map(|(_, link)| link).collect()
}

/// Whether a failed connection says the link is bad, as opposed to the destination refusing.
fn link_is_at_fault(error: &io::Error) -> bool {
    use io::ErrorKind::*;
    matches!(
        error.kind(),
        TimedOut | NetworkDown | NetworkUnreachable | HostUnreachable | AddrNotAvailable | AddrInUse | NotConnected
    )
}

/// Ties the socket to one adapter, so two adapters that were handed the same private
/// address range (two tethered phones) still send through the right one.
#[cfg(windows)]
fn bind_to_adapter(socket: &Socket, if_index: u32) -> io::Result<()> {
    use std::os::windows::io::AsRawSocket;
    use windows_sys::Win32::Networking::WinSock::{IP_UNICAST_IF, IPPROTO_IP, SOCKET_ERROR, setsockopt};
    if if_index == 0 {
        return Ok(());
    }
    // Windows takes the interface index in network byte order for IPv4.
    let value = if_index.to_be();
    let result = unsafe {
        setsockopt(
            socket.as_raw_socket() as usize,
            IPPROTO_IP,
            IP_UNICAST_IF,
            (&raw const value).cast(),
            size_of::<u32>() as i32,
        )
    };
    if result == SOCKET_ERROR { Err(io::Error::last_os_error()) } else { Ok(()) }
}

#[cfg(not(windows))]
fn bind_to_adapter(_: &Socket, _: u32) -> io::Result<()> {
    Ok(())
}

/// Whether DualLink should leave a destination alone: this PC, the local network, and
/// addresses that are not on the internet.
pub fn is_local(address: Ipv4Addr) -> bool {
    let o = address.octets();
    address.is_loopback()
        || address.is_private()
        || address.is_link_local()
        || address.is_multicast()
        || address.is_broadcast()
        || address.is_unspecified()
        || (o[0] == 100 && (o[1] & 0xC0) == 64) // carrier-grade NAT, 100.64.0.0/10
        || o[0] >= 240
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::LinkKind;
    use std::net::SocketAddr;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    fn route(id: &str, address: [u8; 4], weight: u8) -> Route {
        Route {
            info: LinkInfo {
                id: id.into(),
                name: id.into(),
                description: String::new(),
                kind: LinkKind::Ethernet,
                if_index: 0,
                address: address.into(),
                gateway: Ipv4Addr::LOCALHOST,
            },
            weight,
            limit_mbps: 0,
        }
    }

    fn options() -> RouterOptions {
        RouterOptions { warmup: Duration::ZERO, connect_timeout: Duration::from_secs(2), ..Default::default() }
    }

    /// A server that tells each client which address it connected from.
    async fn echo_source() -> SocketAddrV4 {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let SocketAddr::V4(address) = listener.local_addr().unwrap() else { unreachable!() };
        tokio::spawn(async move {
            while let Ok((mut stream, peer)) = listener.accept().await {
                tokio::spawn(async move {
                    let _ = stream.write_all(peer.ip().to_string().as_bytes()).await;
                });
            }
        });
        address
    }

    async fn source_of(router: &Router, server: SocketAddrV4) -> String {
        let (mut stream, _lease) = router.connect(server).await.unwrap();
        let mut seen = String::new();
        stream.read_to_string(&mut seen).await.unwrap();
        seen
    }

    #[tokio::test]
    async fn balanced_follows_each_links_share() {
        let server = echo_source().await;
        let router = Router::new(options(), None);
        router.set_routes(vec![route("a", [127, 0, 0, 1], 3), route("b", [127, 0, 0, 2], 1)], Mode::Balanced);
        let mut counts = HashMap::new();
        for _ in 0..40 {
            *counts.entry(source_of(&router, server).await).or_insert(0) += 1;
        }
        assert_eq!(counts["127.0.0.1"], 30);
        assert_eq!(counts["127.0.0.2"], 10);
        let statuses = router.statuses();
        assert_eq!(statuses[0].total_connections, 30);
        assert_eq!(router.active_connections(), 0, "every lease was dropped");
    }

    #[tokio::test]
    async fn a_dead_link_is_skipped_and_rested() {
        let server = echo_source().await;
        let router = Router::new(options(), None);
        // 192.0.2.1 is a documentation address no adapter here owns, so binding to it fails.
        router.set_routes(vec![route("dead", [192, 0, 2, 1], 1), route("live", [127, 0, 0, 2], 1)], Mode::Backup);
        for _ in 0..3 {
            assert_eq!(source_of(&router, server).await, "127.0.0.2");
        }
        let statuses = router.statuses();
        assert!(!statuses[0].healthy && statuses[0].failures == 1, "rested after one failure, then skipped");
        assert_eq!(statuses[1].total_connections, 3);
    }

    #[tokio::test]
    async fn backup_keeps_to_the_first_link() {
        let server = echo_source().await;
        let router = Router::new(options(), None);
        router.set_routes(vec![route("a", [127, 0, 0, 2], 1), route("b", [127, 0, 0, 1], 1)], Mode::Backup);
        for _ in 0..5 {
            assert_eq!(source_of(&router, server).await, "127.0.0.2");
        }
    }

    #[tokio::test]
    async fn smart_keeps_a_destination_on_its_link_and_spreads_others() {
        let first = echo_source().await;
        let router = Router::new(options(), None);
        router.set_routes(
            vec![route("a", [127, 0, 0, 1], 1), route("b", [127, 0, 0, 2], 1), route("c", [127, 0, 0, 3], 1)],
            Mode::Smart,
        );
        let chosen = source_of(&router, first).await;
        for _ in 0..6 {
            assert_eq!(source_of(&router, first).await, chosen, "a destination stays on one link");
        }
        // Held connections make links busy, so new destinations go to the idle ones.
        let mut held = Vec::new();
        let mut used = std::collections::HashSet::new();
        for _ in 0..3 {
            let server = echo_source().await;
            let (mut stream, lease) = router.connect(server).await.unwrap();
            let mut seen = String::new();
            stream.read_to_string(&mut seen).await.unwrap();
            used.insert(seen);
            held.push(lease);
        }
        assert_eq!(used.len(), 3, "three held connections land on three links: {used:?}");
    }

    #[tokio::test]
    async fn smart_spreads_a_download_that_opens_many_connections_to_one_server() {
        let server = echo_source().await;
        let router = Router::new(options(), None);
        router.set_routes(vec![route("a", [127, 0, 0, 1], 1), route("b", [127, 0, 0, 2], 1)], Mode::Smart);
        let mut held = Vec::new();
        for _ in 0..6 {
            held.push(router.connect(server).await.unwrap());
        }
        let statuses = router.statuses();
        assert!(statuses.iter().all(|s| s.active_connections >= 2), "both links carry the download: {statuses:?}");
        drop(held);
        // With the download finished, the next connection goes back to the remembered link.
        let first = source_of(&router, server).await;
        for _ in 0..3 {
            assert_eq!(source_of(&router, server).await, first);
        }
        assert!(router.open.lock().unwrap().values().all(|f| f.open.load(Ordering::Relaxed) == 0), "every count was given back");
    }

    #[tokio::test]
    async fn smart_warms_up_on_the_first_link() {
        let router = Router::new(RouterOptions { warmup: Duration::from_secs(60), ..options() }, None);
        router.set_routes(vec![route("a", [127, 0, 0, 2], 1), route("b", [127, 0, 0, 1], 1)], Mode::Smart);
        router.begin_session();
        for _ in 0..4 {
            let server = echo_source().await;
            assert_eq!(source_of(&router, server).await, "127.0.0.2");
        }
    }

    #[tokio::test]
    async fn smart_spreads_a_parallel_download_even_while_warming_up() {
        let server = echo_source().await;
        let router = Router::new(RouterOptions { warmup: Duration::from_secs(60), ..options() }, None);
        router.set_routes(vec![route("a", [127, 0, 0, 1], 1), route("b", [127, 0, 0, 2], 1)], Mode::Smart);
        router.begin_session();
        let mut held = Vec::new();
        for _ in 0..6 {
            held.push(router.connect(server).await.unwrap());
        }
        let statuses = router.statuses();
        assert!(statuses.iter().all(|s| s.active_connections >= 2), "both links carry the download: {statuses:?}");
    }

    #[tokio::test]
    async fn a_removed_link_takes_nothing_new_but_keeps_its_totals() {
        let server = echo_source().await;
        let router = Router::new(options(), None);
        router.set_routes(vec![route("a", [127, 0, 0, 1], 1), route("b", [127, 0, 0, 2], 1)], Mode::Balanced);
        let (_stream, lease) = router.connect(server).await.unwrap();
        let kept = lease.link_id().to_string();
        let other = if kept == "a" { route("b", [127, 0, 0, 2], 1) } else { route("a", [127, 0, 0, 1], 1) };
        let other_address = other.info.address.to_string();
        router.set_routes(vec![other], Mode::Balanced);
        for _ in 0..4 {
            assert_eq!(source_of(&router, server).await, other_address);
        }
        let retired = router.statuses().into_iter().find(|s| s.info.id == kept).unwrap();
        assert!(!retired.enabled);
        assert_eq!((retired.active_connections, retired.total_connections), (1, 1));
        drop(lease);
        assert_eq!(router.active_connections(), 0);
    }

    #[tokio::test]
    async fn the_watcher_hears_each_port_before_it_connects_and_after_it_closes() {
        #[derive(Default)]
        struct Seen(Mutex<Vec<(u16, bool)>>);
        impl PortWatcher for Seen {
            fn opened(&self, port: u16) {
                self.0.lock().unwrap().push((port, true));
            }
            fn closed(&self, port: u16) {
                self.0.lock().unwrap().push((port, false));
            }
        }
        let server = echo_source().await;
        let seen = Arc::new(Seen::default());
        let router = Router::new(options(), Some(seen.clone()));
        router.set_routes(vec![route("a", [127, 0, 0, 1], 1)], Mode::Balanced);
        let (stream, lease) = router.connect(server).await.unwrap();
        let port = stream.local_addr().unwrap().port();
        assert_eq!(*seen.0.lock().unwrap(), [(port, true)]);
        drop(lease);
        assert_eq!(*seen.0.lock().unwrap(), [(port, true), (port, false)]);
    }

    /// Makes `link` look as if, over the last second, it carried `(Mbps, busy connections)`
    /// down and up.
    fn measured(link: &Link, down: (f32, u32), up: (f32, u32), now: Instant) {
        let mut meter = link.meter.lock().unwrap();
        meter.at = now - Duration::from_secs(1);
        for (way, (mbps, busy)) in [down, up].into_iter().enumerate() {
            link.moved[way].fetch_add((mbps * 1_000_000.0 / 8.0) as u64, Ordering::Relaxed);
            link.busy_now[way].store(busy, Ordering::Relaxed);
        }
        link.roll(&mut meter, now);
    }

    #[tokio::test]
    async fn a_heavy_upload_goes_where_a_new_connection_gets_the_most() {
        let router = Router::new(options(), None);
        router.set_routes(vec![route("hotspot", [127, 0, 0, 1], 1), route("wired", [127, 0, 0, 2], 1)], Mode::Smart);
        let (hotspot, wired) = {
            let state = router.state.lock().unwrap();
            (state.active[0].clone(), state.active[1].clone())
        };
        let server = SocketAddrV4::new(Ipv4Addr::new(93, 184, 216, 34), 8080);
        let now = Instant::now();
        // The hotspot downloads well but uploads slowly; the wired link hasn't uploaded yet.
        measured(&hotspot, (170.0, 10), (10.0, 4), now);
        measured(&wired, (210.0, 12), (0.0, 0), now);
        let first = |heavy| router.candidates(server, 3, heavy, true)[0].id.clone();
        assert_eq!(first(Some(Way::Up)), "wired", "a link not yet measured uploading is tried");
        measured(&wired, (210.0, 12), (45.0, 2), now);
        for _ in 0..4 {
            assert_eq!(first(Some(Way::Up)), "wired", "15 Mbps a connection beats 2");
        }
        // Downloads still use both: about 15 Mbps a connection on each is the same pace.
        let firsts: std::collections::HashSet<_> = (0..4).map(|_| first(Some(Way::Down))).collect();
        assert_eq!(firsts.len(), 2, "{firsts:?}");
    }

    /// Two links and a server that accepts connections and keeps them open.
    async fn two_links() -> (Router, Arc<Link>, Arc<Link>, SocketAddrV4) {
        let router = Router::new(options(), None);
        router.set_routes(vec![route("a", [127, 0, 0, 1], 1), route("b", [127, 0, 0, 2], 1)], Mode::Smart);
        let (a, b) = {
            let state = router.state.lock().unwrap();
            (state.active[0].clone(), state.active[1].clone())
        };
        (router, a, b, echo_source().await)
    }

    /// Makes `flow` look as if it has been downloading at 25 MB/s for `seconds`, up to now.
    fn transferring(flow: &Flow, seconds: u64) {
        let now = Instant::now();
        flow.window.lock().unwrap().at = now - Duration::from_secs(seconds);
        for second in (0..seconds).rev() {
            flow.moved[Way::Down as usize].fetch_add(25_000_000, Ordering::Relaxed);
            flow.roll(&mut flow.window.lock().unwrap(), now - Duration::from_secs(second));
        }
    }

    #[tokio::test]
    async fn loading_a_page_does_not_measure_a_link() {
        let (router, ..) = two_links().await;
        let server = echo_source().await;
        let (_stream, lease) = router.connect(server).await.unwrap();
        lease.downloaded(300_000);
        assert_eq!(lease.link.busy_now[Way::Down as usize].load(Ordering::Relaxed), 0, "a page says nothing about the link");
        transferring(&lease.open.flow, 2);
        lease.link.window.fetch_add(1, Ordering::Relaxed);
        lease.downloaded(300_000);
        assert_eq!(lease.link.busy_now[Way::Down as usize].load(Ordering::Relaxed), 1, "a sustained transfer does");
    }

    #[tokio::test]
    async fn a_burst_joining_a_transfer_uses_both_links() {
        for other_link in [None, Some((1.0, 1)), Some((110.0, 2))] {
            let (router, a, b, server) = two_links().await;
            // Two connections fill one link; the other is unmeasured, has carried a trickle,
            // or has shown it is fast.
            let flow = router.open.lock().unwrap().entry(server).or_default().clone();
            transferring(&flow, 3);
            let now = Instant::now();
            measured(&a, (200.0, 2), (0.0, 0), now);
            if let Some(down) = other_link {
                measured(&b, down, (0.0, 0), now);
            }
            let mut held = Vec::new();
            for _ in 0..6 {
                held.push(router.connect(server).await.unwrap());
            }
            let on = |id: &str| held.iter().filter(|(_, lease)| lease.link_id() == id).count();
            let least = if other_link == Some((1.0, 1)) { 1 } else { 2 };
            assert!(on("a") >= 1 && on("b") >= least, "{other_link:?}: {} and {}", on("a"), on("b"));
        }
    }

    #[tokio::test]
    async fn servers_that_carried_transfers_share_the_links_and_others_keep_theirs() {
        let router = Router::new(options(), None);
        router.set_routes(vec![route("a", [127, 0, 0, 1], 1), route("b", [127, 0, 0, 2], 1)], Mode::Smart);
        let a = router.state.lock().unwrap().active[0].clone();
        let mut servers = Vec::new();
        for _ in 0..4 {
            let server = echo_source().await;
            router.remember(server, &a);
            servers.push(server);
        }
        for server in &servers {
            assert_eq!(source_of(&router, *server).await, "127.0.0.1", "somewhere to sign in stays on its link");
        }
        for server in &servers {
            transferring(&router.open.lock().unwrap()[server].clone(), 3);
            // The transfer is over, but lately enough to know what the server is for.
            router.open.lock().unwrap()[server].window.lock().unwrap().rate = [0.0; 2];
        }
        let mut held = Vec::new();
        for server in &servers {
            held.push(router.connect(*server).await.unwrap());
        }
        let on_a = held.iter().filter(|(_, lease)| lease.link_id() == "a").count();
        assert_eq!(on_a, 2, "one connection to each of four servers is shared out evenly");
    }

    #[tokio::test]
    async fn a_destination_is_heavy_only_while_it_moves_a_lot() {
        let flow = Flow::default();
        let start = flow.window.lock().unwrap().at;
        assert_eq!(flow.heavy(start), None);
        flow.moved[Way::Up as usize].fetch_add(4_000_000, Ordering::Relaxed);
        flow.moved[Way::Down as usize].fetch_add(40_000, Ordering::Relaxed);
        assert_eq!(flow.heavy(start + Duration::from_secs(1)), Some(Way::Up));
        assert_eq!(flow.heavy(start + Duration::from_secs(3)), None, "quiet since");
    }

    #[tokio::test]
    async fn a_busy_connection_is_counted_once_a_window() {
        let server = echo_source().await;
        let router = Router::new(options(), None);
        router.set_routes(vec![route("a", [127, 0, 0, 1], 1)], Mode::Smart);
        let (_stream, lease) = router.connect(server).await.unwrap();
        transferring(&lease.open.flow, 2);
        for _ in 0..4 {
            lease.downloaded(BUSY_BYTES as usize);
        }
        assert_eq!(lease.link.busy_now[Way::Down as usize].load(Ordering::Relaxed), 1);
        assert_eq!(lease.link.busy_now[Way::Up as usize].load(Ordering::Relaxed), 0);
    }

    #[test]
    fn local_destinations_are_recognised() {
        for local in ["127.0.0.1", "10.1.2.3", "192.168.42.129", "172.16.0.1", "169.254.1.1", "224.0.0.251", "100.64.0.1"] {
            assert!(is_local(local.parse().unwrap()), "{local}");
        }
        for public in ["1.1.1.1", "8.8.8.8", "172.32.0.1", "100.128.0.1", "93.184.216.34"] {
            assert!(!is_local(public.parse().unwrap()), "{public}");
        }
    }

    #[test]
    fn unchanged_set_routes_keeps_accepting_true_and_skips_remembered_scan() {
        use std::sync::atomic::AtomicBool;

        let router = Arc::new(Router::new(options(), None));
        let initial = vec![route("a", [127, 0, 0, 1], 1), route("b", [127, 0, 0, 2], 1)];
        router.set_routes(initial.clone(), Mode::Smart);

        let (link_a, link_b) = {
            let mut state = router.state.lock().unwrap();
            let a = state.active[0].clone();
            let b = state.active[1].clone();
            let until = Instant::now() + Duration::from_secs(600);
            for i in 0..4096u16 {
                let dest = SocketAddrV4::new(Ipv4Addr::new(198, 51, (i >> 8) as u8, (i & 0xFF) as u8), 443);
                let link = if i % 2 == 0 { a.clone() } else { b.clone() };
                state.remembered.insert(dest, (link, until));
            }
            (a, b)
        };

        assert_eq!(router.remembered_scans.load(Ordering::Relaxed), 0);

        // Concurrently probe `reserve()` on link_a while calling set_routes with unchanged routes.
        let stop = Arc::new(AtomicBool::new(false));
        let missed = Arc::new(AtomicBool::new(false));
        let probe_link = link_a.clone();
        let probe_stop = stop.clone();
        let probe_missed = missed.clone();
        let probe = std::thread::spawn(move || {
            while !probe_stop.load(Ordering::Relaxed) {
                if probe_link.reserve() {
                    probe_link.release();
                } else {
                    probe_missed.store(true, Ordering::Relaxed);
                }
            }
        });

        for _ in 0..100 {
            router.set_routes(initial.clone(), Mode::Smart);
        }
        // Even when adding a third link or changing weights, existing active links stay accepting
        // and remembered is not scanned because no link was removed.
        router.set_routes(
            vec![route("a", [127, 0, 0, 1], 2), route("b", [127, 0, 0, 2], 1), route("c", [127, 0, 0, 3], 1)],
            Mode::Smart,
        );

        stop.store(true, Ordering::Relaxed);
        probe.join().unwrap();

        assert!(!missed.load(Ordering::Relaxed), "active link accepting flag must never flip to false");
        assert!(*link_a.accepting.lock().unwrap());
        assert!(*link_b.accepting.lock().unwrap());
        assert_eq!(router.remembered_scans.load(Ordering::Relaxed), 0, "remembered must not be scanned");
        assert_eq!(router.state.lock().unwrap().remembered.len(), 4096);

        // Removing link_b flips only link_b's accepting to false and prunes its remembered entries.
        router.set_routes(vec![route("a", [127, 0, 0, 1], 2)], Mode::Smart);
        assert!(*link_a.accepting.lock().unwrap());
        assert!(!*link_b.accepting.lock().unwrap());
        assert_eq!(router.remembered_scans.load(Ordering::Relaxed), 1);
        assert_eq!(router.state.lock().unwrap().remembered.len(), 2048);
    }
}
