//! What moves in the picture: how strongly each connection's line is lit, and where its
//! packets are.
//!
//! A thread steps both about 60 times a second and hands them to the picture's shader
//! directly, so the window's layout never rebuilds for the motion. Each line's level eases
//! towards the connection's measured speed rather than jumping once a second. Values are only
//! written when they change, so with nothing flowing the window can rest.

use rune::Live;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// How many connections the picture draws; the shader takes their values four to a slot.
pub const SHOWN: usize = 8;
/// How quickly a line's level follows its speed: most of the way in about a third of a second.
const EASE: f32 = 6.0;

#[derive(Clone)]
pub struct Flow {
    /// Each connection's speed as a fraction of the session's busiest moment, eased.
    pub levels: [Live<[f32; 4]>; 2],
    /// How far each connection's packets have travelled, in trips along the line, 0 to 1.
    pub phases: [Live<[f32; 4]>; 2],
    targets: Arc<Mutex<[f32; SHOWN]>>,
    moving: Arc<AtomicBool>,
    running: Arc<AtomicBool>,
}

impl Default for Flow {
    fn default() -> Self {
        Flow {
            levels: [Live::new([0.0; 4]), Live::new([0.0; 4])],
            phases: [Live::new([0.0; 4]), Live::new([0.0; 4])],
            targets: Arc::new(Mutex::new([0.0; SHOWN])),
            moving: Arc::new(AtomicBool::new(false)),
            running: Arc::new(AtomicBool::new(false)),
        }
    }
}

/// Trips along the line per second at a level: a busier connection's packets travel faster.
fn rate(level: f32) -> f32 {
    if level < 0.01 { 0.0 } else { 0.18 + 0.7 * level }
}

/// One step of the motion: levels ease towards their targets and, while `moving`, packets
/// advance. Returns whether anything changed.
fn step(levels: &mut [f32; SHOWN], phases: &mut [f32; SHOWN], targets: &[f32; SHOWN], moving: bool, dt: f32) -> bool {
    let mut changed = false;
    let pull = 1.0 - (-EASE * dt).exp();
    for i in 0..SHOWN {
        let before = levels[i];
        levels[i] += (targets[i] - levels[i]) * pull;
        if (levels[i] - targets[i]).abs() < 0.002 {
            levels[i] = targets[i];
        }
        changed |= levels[i] != before;
        let advance = if moving { rate(levels[i]) * dt } else { 0.0 };
        if advance > 0.0 {
            phases[i] = (phases[i] + advance).fract();
            changed = true;
        }
    }
    changed
}

impl Flow {
    /// Sets where each connection's line should settle: its speed as a fraction of the
    /// session's busiest moment, in the order shown. `moving` is false while combining is off
    /// or Windows asks for less motion; packets then hold still.
    pub fn set_levels(&self, levels: &[f32], moving: bool) {
        let mut targets = self.targets.lock().unwrap();
        for (index, target) in targets.iter_mut().enumerate() {
            *target = levels.get(index).copied().unwrap_or(0.0).clamp(0.0, 1.0);
        }
        self.moving.store(moving, Ordering::Relaxed);
    }

    /// Starts the thread that moves the picture. Calling it again does nothing.
    pub fn start(&self) {
        if self.running.swap(true, Ordering::SeqCst) {
            return;
        }
        let flow = self.clone();
        std::thread::spawn(move || {
            let (mut levels, mut phases) = ([0.0f32; SHOWN], [0.0f32; SHOWN]);
            let mut last = Instant::now();
            loop {
                std::thread::sleep(Duration::from_millis(16));
                let now = Instant::now();
                let dt = now.duration_since(last).as_secs_f32().min(0.1);
                last = now;
                let targets = *flow.targets.lock().unwrap();
                let moving = flow.moving.load(Ordering::Relaxed);
                if step(&mut levels, &mut phases, &targets, moving, dt) {
                    for half in 0..2 {
                        let at = half * 4;
                        flow.levels[half].set([levels[at], levels[at + 1], levels[at + 2], levels[at + 3]]);
                        flow.phases[half].set([phases[at], phases[at + 1], phases[at + 2], phases[at + 3]]);
                    }
                }
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn levels_ease_towards_the_speed_and_settle() {
        let (mut levels, mut phases) = ([0.0; SHOWN], [0.0; SHOWN]);
        let mut targets = [0.0; SHOWN];
        targets[0] = 0.8;
        step(&mut levels, &mut phases, &targets, true, 0.016);
        assert!(levels[0] > 0.0 && levels[0] < 0.2, "eases, doesn't jump: {}", levels[0]);
        for _ in 0..120 {
            step(&mut levels, &mut phases, &targets, true, 0.016);
        }
        assert_eq!(levels[0], 0.8);
    }

    #[test]
    fn busier_packets_travel_faster_and_idle_ones_stay() {
        let (mut levels, mut phases) = ([0.0; SHOWN], [0.0; SHOWN]);
        levels[0] = 0.9;
        levels[1] = 0.2;
        let targets = levels;
        step(&mut levels, &mut phases, &targets, true, 0.05);
        assert!(phases[0] > phases[1] && phases[1] > 0.0 && phases[2] == 0.0);
    }

    #[test]
    fn nothing_changes_at_rest_so_the_window_can_idle() {
        let (mut levels, mut phases) = ([0.0; SHOWN], [0.0; SHOWN]);
        assert!(!step(&mut levels, &mut phases, &[0.0; SHOWN], true, 0.016));
        let mut lit = [0.0; SHOWN];
        lit[0] = 0.5;
        levels = lit;
        assert!(!step(&mut levels, &mut phases, &lit, false, 0.016), "still when motion is off");
    }
}
