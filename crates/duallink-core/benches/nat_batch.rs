//! Microbenchmark comparing per-packet `Mutex<Nat>` locking against batched locking
//! on a fixed IPv4 TCP packet stream.

use duallink_core::nat::{Nat, Verdict};
use duallink_core::packet::{self, ACK, SYN, TCP};
use std::hint::black_box;
use std::net::SocketAddrV4;
use std::sync::Mutex;
use std::time::Instant;

const LISTENER_PORT: u16 = 40000;
const BATCH_SIZE: usize = 64;
const STREAM_LEN: usize = 4096;
const DEFAULT_ROUNDS: usize = 50;

fn tcp4_frame(source: SocketAddrV4, destination: SocketAddrV4, flags: u8, payload: &[u8]) -> Vec<u8> {
    let mut frame = vec![0u8; 14 + 20 + 20 + payload.len()];
    frame[..6].copy_from_slice(&[0xAA; 6]);
    frame[6..12].copy_from_slice(&[0xBB; 6]);
    frame[12..14].copy_from_slice(&[0x08, 0x00]);
    frame[14] = 0x45;
    let total = (40 + payload.len()) as u16;
    frame[16..18].copy_from_slice(&total.to_be_bytes());
    frame[22] = 128;
    frame[23] = TCP;
    frame[26..30].copy_from_slice(&source.ip().octets());
    frame[30..34].copy_from_slice(&destination.ip().octets());
    frame[34..36].copy_from_slice(&source.port().to_be_bytes());
    frame[36..38].copy_from_slice(&destination.port().to_be_bytes());
    frame[46] = 5 << 4;
    frame[47] = flags;
    frame[54..].copy_from_slice(payload);
    frame
}

fn setup_nat_and_stream() -> (Mutex<Nat>, Vec<Vec<u8>>) {
    let mut nat = Nat::new(LISTENER_PORT);
    let now = Instant::now();
    let local_ip = [192, 168, 1, 5];
    let remote_ip = [93, 184, 216, 34];

    // Seed 8 established flows (mirroring `iperf3 -P 8`).
    for i in 0..8u16 {
        let src = SocketAddrV4::new(local_ip.into(), 50000 + i);
        let dst = SocketAddrV4::new(remote_ip.into(), 443);
        let mut syn = tcp4_frame(src, dst, SYN, &[]);
        let v4 = packet::parse_v4(&syn).unwrap();
        assert_eq!(nat.outgoing(&mut syn, &v4, now, |_| true), Verdict::TurnAround);
        let peer = SocketAddrV4::new(remote_ip.into(), 50000 + i);
        assert_eq!(nat.claim(peer), Some(dst));
    }

    // Build a fixed stream of app-to-listener ACKs, listener-to-app replies, and bypassed packets.
    let payload = [0x42u8; 64];
    let mut stream = Vec::with_capacity(STREAM_LEN);
    for i in 0..STREAM_LEN {
        let flow = (i % 8) as u16;
        let frame = match i % 4 {
            0 | 1 => tcp4_frame(
                SocketAddrV4::new(local_ip.into(), 50000 + flow),
                SocketAddrV4::new(remote_ip.into(), 443),
                ACK,
                &payload,
            ),
            2 => tcp4_frame(
                SocketAddrV4::new(local_ip.into(), LISTENER_PORT),
                SocketAddrV4::new(remote_ip.into(), 50000 + flow),
                ACK,
                &payload,
            ),
            _ => tcp4_frame(
                SocketAddrV4::new(local_ip.into(), 60000 + flow),
                SocketAddrV4::new(remote_ip.into(), 443),
                ACK,
                &payload,
            ),
        };
        stream.push(frame);
    }

    (Mutex::new(nat), stream)
}

fn run_per_packet(nat: &Mutex<Nat>, template: &[Vec<u8>], work: &mut [Vec<u8>], rounds: usize) -> (u64, u64, f64) {
    let mut turned = 0u64;
    let mut passed = 0u64;
    let start = Instant::now();
    for _ in 0..rounds {
        for (dst, src) in work.iter_mut().zip(template.iter()) {
            dst.copy_from_slice(src);
        }
        for frame in work.iter_mut() {
            let now = Instant::now();
            let v4 = packet::parse_v4(frame).unwrap();
            let verdict = nat.lock().unwrap().outgoing(frame, &v4, now, |_| false);
            match black_box(verdict) {
                Verdict::TurnAround => turned += 1,
                Verdict::Pass => passed += 1,
                Verdict::Drop => {}
            }
        }
    }
    let elapsed = start.elapsed().as_secs_f64();
    (turned, passed, elapsed)
}

fn run_batched(nat: &Mutex<Nat>, template: &[Vec<u8>], work: &mut [Vec<u8>], rounds: usize) -> (u64, u64, f64) {
    let mut turned = 0u64;
    let mut passed = 0u64;
    let mut parsed = Vec::with_capacity(BATCH_SIZE);
    let start = Instant::now();
    for _ in 0..rounds {
        for (dst, src) in work.iter_mut().zip(template.iter()) {
            dst.copy_from_slice(src);
        }
        for chunk in work.chunks_mut(BATCH_SIZE) {
            let now = Instant::now();
            parsed.clear();
            for (i, frame) in chunk.iter().enumerate() {
                parsed.push((i, packet::parse_v4(frame).unwrap()));
            }
            let mut guard = nat.lock().unwrap();
            for &(i, ref v4) in &parsed {
                let verdict = guard.outgoing(&mut chunk[i], v4, now, |_| false);
                match black_box(verdict) {
                    Verdict::TurnAround => turned += 1,
                    Verdict::Pass => passed += 1,
                    Verdict::Drop => {}
                }
            }
        }
    }
    let elapsed = start.elapsed().as_secs_f64();
    (turned, passed, elapsed)
}

fn main() {
    let rounds = std::env::var("NAT_BENCH_ROUNDS")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
        .filter(|&r| r > 0)
        .unwrap_or(DEFAULT_ROUNDS);

    let (nat, template) = setup_nat_and_stream();
    let mut work = template.clone();
    let total_packets = (STREAM_LEN * rounds) as f64;

    let (base_turn, base_pass, base_secs) = run_per_packet(&nat, &template, &mut work, rounds);
    let (batch_turn, batch_pass, batch_secs) = run_batched(&nat, &template, &mut work, rounds);

    assert_eq!(base_turn, batch_turn, "TurnAround count must match");
    assert_eq!(base_pass, batch_pass, "Pass count must match");

    let base_pps = total_packets / base_secs;
    let batch_pps = total_packets / batch_secs;
    let speedup = batch_pps / base_pps;

    println!(
        "nat_batch ({} packets, batch_size={}):\n  per-packet lock: {:.0} PPS ({:.4}s)\n  batched lock:    {:.0} PPS ({:.4}s)\n  speedup:         {:.2}x",
        STREAM_LEN * rounds,
        BATCH_SIZE,
        base_pps,
        base_secs,
        batch_pps,
        batch_secs,
        speedup
    );
}
