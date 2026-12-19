//! The packet engine: watches outgoing packets on the chosen adapters and hands new
//! connections to DualLink's listener.
//!
//! The engine and the router live in this one process. If the process stops for any reason,
//! Windows closes its handle to the packet driver, the adapters return to normal, and nothing
//! is left pointing at a listener that is no longer there.

use crate::procs::{self, Processes, Table};
use duallink_core::nat::{Nat, Verdict};
use duallink_core::packet::{self, UDP};
use duallink_core::router::{PortWatcher, is_local};
use duallink_core::{Config, Scope};
use ndisapi::{
    DataLinkLayerFilter, DirectionFlags, EthMRequest, EthMRequestMut, FILTER_PACKET_PASS, FILTER_PACKET_REDIRECT,
    FilterFlags, FilterLayerFlags, IPV4, IPV6, IntermediateBuffer, IpAddressV4, IpAddressV6, IpV4Filter,
    IpV4FilterFlags, IpV6Filter, IpV6FilterFlags, Ndisapi, NetworkLayerFilter, NetworkLayerFilterUnion, PortRange,
    StaticFilter, StaticFilterTable, TCPUDP, TcpUdpFilter, TcpUdpFilterFlags, TransportLayerFilter,
    TransportLayerFilterUnion,
};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0};
use windows::Win32::System::Threading::{CreateEventW, ResetEvent, SetEvent, WaitForMultipleObjects};

const DRIVER: &str = "NDISRD";
const QUIC_PORT: u16 = 443;
/// Maximum number of packets drained and flushed per driver IOCTL batch.
const BATCH_SIZE: usize = 64;
/// How long a decision about one UDP port is reused, so a video call's packets are not each
/// looked up in the process table.
const UDP_VERDICT_TTL: Duration = Duration::from_secs(10);

/// What the engine should take over, worked out from the user's configuration.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Policy {
    pub scope: Scope,
    /// Lower-cased program entries.
    pub apps: Vec<String>,
    pub excluded: Vec<String>,
    pub steer_quic: bool,
    pub prefer_ipv4: bool,
    /// Upper-cased adapter GUIDs of the links in use. Other adapters (a VPN, a virtual
    /// switch) are never touched, so their traffic keeps going where it was sent.
    pub adapters: Vec<String>,
}

impl Policy {
    pub fn new(config: &Config, adapters: impl IntoIterator<Item = String>) -> Self {
        let lower = |list: &[String]| list.iter().map(|a| a.trim().to_lowercase()).collect();
        Policy {
            scope: config.scope,
            apps: lower(&config.apps),
            excluded: lower(&config.excluded),
            steer_quic: config.steer_quic,
            prefer_ipv4: config.prefer_ipv4,
            adapters: adapters.into_iter().map(|a| a.to_uppercase()).collect(),
        }
    }

    /// Whether a program's traffic is DualLink's to carry. `path` is lower-case, or `None`
    /// when Windows would not say which program it is.
    pub fn covers(&self, path: Option<&str>) -> bool {
        match (self.scope, path) {
            (Scope::Everything, Some(path)) => !self.excluded.iter().any(|e| procs::matches(path, e)),
            (Scope::Everything, None) => true,
            (Scope::Chosen, Some(path)) => self.apps.iter().any(|a| procs::matches(path, a)),
            (Scope::Chosen, None) => false,
        }
    }
}

/// State shared between the engine thread, the listener and the router.
pub struct Shared {
    pub nat: Mutex<Nat>,
    /// Local ports of connections the router itself opened; never taken over.
    own_ports: Mutex<HashSet<u16>>,
    policy: Mutex<Arc<Policy>>,
    pub routed: AtomicU64,
    pub bypassed: AtomicU64,
}

impl Shared {
    pub fn new(listener_port: u16) -> Self {
        Shared {
            nat: Mutex::new(Nat::new(listener_port)),
            own_ports: Mutex::new(HashSet::new()),
            policy: Mutex::new(Arc::new(Policy::default())),
            routed: AtomicU64::new(0),
            bypassed: AtomicU64::new(0),
        }
    }

    pub fn set_policy(&self, policy: Policy) {
        let mut current = self.policy.lock().unwrap();
        if **current != policy {
            *current = Arc::new(policy);
        }
    }

    fn policy(&self) -> Arc<Policy> {
        self.policy.lock().unwrap().clone()
    }
}

impl PortWatcher for Shared {
    fn opened(&self, port: u16) {
        self.own_ports.lock().unwrap().insert(port);
    }

    fn closed(&self, port: u16) {
        self.own_ports.lock().unwrap().remove(&port);
    }
}

/// A running engine. Dropping it returns every adapter to normal.
pub struct Engine {
    stop: isize,
    thread: Option<JoinHandle<()>>,
}

impl Engine {
    /// Starts the engine, or says in plain words why it could not start.
    pub fn start(shared: Arc<Shared>, log: fn(&str)) -> Result<Engine, String> {
        let stop = unsafe { CreateEventW(None, true, false, None) }.map_err(|e| e.to_string())?;
        let stop_raw = stop.0 as isize;
        let (ready_tx, ready_rx) = mpsc::channel();
        let thread = std::thread::Builder::new()
            .name("packet-engine".into())
            .spawn(move || run(shared, HANDLE(stop_raw as _), ready_tx, log))
            .map_err(|e| e.to_string())?;
        match ready_rx.recv() {
            Ok(Ok(())) => Ok(Engine { stop: stop_raw, thread: Some(thread) }),
            Ok(Err(problem)) => {
                let _ = thread.join();
                unsafe {
                    let _ = CloseHandle(HANDLE(stop_raw as _));
                }
                Err(problem)
            }
            Err(_) => Err("The packet engine stopped while starting.".into()),
        }
    }

    pub fn is_running(&self) -> bool {
        self.thread.as_ref().is_some_and(|t| !t.is_finished())
    }
}

impl Drop for Engine {
    fn drop(&mut self) {
        unsafe {
            let _ = SetEvent(HANDLE(self.stop as _));
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
        unsafe {
            let _ = CloseHandle(HANDLE(self.stop as _));
        }
    }
}

struct Bound {
    handle: HANDLE,
    name: String,
}

fn run(shared: Arc<Shared>, stop: HANDLE, ready: mpsc::Sender<Result<(), String>>, log: fn(&str)) {
    let driver = match Ndisapi::new(DRIVER) {
        Ok(driver) => driver,
        Err(_) => {
            let _ = ready.send(Err("The network driver is not installed or could not be opened.".into()));
            return;
        }
    };
    let event = match unsafe { CreateEventW(None, true, false, None) } {
        Ok(event) => event,
        Err(error) => {
            let _ = ready.send(Err(format!("Windows could not create an event: {error}")));
            return;
        }
    };
    if let Err(error) = install_filters(&driver) {
        let _ = ready.send(Err(format!("The network driver refused the packet filters: {error}")));
        unsafe {
            let _ = CloseHandle(event);
        }
        return;
    }
    let _ = ready.send(Ok(()));

    let mut bound: Vec<Bound> = Vec::new();
    let mut processes = Processes::default();
    let mut udp_verdicts: HashMap<(Table, u16), (bool, Instant)> = HashMap::new();
    let mut batch = Batch::new(BATCH_SIZE);
    let mut policy = shared.policy();
    let mut reconciled: Option<Instant> = None;
    let own_pid = std::process::id();

    loop {
        let now = Instant::now();
        let latest = shared.policy();
        let policy_changed = !Arc::ptr_eq(&latest, &policy);
        policy = latest;
        if policy_changed || reconciled.is_none_or(|at| now.duration_since(at) >= Duration::from_secs(2)) {
            reconcile(&driver, event, &policy, &mut bound, log);
            shared.nat.lock().unwrap().sweep(now);
            udp_verdicts.retain(|_, (_, at)| now.duration_since(*at) < UDP_VERDICT_TTL);
            reconciled = Some(now);
        }

        let waited = unsafe { WaitForMultipleObjects(&[stop, event], false, 500) };
        if waited == WAIT_OBJECT_0 {
            break;
        }
        // Reset before draining: a packet that arrives while draining sets the event again.
        unsafe {
            let _ = ResetEvent(event);
        }
        let mut classifier = Classifier {
            shared: &shared,
            policy: &policy,
            udp_verdicts: &mut udp_verdicts,
            covers: |table: Table, port: u16, now: Instant| match processes.owner(table, port) {
                Some(pid) if pid == own_pid => false,
                Some(pid) => policy.covers(processes.path(pid, now).as_deref()),
                None => policy.covers(None),
            },
        };
        for adapter in &bound {
            batch.drain(
                &mut classifier,
                |buffers| {
                    let mut request = EthMRequestMut::<BATCH_SIZE>::from_iter(adapter.handle, buffers.iter_mut());
                    driver.read_packets(&mut request).unwrap_or(0)
                },
                |buffers, indices| {
                    let send = EthMRequest::<BATCH_SIZE>::from_iter(adapter.handle, indices.iter().map(|&i| &buffers[i]));
                    let _ = driver.send_packets_to_adapter(&send);
                },
                |buffers, indices| {
                    let send = EthMRequest::<BATCH_SIZE>::from_iter(adapter.handle, indices.iter().map(|&i| &buffers[i]));
                    let _ = driver.send_packets_to_mstcp(&send);
                },
            );
        }
    }

    for adapter in &bound {
        let _ = driver.set_adapter_mode(adapter.handle, FilterFlags::default());
    }
    let _ = driver.reset_packet_filter_table();
    unsafe {
        let _ = CloseHandle(event);
    }
    log("Packet engine stopped; adapters are back to normal.");
}

struct Classifier<'a, F> {
    shared: &'a Shared,
    policy: &'a Policy,
    udp_verdicts: &'a mut HashMap<(Table, u16), (bool, Instant)>,
    covers: F,
}

/// Reusable per-engine-thread packet pool and scratch lists for batched I/O.
struct Batch {
    buffers: Vec<IntermediateBuffer>,
    tcp4: Vec<(usize, packet::V4)>,
    verdicts: Vec<Verdict>,
    pass: Vec<usize>,
    turn_around: Vec<usize>,
}

impl Batch {
    fn new(capacity: usize) -> Self {
        Batch {
            buffers: vec![IntermediateBuffer::default(); capacity],
            tcp4: Vec::with_capacity(capacity),
            verdicts: Vec::with_capacity(capacity),
            pass: Vec::with_capacity(capacity),
            turn_around: Vec::with_capacity(capacity),
        }
    }

    /// Drains an adapter in batches until its queue is empty, flushing each batch immediately.
    fn drain<F, R, P, T>(
        &mut self,
        classifier: &mut Classifier<'_, F>,
        mut read: R,
        mut send_pass: P,
        mut send_turn_around: T,
    ) where
        F: FnMut(Table, u16, Instant) -> bool,
        R: FnMut(&mut [IntermediateBuffer]) -> usize,
        P: FnMut(&[IntermediateBuffer], &[usize]),
        T: FnMut(&[IntermediateBuffer], &[usize]),
    {
        let capacity = self.buffers.len();
        loop {
            let count = read(&mut self.buffers).min(capacity);
            if count == 0 {
                break;
            }
            let now = Instant::now();
            self.classify(count, now, classifier);
            if !self.pass.is_empty() {
                send_pass(&self.buffers, &self.pass);
            }
            if !self.turn_around.is_empty() {
                send_turn_around(&self.buffers, &self.turn_around);
            }
            if count < capacity {
                break;
            }
        }
    }

    /// Classifies `count` frames in `self.buffers[..count]`, rewriting turned-around frames in
    /// place and partitioning indices into `self.pass` and `self.turn_around` (discarding drops).
    /// Acquires `shared.nat` at most once for all IPv4 TCP frames in the batch.
    fn classify<F>(&mut self, count: usize, now: Instant, classifier: &mut Classifier<'_, F>)
    where
        F: FnMut(Table, u16, Instant) -> bool,
    {
        let count = count.min(self.buffers.len());
        self.tcp4.clear();
        self.verdicts.clear();
        self.verdicts.resize(count, Verdict::Pass);
        self.pass.clear();
        self.turn_around.clear();

        if count == 0 {
            return;
        }

        // First pass: parse frames and handle everything that does not touch the NAT table.
        for (i, buffer) in self.buffers[..count].iter_mut().enumerate() {
            if buffer.get_device_flags() != DirectionFlags::PACKET_FLAG_ON_SEND {
                continue;
            }
            let frame = buffer.get_data_mut();

            if let Some(v4) = packet::parse_v4(frame) {
                if v4.is_tcp() {
                    self.tcp4.push((i, v4));
                } else if v4.protocol == UDP
                    && v4.destination.port() == QUIC_PORT
                    && classifier.policy.steer_quic
                    && !is_local(*v4.destination.ip())
                {
                    let key = (Table::Udp4, v4.source.port());
                    let steer = cached(classifier.udp_verdicts, key, now, || {
                        (classifier.covers)(Table::Udp4, v4.source.port(), now)
                    });
                    if steer {
                        self.verdicts[i] = Verdict::Drop;
                    }
                }
                continue;
            }

            if let Some(v6) = packet::parse_v6(frame) {
                if !v6.is_global() {
                    continue;
                }
                if v6.opens_connection()
                    && classifier.policy.prefer_ipv4
                    && (classifier.covers)(Table::Tcp6, v6.source_port, now)
                {
                    let new_len = packet::refuse_v6(frame);
                    buffer.set_length(new_len as u32);
                    self.verdicts[i] = Verdict::TurnAround;
                } else if v6.protocol == UDP && v6.destination_port == QUIC_PORT && classifier.policy.steer_quic {
                    let key = (Table::Udp6, v6.source_port);
                    let steer = cached(classifier.udp_verdicts, key, now, || {
                        (classifier.covers)(Table::Udp6, v6.source_port, now)
                    });
                    if steer {
                        self.verdicts[i] = Verdict::Drop;
                    }
                }
            }
        }

        // Second pass: decide all IPv4 TCP frames under a single NAT lock.
        if !self.tcp4.is_empty() {
            let mut nat = classifier.shared.nat.lock().unwrap();
            for &(i, ref v4) in &self.tcp4 {
                let frame = self.buffers[i].get_data_mut();
                self.verdicts[i] = nat.outgoing(frame, v4, now, |v4| {
                    // The service's own connections, made for connections it took over, aren't counted.
                    if classifier.shared.own_ports.lock().unwrap().contains(&v4.source.port()) {
                        return false;
                    }
                    let take = !is_local(*v4.destination.ip())
                        && (classifier.covers)(Table::Tcp4, v4.source.port(), now);
                    let counter = if take { &classifier.shared.routed } else { &classifier.shared.bypassed };
                    counter.fetch_add(1, Ordering::Relaxed);
                    take
                });
            }
        }

        // Partition into outgoing send lists while preserving per-direction frame order.
        for (i, &verdict) in self.verdicts.iter().enumerate() {
            match verdict {
                Verdict::Pass => self.pass.push(i),
                Verdict::TurnAround => self.turn_around.push(i),
                Verdict::Drop => {}
            }
        }
    }
}

fn cached(
    verdicts: &mut HashMap<(Table, u16), (bool, Instant)>,
    key: (Table, u16),
    now: Instant,
    decide: impl FnOnce() -> bool,
) -> bool {
    match verdicts.get(&key) {
        Some((verdict, at)) if now.duration_since(*at) < UDP_VERDICT_TTL => *verdict,
        _ => {
            let verdict = decide();
            verdicts.insert(key, (verdict, now));
            verdict
        }
    }
}

/// Makes the set of watched adapters match the links in use.
fn reconcile(driver: &Ndisapi, event: HANDLE, policy: &Policy, bound: &mut Vec<Bound>, log: fn(&str)) {
    let Ok(adapters) = driver.get_tcpip_bound_adapters_info() else { return };
    let wanted: Vec<(HANDLE, String)> = adapters
        .iter()
        .filter(|a| {
            let name = a.get_name().to_uppercase();
            policy.adapters.iter().any(|guid| name.contains(guid.as_str()))
        })
        .map(|a| (a.get_handle(), a.get_name().to_string()))
        .collect();

    bound.retain(|b| {
        let keep = wanted.iter().any(|(handle, _)| *handle == b.handle);
        if !keep {
            let _ = driver.set_adapter_mode(b.handle, FilterFlags::default());
            log(&format!("Stopped watching adapter {}", b.name));
        }
        keep
    });
    for (handle, name) in wanted {
        if bound.iter().any(|b| b.handle == handle) {
            continue;
        }
        // Only outgoing packets are needed; incoming ones never leave the kernel.
        let watching = driver.set_packet_event(handle, event).is_ok()
            && driver.set_adapter_mode(handle, FilterFlags::MSTCP_FLAG_SENT_TUNNEL).is_ok();
        if watching {
            log(&format!("Watching adapter {name}"));
            bound.push(Bound { handle, name });
        } else {
            log(&format!("Could not watch adapter {name}"));
        }
    }
}

/// Asks the driver to hand over only what DualLink acts on (outgoing TCP, and outgoing UDP
/// to port 443) and to pass everything else itself, so other traffic never visits this process.
fn install_filters(driver: &Ndisapi) -> windows::core::Result<()> {
    const TCP: u8 = 6;
    const UDP: u8 = 17;
    let v4 = |protocol: u8| {
        NetworkLayerFilter::new(
            IPV4,
            NetworkLayerFilterUnion {
                ipv4: IpV4Filter::new(
                    IpV4FilterFlags::IP_V4_FILTER_PROTOCOL,
                    IpAddressV4::default(),
                    IpAddressV4::default(),
                    protocol,
                ),
            },
        )
    };
    let v6 = |protocol: u8| {
        NetworkLayerFilter::new(
            IPV6,
            NetworkLayerFilterUnion {
                ipv6: IpV6Filter::new(
                    IpV6FilterFlags::IP_V6_FILTER_PROTOCOL,
                    IpAddressV6::default(),
                    IpAddressV6::default(),
                    protocol,
                ),
            },
        )
    };
    let to_quic = || {
        TransportLayerFilter::new(
            TCPUDP,
            TransportLayerFilterUnion {
                tcp_udp: TcpUdpFilter::new(
                    TcpUdpFilterFlags::TCPUDP_DEST_PORT,
                    PortRange::default(),
                    PortRange::new(QUIC_PORT, QUIC_PORT),
                    0,
                ),
            },
        )
    };
    let outgoing = |network: NetworkLayerFilter, transport: Option<TransportLayerFilter>| {
        let fields = match transport {
            Some(_) => FilterLayerFlags::NETWORK_LAYER_VALID | FilterLayerFlags::TRANSPORT_LAYER_VALID,
            None => FilterLayerFlags::NETWORK_LAYER_VALID,
        };
        StaticFilter::new(
            0,
            DirectionFlags::PACKET_FLAG_ON_SEND,
            FILTER_PACKET_REDIRECT,
            fields,
            DataLinkLayerFilter::default(),
            network,
            transport.unwrap_or_default(),
        )
    };
    let table = StaticFilterTable::<5>::from_filters([
        outgoing(v4(TCP), None),
        outgoing(v4(UDP), Some(to_quic())),
        outgoing(v6(TCP), None),
        outgoing(v6(UDP), Some(to_quic())),
        StaticFilter::new(
            0,
            DirectionFlags::PACKET_FLAG_ON_SEND_RECEIVE,
            FILTER_PACKET_PASS,
            FilterLayerFlags::empty(),
            DataLinkLayerFilter::default(),
            NetworkLayerFilter::default(),
            TransportLayerFilter::default(),
        ),
    ]);
    driver.set_packet_filter_table(&table)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn policy(scope: Scope) -> Policy {
        let config = Config {
            scope,
            apps: vec!["Steam.exe".into(), r"C:\Tools\Fetch.exe".into()],
            excluded: vec!["Bank.exe".into()],
            ..Config::default()
        };
        Policy::new(&config, ["{d864d3b1-8f4d-4698-aeb2-dd2bc6daf741}".to_string()])
    }

    #[test]
    fn everything_covers_all_but_the_excluded() {
        let p = policy(Scope::Everything);
        assert!(p.covers(Some(r"c:\apps\browser.exe")));
        assert!(!p.covers(Some(r"c:\apps\bank.exe")));
        assert!(p.covers(None), "an unidentified program is still combined");
        assert_eq!(p.adapters, ["{D864D3B1-8F4D-4698-AEB2-DD2BC6DAF741}"]);
    }

    #[test]
    fn chosen_covers_only_the_listed_programs() {
        let p = policy(Scope::Chosen);
        assert!(p.covers(Some(r"d:\games\steam\steam.exe")));
        assert!(p.covers(Some(r"c:\tools\fetch.exe")));
        assert!(!p.covers(Some(r"d:\other\fetch.exe")), "a full path must match exactly");
        assert!(!p.covers(None), "an unidentified program is left alone");
    }

    const LISTENER_PORT: u16 = 40000;

    fn make_buffer(flags: DirectionFlags, bytes: &[u8]) -> IntermediateBuffer {
        let mut buf = IntermediateBuffer { device_flags: flags, ..Default::default() };
        buf.set_length(bytes.len() as u32);
        buf.get_data_mut().copy_from_slice(bytes);
        buf
    }

    fn tcp4_frame(source: &str, destination: &str, flags: u8, payload: &[u8]) -> Vec<u8> {
        let source: std::net::SocketAddrV4 = source.parse().unwrap();
        let destination: std::net::SocketAddrV4 = destination.parse().unwrap();
        let mut frame = vec![0u8; 14 + 20 + 20 + payload.len()];
        frame[..6].copy_from_slice(&[0xAA; 6]);
        frame[6..12].copy_from_slice(&[0xBB; 6]);
        frame[12..14].copy_from_slice(&[0x08, 0x00]);
        frame[14] = 0x45;
        let total = (40 + payload.len()) as u16;
        frame[16..18].copy_from_slice(&total.to_be_bytes());
        frame[22] = 128;
        frame[23] = packet::TCP;
        frame[26..30].copy_from_slice(&source.ip().octets());
        frame[30..34].copy_from_slice(&destination.ip().octets());
        frame[34..36].copy_from_slice(&source.port().to_be_bytes());
        frame[36..38].copy_from_slice(&destination.port().to_be_bytes());
        frame[46] = 5 << 4;
        frame[47] = flags;
        frame[54..].copy_from_slice(payload);
        frame
    }

    fn udp4_frame(source: &str, destination: &str, payload: &[u8]) -> Vec<u8> {
        let source: std::net::SocketAddrV4 = source.parse().unwrap();
        let destination: std::net::SocketAddrV4 = destination.parse().unwrap();
        let mut frame = vec![0u8; 14 + 20 + 8 + payload.len()];
        frame[..6].copy_from_slice(&[0xAA; 6]);
        frame[6..12].copy_from_slice(&[0xBB; 6]);
        frame[12..14].copy_from_slice(&[0x08, 0x00]);
        frame[14] = 0x45;
        let total = (28 + payload.len()) as u16;
        frame[16..18].copy_from_slice(&total.to_be_bytes());
        frame[22] = 128;
        frame[23] = packet::UDP;
        frame[26..30].copy_from_slice(&source.ip().octets());
        frame[30..34].copy_from_slice(&destination.ip().octets());
        frame[34..36].copy_from_slice(&source.port().to_be_bytes());
        frame[36..38].copy_from_slice(&destination.port().to_be_bytes());
        let udp_len = (8 + payload.len()) as u16;
        frame[38..40].copy_from_slice(&udp_len.to_be_bytes());
        frame[42..].copy_from_slice(payload);
        frame
    }

    fn tcp6_syn_frame(source_port: u16, destination_port: u16) -> Vec<u8> {
        let mut frame = vec![0u8; 14 + 40 + 32];
        frame[..6].copy_from_slice(&[0xAA; 6]);
        frame[6..12].copy_from_slice(&[0xBB; 6]);
        frame[12..14].copy_from_slice(&[0x86, 0xDD]);
        frame[14] = 0x60;
        frame[18..20].copy_from_slice(&32u16.to_be_bytes());
        frame[20] = packet::TCP;
        let local: std::net::Ipv6Addr = "2001:db8::5".parse().unwrap();
        let remote: std::net::Ipv6Addr = "2606:4700::1111".parse().unwrap();
        frame[22..38].copy_from_slice(&local.octets());
        frame[38..54].copy_from_slice(&remote.octets());
        let l4 = 54;
        frame[l4..l4 + 2].copy_from_slice(&source_port.to_be_bytes());
        frame[l4 + 2..l4 + 4].copy_from_slice(&destination_port.to_be_bytes());
        frame[l4 + 4..l4 + 8].copy_from_slice(&1000u32.to_be_bytes());
        frame[l4 + 12] = 8 << 4;
        frame[l4 + 13] = packet::SYN;
        frame
    }

    #[test]
    fn empty_batch_does_nothing() {
        let shared = Shared::new(LISTENER_PORT);
        let policy = Policy { steer_quic: true, prefer_ipv4: true, ..Policy::default() };
        let mut udp_verdicts = HashMap::new();
        let mut batch = Batch::new(8);
        let mut classifier = Classifier {
            shared: &shared,
            policy: &policy,
            udp_verdicts: &mut udp_verdicts,
            covers: |_, _, _| true,
        };
        let mut pass_calls = 0usize;
        let mut turn_calls = 0usize;
        batch.drain(
            &mut classifier,
            |_| 0,
            |_, _| pass_calls += 1,
            |_, _| turn_calls += 1,
        );
        assert_eq!(pass_calls, 0);
        assert_eq!(turn_calls, 0);
        assert_eq!(shared.routed.load(Ordering::Relaxed), 0);
        assert_eq!(shared.bypassed.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn single_packet_batch_flushes_immediately() {
        let shared = Shared::new(LISTENER_PORT);
        let policy = Policy { steer_quic: true, prefer_ipv4: true, ..Policy::default() };
        let mut udp_verdicts = HashMap::new();
        let mut batch = Batch::new(8);
        let mut classifier = Classifier {
            shared: &shared,
            policy: &policy,
            udp_verdicts: &mut udp_verdicts,
            covers: |_, _, _| true,
        };
        let mut queue = vec![make_buffer(
            DirectionFlags::PACKET_FLAG_ON_SEND,
            &tcp4_frame("192.168.1.5:50000", "93.184.216.34:443", packet::SYN, &[]),
        )];
        let mut reads = 0usize;
        let mut turned = Vec::new();
        let mut passed = Vec::new();
        batch.drain(
            &mut classifier,
            |slots| {
                reads += 1;
                let n = queue.len().min(slots.len());
                for (slot, pkt) in slots.iter_mut().zip(queue.drain(..n)) {
                    *slot = pkt;
                }
                n
            },
            |bufs, idxs| passed.extend(idxs.iter().map(|&i| bufs[i].get_data().to_vec())),
            |bufs, idxs| turned.extend(idxs.iter().map(|&i| bufs[i].get_data().to_vec())),
        );
        assert_eq!(reads, 1, "partial batch stops without an extra empty read");
        assert!(passed.is_empty());
        assert_eq!(turned.len(), 1);
        let rewritten = packet::parse_v4(&turned[0]).unwrap();
        assert_eq!(rewritten.source, "93.184.216.34:50000".parse().unwrap());
        assert_eq!(rewritten.destination, format!("192.168.1.5:{LISTENER_PORT}").parse().unwrap());
        assert_eq!(shared.routed.load(Ordering::Relaxed), 1);
        assert_eq!(shared.bypassed.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn mixed_batch_preserves_verdicts_rewrites_and_order() {
        let shared = Shared::new(LISTENER_PORT);
        shared.opened(50002);
        let policy = Policy { steer_quic: true, prefer_ipv4: true, ..Policy::default() };
        let mut udp_verdicts = HashMap::new();
        let mut batch = Batch::new(16);

        // 0: IPv4 TCP SYN -> TurnAround (routed = 1)
        // 1: IPv4 TCP SYN from own_ports -> Pass (not counted)
        // 2: IPv4 UDP QUIC (covered) -> Drop
        // 3: IPv4 TCP ACK on flow from #0 -> TurnAround
        // 4: IPv4 TCP SYN to local address -> Pass (bypassed = 1)
        // 5: Stray listener reply -> Drop
        // 6: IPv6 TCP SYN -> TurnAround (refused with RST|ACK, length = 74)
        // 7: Non-ON_SEND frame -> Pass
        let frames = [
            make_buffer(
                DirectionFlags::PACKET_FLAG_ON_SEND,
                &tcp4_frame("192.168.1.5:50001", "93.184.216.34:443", packet::SYN, &[]),
            ),
            make_buffer(
                DirectionFlags::PACKET_FLAG_ON_SEND,
                &tcp4_frame("192.168.1.5:50002", "93.184.216.34:443", packet::SYN, &[]),
            ),
            make_buffer(
                DirectionFlags::PACKET_FLAG_ON_SEND,
                &udp4_frame("192.168.1.5:50003", "1.1.1.1:443", b"quic"),
            ),
            make_buffer(
                DirectionFlags::PACKET_FLAG_ON_SEND,
                &tcp4_frame("192.168.1.5:50001", "93.184.216.34:443", packet::ACK, b"GET /"),
            ),
            make_buffer(
                DirectionFlags::PACKET_FLAG_ON_SEND,
                &tcp4_frame("192.168.1.5:50004", "192.168.1.1:80", packet::SYN, &[]),
            ),
            make_buffer(
                DirectionFlags::PACKET_FLAG_ON_SEND,
                &tcp4_frame(&format!("192.168.1.5:{LISTENER_PORT}"), "93.184.216.34:59999", packet::ACK, &[]),
            ),
            make_buffer(DirectionFlags::PACKET_FLAG_ON_SEND, &tcp6_syn_frame(50123, 443)),
            make_buffer(
                DirectionFlags::PACKET_FLAG_ON_RECEIVE,
                &tcp4_frame("93.184.216.34:443", "192.168.1.5:50005", packet::ACK, &[]),
            ),
        ];
        batch.buffers[..frames.len()].copy_from_slice(&frames);

        let mut classifier = Classifier {
            shared: &shared,
            policy: &policy,
            udp_verdicts: &mut udp_verdicts,
            covers: |_, _, _| true,
        };
        batch.classify(frames.len(), Instant::now(), &mut classifier);

        assert_eq!(batch.pass, vec![1, 4, 7]);
        assert_eq!(batch.turn_around, vec![0, 3, 6]);
        assert_eq!(shared.routed.load(Ordering::Relaxed), 1);
        assert_eq!(shared.bypassed.load(Ordering::Relaxed), 1);

        // Verify IPv4 TCP frames were rewritten to the listener.
        let p0 = packet::parse_v4(batch.buffers[0].get_data()).unwrap();
        assert_eq!(p0.destination.port(), LISTENER_PORT);
        let p3 = packet::parse_v4(batch.buffers[3].get_data()).unwrap();
        assert_eq!(p3.destination.port(), LISTENER_PORT);

        // Verify IPv6 SYN was rewritten to RST|ACK and length updated.
        assert_eq!(batch.buffers[6].get_length(), 74);
        let p6 = packet::parse_v6(batch.buffers[6].get_data()).unwrap();
        assert_eq!(p6.flags, packet::RST | packet::ACK);
        assert_eq!(p6.destination_port, 50123);
    }

    #[test]
    fn multi_batch_drain_processes_all_packets_in_order() {
        let shared = Shared::new(LISTENER_PORT);
        let policy = Policy { steer_quic: true, prefer_ipv4: true, ..Policy::default() };
        let mut udp_verdicts = HashMap::new();
        let mut batch = Batch::new(4);

        let mut queue: Vec<IntermediateBuffer> = (0..10u16)
            .map(|i| {
                let port = 51000 + i;
                let dest = if i % 2 == 0 { "93.184.216.34:443" } else { "192.168.1.1:80" };
                make_buffer(
                    DirectionFlags::PACKET_FLAG_ON_SEND,
                    &tcp4_frame(&format!("192.168.1.5:{port}"), dest, packet::SYN, &[]),
                )
            })
            .collect();

        let mut classifier = Classifier {
            shared: &shared,
            policy: &policy,
            udp_verdicts: &mut udp_verdicts,
            covers: |_, _, _| true,
        };
        let mut read_batches = Vec::new();
        let mut pass_ports = Vec::new();
        let mut turn_ports = Vec::new();

        batch.drain(
            &mut classifier,
            |slots| {
                let n = queue.len().min(slots.len());
                for (slot, pkt) in slots.iter_mut().zip(queue.drain(..n)) {
                    *slot = pkt;
                }
                read_batches.push(n);
                n
            },
            |bufs, idxs| {
                for &i in idxs {
                    pass_ports.push(packet::parse_v4(bufs[i].get_data()).unwrap().source.port());
                }
            },
            |bufs, idxs| {
                for &i in idxs {
                    turn_ports.push(packet::parse_v4(bufs[i].get_data()).unwrap().source.port());
                }
            },
        );

        assert_eq!(read_batches, vec![4, 4, 2]);
        assert_eq!(turn_ports, vec![51000, 51002, 51004, 51006, 51008]);
        assert_eq!(pass_ports, vec![51001, 51003, 51005, 51007, 51009]);
        assert_eq!(shared.routed.load(Ordering::Relaxed), 5);
        assert_eq!(shared.bypassed.load(Ordering::Relaxed), 5);
    }
}
