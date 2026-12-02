//! Moves downloads that were already running when combining switched on.
//!
//! DualLink can only carry a connection from its first packet, so a download that started
//! earlier would stay on one link until the program reconnected. This watches the packets
//! such connections send and finds the ones busy downloading: each packet says how many
//! bytes the program has received so far, so the download speed can be read straight off
//! them. A busy one is ended as if the server had dropped it. Download programs, launchers
//! and browsers carry on from where they were by connecting again, and those new
//! connections are spread over the links.
//!
//! Quiet connections (a chat, a sign-in, a game session) are never touched. Connections that
//! started while DualLink was watching and were left alone on purpose are not either: only
//! connections first seen part-way through are considered, and the table is cleared when
//! the user's choices change so that connections a new choice covers are seen afresh.

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::time::{Duration, Instant};

/// A connection counts as a download once it receives this much within [`WINDOW`]:
/// about 2 Mbit/s.
pub const BUSY_BYTES: u32 = 512 * 1024;
/// How long one measurement lasts before it starts again from zero.
pub const WINDOW: Duration = Duration::from_secs(2);
/// How long a moved connection keeps being ended. Windows ignores a reset whose sequence
/// number is behind data that arrived after the program's packet was sent, which a fast
/// download can do. The program's packets are held back meanwhile, so the server soon stops
/// and resends, the program answers with the exact number, and the next reset is taken.
const ENDING: Duration = Duration::from_secs(5);
/// After the first connection to a server is moved, others to it may follow for this long,
/// so every connection of one download moves together...
const BATCH: Duration = Duration::from_secs(5);
/// ...and after that, none to it is moved again for this long. If the program's new
/// connections were not carried by DualLink for some reason, they are not ended over and
/// over.
const COOLDOWN: Duration = Duration::from_secs(120);
/// An entry not seen for this long is forgotten.
const IDLE: Duration = Duration::from_secs(60);
/// The most connections watched at once; beyond this, new ones are left alone.
const MAX_WATCHED: usize = 16_384;

/// A connection, by its local and remote ends.
pub type FlowKey = (SocketAddr, SocketAddr);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    /// Let the packet go as it is.
    Leave,
    /// End the connection with a reset carrying `sequence`. `first` is true the first time
    /// this connection is ended.
    End { sequence: u32, first: bool },
}

#[derive(Clone, Copy, Debug)]
enum Watch {
    /// Not a candidate: seen from its start, or not DualLink's to carry.
    Settled { seen: Instant },
    /// Being measured since `since`, when it had received `from` bytes.
    Measuring { since: Instant, from: u32, seen: Instant },
    /// Being ended until `until`.
    Ending { until: Instant, seen: Instant },
}

impl Watch {
    fn seen(&self) -> Instant {
        match *self {
            Watch::Settled { seen } | Watch::Measuring { seen, .. } | Watch::Ending { seen, .. } => seen,
        }
    }
}

#[derive(Default)]
pub struct Handover {
    flows: HashMap<FlowKey, Watch>,
    /// When moving connections to each server last began.
    batches: HashMap<IpAddr, Instant>,
}

impl Handover {
    pub fn new() -> Self {
        Handover::default()
    }

    pub fn len(&self) -> usize {
        self.flows.len()
    }

    pub fn is_empty(&self) -> bool {
        self.flows.is_empty()
    }

    /// Forgets every decision, so each running connection is looked at again. Call when the
    /// user's choices or the links in use change. Servers recently moved stay remembered.
    pub fn reconsider(&mut self) {
        self.flows.clear();
    }

    /// A connection's first packet was let through: it is never a candidate.
    pub fn opened(&mut self, key: FlowKey, now: Instant) {
        if self.flows.len() < MAX_WATCHED || self.flows.contains_key(&key) {
            self.flows.insert(key, Watch::Settled { seen: now });
        }
    }

    /// Decides one outgoing packet of a connection DualLink is not carrying. `closing` is
    /// true for a packet that ends the connection (FIN or RST). `acknowledgment` is the
    /// packet's acknowledgment number. `eligible` is asked once per connection whether it is
    /// DualLink's to carry.
    pub fn outgoing(
        &mut self,
        key: FlowKey,
        closing: bool,
        acknowledgment: u32,
        now: Instant,
        eligible: impl FnOnce() -> bool,
    ) -> Action {
        if closing {
            self.flows.remove(&key);
            return Action::Leave;
        }
        let Some(watch) = self.flows.get_mut(&key) else {
            if self.flows.len() >= MAX_WATCHED {
                return Action::Leave;
            }
            let watch = if eligible() {
                Watch::Measuring { since: now, from: acknowledgment, seen: now }
            } else {
                Watch::Settled { seen: now }
            };
            self.flows.insert(key, watch);
            return Action::Leave;
        };
        match *watch {
            Watch::Settled { .. } => {
                *watch = Watch::Settled { seen: now };
                Action::Leave
            }
            Watch::Ending { until, .. } if now < until => {
                *watch = Watch::Ending { until, seen: now };
                Action::End { sequence: acknowledgment, first: false }
            }
            Watch::Ending { .. } => {
                // It is still sending after several resets; leave it be.
                *watch = Watch::Settled { seen: now };
                Action::Leave
            }
            Watch::Measuring { since, from, .. } => {
                let received = acknowledgment.wrapping_sub(from);
                let elapsed = now.duration_since(since);
                // A count that went backwards is a reordered packet; start again.
                let restart = received > i32::MAX as u32 || (elapsed > WINDOW && received < BUSY_BYTES);
                if restart {
                    *watch = Watch::Measuring { since: now, from: acknowledgment, seen: now };
                    return Action::Leave;
                }
                if received < BUSY_BYTES {
                    *watch = Watch::Measuring { since, from, seen: now };
                    return Action::Leave;
                }
                let server = key.1.ip();
                let may_move = match self.batches.get(&server) {
                    Some(&began) => {
                        let age = now.duration_since(began);
                        age < BATCH || age >= COOLDOWN
                    }
                    None => true,
                };
                if !may_move {
                    *watch = Watch::Measuring { since: now, from: acknowledgment, seen: now };
                    return Action::Leave;
                }
                let batch = self.batches.entry(server).or_insert(now);
                if now.duration_since(*batch) >= COOLDOWN {
                    *batch = now;
                }
                *watch = Watch::Ending { until: now + ENDING, seen: now };
                Action::End { sequence: acknowledgment, first: true }
            }
        }
    }

    /// Forgets connections that have gone quiet. Call every few seconds.
    pub fn sweep(&mut self, now: Instant) {
        self.flows.retain(|_, watch| now.duration_since(watch.seen()) < IDLE);
        self.batches.retain(|_, began| now.duration_since(*began) < COOLDOWN);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(local_port: u16, server: &str) -> FlowKey {
        (SocketAddr::from(([192, 168, 1, 5], local_port)), server.parse().unwrap())
    }

    const CDN: &str = "93.184.216.34:443";
    const MS: Duration = Duration::from_millis(1);

    /// Feeds `chunks` packets, each acknowledging `step` more bytes, 10 ms apart.
    fn feed(h: &mut Handover, k: FlowKey, start: Instant, from: u32, step: u32, chunks: u32) -> (Vec<Action>, u32) {
        let mut ack = from;
        let mut actions = Vec::new();
        for i in 0..chunks {
            actions.push(h.outgoing(k, false, ack, start + MS * 10 * i, || true));
            ack = ack.wrapping_add(step);
        }
        (actions, ack)
    }

    #[test]
    fn a_busy_download_is_ended_once_it_shows_its_speed() {
        let mut h = Handover::new();
        let start = Instant::now();
        // 64 KiB every 10 ms is about 50 Mbit/s: busy after eight packets.
        let (actions, _) = feed(&mut h, key(50000, CDN), start, 1000, 64 * 1024, 12);
        let first = actions.iter().position(|a| matches!(a, Action::End { first: true, .. })).unwrap();
        assert_eq!(first, 8);
        assert_eq!(actions[first], Action::End { sequence: 1000 + 8 * 64 * 1024, first: true });
        assert!(actions[..first].iter().all(|a| *a == Action::Leave));
        // Packets after the first reset are ended too, in case one was let pass.
        assert!(matches!(actions[first + 1], Action::End { first: false, .. }));
    }

    #[test]
    fn a_quiet_connection_is_never_ended() {
        let mut h = Handover::new();
        let start = Instant::now();
        let k = key(50000, CDN);
        // A chat receiving 1 KiB every half second, for a minute.
        let mut ack = 5u32;
        for i in 0..120 {
            assert_eq!(h.outgoing(k, false, ack, start + MS * 500 * i, || true), Action::Leave);
            ack += 1024;
        }
    }

    #[test]
    fn a_connection_seen_from_its_start_is_left_alone() {
        let mut h = Handover::new();
        let start = Instant::now();
        let k = key(50000, CDN);
        h.opened(k, start);
        let (actions, _) = feed(&mut h, k, start, 0, 64 * 1024, 40);
        assert!(actions.iter().all(|a| *a == Action::Leave));
    }

    #[test]
    fn a_connection_that_is_not_ours_is_left_alone_and_asked_about_once() {
        let mut h = Handover::new();
        let start = Instant::now();
        let k = key(50000, CDN);
        let mut asked = 0;
        let mut ack = 0u32;
        for i in 0..40 {
            let action = h.outgoing(k, false, ack, start + MS * 10 * i, || {
                asked += 1;
                false
            });
            assert_eq!(action, Action::Leave);
            ack = ack.wrapping_add(64 * 1024);
        }
        assert_eq!(asked, 1);
    }

    #[test]
    fn a_change_of_choices_looks_again() {
        let mut h = Handover::new();
        let start = Instant::now();
        let k = key(50000, CDN);
        h.outgoing(k, false, 0, start, || false);
        h.reconsider();
        let (actions, _) = feed(&mut h, k, start + MS * 10, 0, 64 * 1024, 12);
        assert!(actions.iter().any(|a| matches!(a, Action::End { first: true, .. })));
    }

    #[test]
    fn a_slow_start_is_measured_again_and_caught_when_it_speeds_up() {
        let mut h = Handover::new();
        let start = Instant::now();
        let k = key(50000, CDN);
        // Slow for three seconds, then fast.
        let (_, ack) = feed(&mut h, k, start, 0, 100, 300);
        let (actions, _) = feed(&mut h, k, start + Duration::from_secs(3), ack, 64 * 1024, 12);
        assert!(actions.iter().any(|a| matches!(a, Action::End { first: true, .. })));
    }

    #[test]
    fn the_count_wrapping_round_is_still_a_download() {
        let mut h = Handover::new();
        let (actions, _) = feed(&mut h, key(50000, CDN), Instant::now(), u32::MAX - 100_000, 64 * 1024, 12);
        assert!(actions.iter().any(|a| matches!(a, Action::End { first: true, .. })));
    }

    #[test]
    fn every_connection_of_one_download_moves_together_then_the_server_rests() {
        let mut h = Handover::new();
        let start = Instant::now();
        for port in 50000..50008 {
            let (actions, _) = feed(&mut h, key(port, CDN), start, 0, 64 * 1024, 12);
            assert!(actions.iter().any(|a| matches!(a, Action::End { first: true, .. })), "port {port}");
        }
        // Ten seconds later another busy connection to the same server appears: it must not
        // be ended, in case the program's new connections are not being carried.
        let later = start + Duration::from_secs(10);
        let (actions, _) = feed(&mut h, key(50100, CDN), later, 0, 64 * 1024, 40);
        assert!(actions.iter().all(|a| *a == Action::Leave));
        // Once the rest is over, it may move.
        let much_later = start + COOLDOWN + Duration::from_secs(1);
        h.sweep(much_later);
        let (actions, _) = feed(&mut h, key(50101, CDN), much_later, 0, 64 * 1024, 12);
        assert!(actions.iter().any(|a| matches!(a, Action::End { first: true, .. })));
    }

    #[test]
    fn an_ended_connection_that_keeps_sending_is_given_up_on() {
        let mut h = Handover::new();
        let start = Instant::now();
        let k = key(50000, CDN);
        let (_, ack) = feed(&mut h, k, start, 0, 64 * 1024, 12);
        let after = start + ENDING + Duration::from_secs(1);
        assert_eq!(h.outgoing(k, false, ack, after, || true), Action::Leave);
        let (actions, _) = feed(&mut h, k, after, ack, 64 * 1024, 40);
        assert!(actions.iter().all(|a| *a == Action::Leave));
    }

    #[test]
    fn closing_and_idle_connections_are_forgotten() {
        let mut h = Handover::new();
        let start = Instant::now();
        h.outgoing(key(50000, CDN), false, 0, start, || true);
        h.outgoing(key(50001, CDN), false, 0, start, || true);
        assert_eq!(h.outgoing(key(50000, CDN), true, 0, start, || true), Action::Leave);
        assert_eq!(h.len(), 1);
        h.sweep(start + IDLE + MS);
        assert!(h.is_empty());
    }
}
