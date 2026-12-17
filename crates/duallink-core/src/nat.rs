//! Tracks the connections DualLink has taken over and says what to do with each outgoing packet.
//!
//! A program's connection to `remote` is turned around at the network adapter so that it
//! arrives at DualLink's own listener, appearing to come from `remote`. DualLink then makes
//! the real connection on the link it chooses. Replies from the listener are turned around
//! the same way, so the program sees them coming from `remote`.

use crate::packet::{self, V4};
use std::collections::HashMap;
use std::net::{Ipv4Addr, SocketAddrV4};
use std::time::{Duration, Instant};

/// How long a finished connection's entry stays, so its closing packets still get through.
const LINGER: Duration = Duration::from_secs(30);
/// How long a connection the listener never picked up is kept.
const UNCLAIMED: Duration = Duration::from_secs(60);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verdict {
    /// Send the frame on to the network unchanged.
    Pass,
    /// The frame was rewritten in place; deliver it to this PC as if it had arrived.
    TurnAround,
    Drop,
}

/// The result of checking an outgoing TCP packet against the NAT table.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outgoing {
    /// The packet is already decided (and rewritten in place if turned around).
    Decided(Verdict),
    /// A new TCP connection: the caller should evaluate policy outside the NAT lock
    /// and call [`Nat::take_over`] if DualLink should carry it.
    NewConnection,
}

#[derive(Clone, Copy, Debug)]
struct Flow {
    local: Ipv4Addr,
    remote: SocketAddrV4,
    claimed: bool,
    /// When the entry may be forgotten.
    expires: Option<Instant>,
    opened: Instant,
}

/// The table of taken-over connections, keyed by the program's local port.
pub struct Nat {
    listener_port: u16,
    flows: HashMap<u16, Flow>,
}

impl Nat {
    pub fn new(listener_port: u16) -> Self {
        Nat { listener_port, flows: HashMap::new() }
    }

    pub fn len(&self) -> usize {
        self.flows.len()
    }

    pub fn is_empty(&self) -> bool {
        self.flows.is_empty()
    }

    /// Phase 1: checks one outgoing TCP packet against the NAT table, rewriting `frame`
    /// when it belongs to an existing flow or listener reply. Returns [`Outgoing::NewConnection`]
    /// for a new TCP SYN so the caller can evaluate policy without holding the NAT lock.
    pub fn outgoing(&mut self, frame: &mut [u8], packet: &V4) -> Outgoing {
        // A reply from DualLink's listener to a program: make it come from the real remote.
        if packet.source.port() == self.listener_port {
            let port = packet.destination.port();
            return Outgoing::Decided(match self.flows.get(&port) {
                Some(flow) if flow.remote.ip() == packet.destination.ip() => {
                    let (remote, local) = (flow.remote, SocketAddrV4::new(flow.local, port));
                    packet::turn_around(frame, packet, remote, local);
                    Verdict::TurnAround
                }
                // The entry is gone; this must not reach the real remote from a port it never saw.
                _ => Verdict::Drop,
            });
        }

        let port = packet.source.port();
        if let Some(flow) = self.flows.get(&port) {
            let same = flow.remote == packet.destination && flow.local == *packet.source.ip();
            if same && !(packet.opens_connection() && flow.expires.is_some()) {
                self.deliver(frame, packet);
                return Outgoing::Decided(Verdict::TurnAround);
            }
            if !packet.opens_connection() {
                return Outgoing::Decided(Verdict::Pass);
            }
            // Windows reused the port for a new connection.
            self.flows.remove(&port);
        }

        if packet.opens_connection() {
            return Outgoing::NewConnection;
        }
        Outgoing::Decided(Verdict::Pass)
    }

    /// Phase 2: records a confirmed new TCP connection and rewrites `frame` for the listener.
    pub fn take_over(&mut self, frame: &mut [u8], packet: &V4, now: Instant) -> Verdict {
        let port = packet.source.port();
        self.flows.insert(
            port,
            Flow { local: *packet.source.ip(), remote: packet.destination, claimed: false, expires: None, opened: now },
        );
        self.deliver(frame, packet);
        Verdict::TurnAround
    }

    fn deliver(&self, frame: &mut [u8], packet: &V4) {
        let from = SocketAddrV4::new(*packet.destination.ip(), packet.source.port());
        let to = SocketAddrV4::new(*packet.source.ip(), self.listener_port);
        packet::turn_around(frame, packet, from, to);
    }

    /// Called when the listener accepts a connection from `peer`: where was it really going?
    /// `None` means the connection was not one DualLink turned around and must be closed.
    pub fn claim(&mut self, peer: SocketAddrV4) -> Option<SocketAddrV4> {
        let flow = self.flows.get_mut(&peer.port())?;
        if flow.remote.ip() != peer.ip() || flow.claimed {
            return None;
        }
        flow.claimed = true;
        Some(flow.remote)
    }

    /// Called when the listener's side of a connection has ended.
    pub fn release(&mut self, peer: SocketAddrV4, now: Instant) {
        if let Some(flow) = self.flows.get_mut(&peer.port())
            && flow.remote.ip() == peer.ip() {
                flow.expires = Some(now + LINGER);
            }
    }

    /// Forgets entries whose time is up. Call every few seconds.
    pub fn sweep(&mut self, now: Instant) {
        self.flows.retain(|_, flow| match flow.expires {
            Some(expires) => expires > now,
            None => flow.claimed || now.duration_since(flow.opened) < UNCLAIMED,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::packet::tests::tcp_frame;
    use crate::packet::{ACK, SYN, parse_v4};

    const LISTENER: u16 = 40000;

    fn step(nat: &mut Nat, frame: &mut [u8], now: Instant, take: bool) -> Verdict {
        let packet = parse_v4(frame).unwrap();
        match nat.outgoing(frame, &packet) {
            Outgoing::Decided(verdict) => verdict,
            Outgoing::NewConnection => {
                if take {
                    nat.take_over(frame, &packet, now)
                } else {
                    Verdict::Pass
                }
            }
        }
    }

    #[test]
    fn a_connection_is_carried_both_ways() {
        let mut nat = Nat::new(LISTENER);
        let now = Instant::now();

        // The program opens a connection; it is delivered to the listener as if from the remote.
        let mut syn = tcp_frame("192.168.1.5:50000", "93.184.216.34:443", SYN, &[]);
        assert_eq!(step(&mut nat, &mut syn, now, true), Verdict::TurnAround);
        let seen = parse_v4(&syn).unwrap();
        assert_eq!(seen.source, "93.184.216.34:50000".parse().unwrap());
        assert_eq!(seen.destination, format!("192.168.1.5:{LISTENER}").parse().unwrap());

        // The listener learns where the connection was going, once.
        let peer = "93.184.216.34:50000".parse().unwrap();
        assert_eq!(nat.claim(peer), Some("93.184.216.34:443".parse().unwrap()));
        assert_eq!(nat.claim(peer), None);

        // The listener's reply reaches the program as if from the remote's real port.
        let mut reply = tcp_frame(&format!("192.168.1.5:{LISTENER}"), "93.184.216.34:50000", SYN | ACK, &[]);
        assert_eq!(step(&mut nat, &mut reply, now, false), Verdict::TurnAround);
        let seen = parse_v4(&reply).unwrap();
        assert_eq!(seen.source, "93.184.216.34:443".parse().unwrap());
        assert_eq!(seen.destination, "192.168.1.5:50000".parse().unwrap());

        // Later packets from the program follow without asking again.
        let mut data = tcp_frame("192.168.1.5:50000", "93.184.216.34:443", ACK, b"GET /");
        assert_eq!(step(&mut nat, &mut data, now, false), Verdict::TurnAround);
        assert_eq!(parse_v4(&data).unwrap().destination.port(), LISTENER);
    }

    #[test]
    fn connections_not_taken_over_pass_untouched() {
        let mut nat = Nat::new(LISTENER);
        let mut syn = tcp_frame("192.168.1.5:50001", "93.184.216.34:443", SYN, &[]);
        let before = syn.clone();
        assert_eq!(step(&mut nat, &mut syn, Instant::now(), false), Verdict::Pass);
        assert_eq!(syn, before);
        // A connection that was already open when DualLink started is never picked up midway.
        let mut data = tcp_frame("192.168.1.5:50002", "93.184.216.34:443", ACK, b"x");
        assert_eq!(step(&mut nat, &mut data, Instant::now(), true), Verdict::Pass);
        assert!(nat.is_empty());
    }

    #[test]
    fn a_stray_listener_packet_never_reaches_the_internet() {
        let mut nat = Nat::new(LISTENER);
        let mut stray = tcp_frame(&format!("192.168.1.5:{LISTENER}"), "93.184.216.34:50000", ACK, &[]);
        assert_eq!(step(&mut nat, &mut stray, Instant::now(), true), Verdict::Drop);
    }

    #[test]
    fn a_stranger_connecting_to_the_listener_is_not_claimed() {
        let mut nat = Nat::new(LISTENER);
        let mut syn = tcp_frame("192.168.1.5:50000", "93.184.216.34:443", SYN, &[]);
        step(&mut nat, &mut syn, Instant::now(), true);
        assert_eq!(nat.claim("203.0.113.9:50000".parse().unwrap()), None, "right port, wrong address");
        assert_eq!(nat.claim("93.184.216.34:50009".parse().unwrap()), None, "unknown port");
    }

    #[test]
    fn entries_linger_for_closing_packets_then_go() {
        let mut nat = Nat::new(LISTENER);
        let start = Instant::now();
        let mut syn = tcp_frame("192.168.1.5:50000", "93.184.216.34:443", SYN, &[]);
        step(&mut nat, &mut syn, start, true);
        let peer = "93.184.216.34:50000".parse().unwrap();
        nat.claim(peer);
        nat.release(peer, start);

        let mut fin = tcp_frame("192.168.1.5:50000", "93.184.216.34:443", ACK, &[]);
        assert_eq!(step(&mut nat, &mut fin, start + Duration::from_secs(5), false), Verdict::TurnAround);
        nat.sweep(start + Duration::from_secs(29));
        assert_eq!(nat.len(), 1);
        nat.sweep(start + Duration::from_secs(31));
        assert!(nat.is_empty());
    }

    #[test]
    fn a_reused_port_starts_a_fresh_connection() {
        let mut nat = Nat::new(LISTENER);
        let now = Instant::now();
        let mut first = tcp_frame("192.168.1.5:50000", "93.184.216.34:443", SYN, &[]);
        step(&mut nat, &mut first, now, true);
        let peer = "93.184.216.34:50000".parse().unwrap();
        nat.claim(peer);
        nat.release(peer, now);

        let mut second = tcp_frame("192.168.1.5:50000", "1.1.1.1:80", SYN, &[]);
        assert_eq!(step(&mut nat, &mut second, now, true), Verdict::TurnAround);
        assert_eq!(nat.claim("1.1.1.1:50000".parse().unwrap()), Some("1.1.1.1:80".parse().unwrap()));
        assert_eq!(nat.len(), 1);
    }

    #[test]
    fn an_unclaimed_entry_is_dropped_after_a_minute() {
        let mut nat = Nat::new(LISTENER);
        let start = Instant::now();
        let mut syn = tcp_frame("192.168.1.5:50000", "93.184.216.34:443", SYN, &[]);
        step(&mut nat, &mut syn, start, true);
        nat.sweep(start + Duration::from_secs(59));
        assert_eq!(nat.len(), 1);
        nat.sweep(start + Duration::from_secs(61));
        assert!(nat.is_empty());
    }

    #[test]
    fn two_phase_outgoing_handles_all_cases() {
        let mut nat = Nat::new(LISTENER);
        let start = Instant::now();

        // New TCP SYN asks caller to evaluate policy without modifying the frame yet.
        let mut syn = tcp_frame("192.168.1.5:50000", "93.184.216.34:443", SYN, &[]);
        let syn_before = syn.clone();
        let syn_pkt = parse_v4(&syn).unwrap();
        assert_eq!(nat.outgoing(&mut syn, &syn_pkt), Outgoing::NewConnection);
        assert_eq!(syn, syn_before, "phase 1 must not rewrite frame before takeover is confirmed");
        assert!(nat.is_empty());

        // Phase 2 inserts the flow and rewrites the frame.
        assert_eq!(nat.take_over(&mut syn, &syn_pkt, start), Verdict::TurnAround);
        assert_eq!(nat.len(), 1);
        assert_eq!(parse_v4(&syn).unwrap().destination.port(), LISTENER);

        // Retransmitted SYN for an active flow is decided immediately in Phase 1.
        let mut resyn = tcp_frame("192.168.1.5:50000", "93.184.216.34:443", SYN, &[]);
        let resyn_pkt = parse_v4(&resyn).unwrap();
        assert_eq!(nat.outgoing(&mut resyn, &resyn_pkt), Outgoing::Decided(Verdict::TurnAround));

        // Existing flow data packet is decided in Phase 1.
        let mut data = tcp_frame("192.168.1.5:50000", "93.184.216.34:443", ACK, b"hi");
        let data_pkt = parse_v4(&data).unwrap();
        assert_eq!(nat.outgoing(&mut data, &data_pkt), Outgoing::Decided(Verdict::TurnAround));

        // Listener reply is decided in Phase 1.
        let mut reply = tcp_frame(&format!("192.168.1.5:{LISTENER}"), "93.184.216.34:50000", SYN | ACK, &[]);
        let reply_pkt = parse_v4(&reply).unwrap();
        assert_eq!(nat.outgoing(&mut reply, &reply_pkt), Outgoing::Decided(Verdict::TurnAround));
        assert_eq!(parse_v4(&reply).unwrap().source, "93.184.216.34:443".parse().unwrap());

        // Stray listener reply is dropped in Phase 1.
        let mut stray = tcp_frame(&format!("192.168.1.5:{LISTENER}"), "93.184.216.34:59999", ACK, &[]);
        let stray_pkt = parse_v4(&stray).unwrap();
        assert_eq!(nat.outgoing(&mut stray, &stray_pkt), Outgoing::Decided(Verdict::Drop));

        // After release, closing non-SYN packets still turn around in Phase 1 while lingering.
        let peer = "93.184.216.34:50000".parse().unwrap();
        assert_eq!(nat.claim(peer), Some("93.184.216.34:443".parse().unwrap()));
        nat.release(peer, start);
        let mut fin = tcp_frame("192.168.1.5:50000", "93.184.216.34:443", ACK, &[]);
        let fin_pkt = parse_v4(&fin).unwrap();
        assert_eq!(nat.outgoing(&mut fin, &fin_pkt), Outgoing::Decided(Verdict::TurnAround));

        // A new SYN reusing the lingering port evicts the old entry in Phase 1 even if declined.
        let mut reused = tcp_frame("192.168.1.5:50000", "93.184.216.34:443", SYN, &[]);
        let reused_before = reused.clone();
        let reused_pkt = parse_v4(&reused).unwrap();
        assert_eq!(nat.outgoing(&mut reused, &reused_pkt), Outgoing::NewConnection);
        assert!(nat.is_empty(), "lingering entry must be evicted when port is reused");
        assert_eq!(reused, reused_before, "declined takeover leaves frame untouched");

        // Reusing an active port for a different destination also evicts in Phase 1 and asks policy.
        let mut active = tcp_frame("192.168.1.5:50001", "93.184.216.34:443", SYN, &[]);
        let active_pkt = parse_v4(&active).unwrap();
        assert_eq!(nat.outgoing(&mut active, &active_pkt), Outgoing::NewConnection);
        assert_eq!(nat.take_over(&mut active, &active_pkt, start), Verdict::TurnAround);

        let mut new_dest = tcp_frame("192.168.1.5:50001", "1.1.1.1:80", SYN, &[]);
        let new_dest_pkt = parse_v4(&new_dest).unwrap();
        assert_eq!(nat.outgoing(&mut new_dest, &new_dest_pkt), Outgoing::NewConnection);
        assert!(nat.is_empty());
        assert_eq!(nat.take_over(&mut new_dest, &new_dest_pkt, start), Verdict::TurnAround);
        assert_eq!(nat.claim("1.1.1.1:50001".parse().unwrap()), Some("1.1.1.1:80".parse().unwrap()));
    }

    #[test]
    fn claim_and_release_do_not_block_during_policy_lookup() {
        use std::sync::{Arc, Mutex, mpsc};
        use std::thread;

        let nat = Arc::new(Mutex::new(Nat::new(LISTENER)));
        let now = Instant::now();

        // Seed an existing taken-over connection that a worker will claim and release.
        let mut existing = tcp_frame("192.168.1.5:41000", "93.184.216.34:443", SYN, &[]);
        assert_eq!(step(&mut nat.lock().unwrap(), &mut existing, now, true), Verdict::TurnAround);
        let existing_peer: SocketAddrV4 = "93.184.216.34:41000".parse().unwrap();

        let (start_worker_tx, start_worker_rx) = mpsc::channel();
        let (worker_done_tx, worker_done_rx) = mpsc::channel();

        let nat_worker = Arc::clone(&nat);
        let worker = thread::spawn(move || {
            start_worker_rx.recv().unwrap();
            let claimed = nat_worker.lock().unwrap().claim(existing_peer);
            assert_eq!(claimed, Some("93.184.216.34:443".parse().unwrap()));
            nat_worker.lock().unwrap().release(existing_peer, Instant::now());
            worker_done_tx.send(()).unwrap();
        });

        // Simulate packet-engine handling a new SYN with a slow policy lookup between Phase 1 and Phase 2.
        let mut new_syn = tcp_frame("192.168.1.5:51000", "1.1.1.1:443", SYN, &[]);
        let packet = parse_v4(&new_syn).unwrap();
        let outgoing = nat.lock().unwrap().outgoing(&mut new_syn, &packet);
        assert_eq!(outgoing, Outgoing::NewConnection);

        // With the NAT lock released, signal the worker and wait for it to finish claim + release.
        // If the NAT lock were still held here, this would time out / deadlock.
        start_worker_tx.send(()).unwrap();
        worker_done_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("claim and release must complete without waiting for policy lookup");

        let verdict = nat.lock().unwrap().take_over(&mut new_syn, &packet, now);
        assert_eq!(verdict, Verdict::TurnAround);
        worker.join().unwrap();

        assert_eq!(nat.lock().unwrap().claim("1.1.1.1:51000".parse().unwrap()), Some("1.1.1.1:443".parse().unwrap()));
    }
}
