//! DualLink's icon in the notification area. Clicking it opens the window. Right-clicking shows
//! what DualLink is doing and lets the main choices be made from there: combining on or off,
//! how traffic is spread, and which connections are used, each with its own colour.
//!
//! The icon is in colour while combining and grey while not, and its tooltip says how fast.
//! The menu is brought up to date whenever a report arrives from the service, on the thread
//! that owns the icon, and items are only touched when what they show has changed.

use crate::state::Ui;
use crate::theme::LINKS_DARK;
use crate::view::{link_title, mbps};
use duallink_core::{EngineState, Mode};
use rune::AppHandle;
use std::cell::RefCell;
use tray_icon::menu::{CheckMenuItem, IconMenuItem, IsMenuItem, Menu, MenuEvent, MenuItem, PredefinedMenuItem, Submenu};
use tray_icon::{MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};

const MODES: [(Mode, &str, &str); 3] = [(Mode::Smart, "mode:smart", "Smart"), (Mode::Balanced, "mode:even", "Even"), (Mode::Backup, "mode:backup", "Backup")];
/// Where the connections start in the menu: after the status, a rule, combining, spreading
/// and another rule.
const LINKS_AT: usize = 5;

/// What the menu and icon show, worked out from the window's state.
#[derive(Clone, Default, PartialEq)]
struct Shown {
    combining: bool,
    status: String,
    reachable: bool,
    enabled: bool,
    mode: Mode,
    /// Per connection: its id, its line in the menu, whether it is used, and its colour.
    links: Vec<(String, String, bool, usize)>,
}

impl Shown {
    fn of(s: &Ui) -> Shown {
        let reachable = s.offline.is_none();
        let state = s.state();
        let combining = reachable && state == EngineState::On;
        let status = if !reachable {
            "DualLink's service isn't running".to_string()
        } else {
            match state {
                EngineState::On => format!("Combining  ·  {} Mbps", mbps(s.total().down)),
                EngineState::Starting => "Starting…".into(),
                EngineState::NoLinks => "Waiting for a connection".into(),
                EngineState::Failed => "Combining couldn't start".into(),
                EngineState::Off => "Not combining".into(),
            }
        };
        let links = s
            .ordered()
            .iter()
            .enumerate()
            .map(|(index, link)| {
                let used = s.config.choice(&link.info.id).enabled;
                let detail = if !used {
                    "Not used".to_string()
                } else if combining && !link.healthy {
                    "Not responding".to_string()
                } else if combining {
                    format!("{} Mbps", mbps(s.speeds.get(&link.info.id).map_or(0.0, |v| v.down)))
                } else {
                    link.info.kind.label().to_string()
                };
                (link.info.id.clone(), format!("{}\t{detail}", link_title(&link.info)), used, index)
            })
            .collect();
        Shown { combining, status, reachable, enabled: s.config.enabled, mode: s.config.mode, links }
    }

    fn tooltip(&self) -> String {
        format!("DualLink  ·  {}", self.status)
    }
}

struct Tray {
    icon: TrayIcon,
    menu: Menu,
    status: IconMenuItem,
    combine: CheckMenuItem,
    spread: Submenu,
    modes: Vec<(Mode, CheckMenuItem)>,
    links: Vec<IconMenuItem>,
    rule: PredefinedMenuItem,
    shown: Shown,
}

thread_local! {
    static TRAY: RefCell<Option<Tray>> = const { RefCell::new(None) };
}

/// Puts the icon in the notification area for as long as the thread lives. Call on the thread
/// that runs the window's event loop.
pub fn install(app: AppHandle<Ui>) -> bool {
    let status = IconMenuItem::with_id("open", "Not combining", true, Some(menu_mark(false)), None);
    let combine = CheckMenuItem::with_id("combine", "Combine connections", true, false, None);
    let modes: Vec<(Mode, CheckMenuItem)> =
        MODES.iter().map(|(mode, id, name)| (*mode, CheckMenuItem::with_id(*id, *name, true, false, None))).collect();
    let spread = Submenu::new("Spread traffic", true);
    for (_, item) in &modes {
        if spread.append(item).is_err() {
            return false;
        }
    }
    let rule = PredefinedMenuItem::separator();
    let quit = MenuItem::with_id("quit", "Quit DualLink", true, None);
    let menu = Menu::new();
    if menu
        .append_items(&[&status, &PredefinedMenuItem::separator(), &combine, &spread, &PredefinedMenuItem::separator(), &quit])
        .is_err()
    {
        return false;
    }

    let on_menu = app.clone();
    MenuEvent::set_event_handler(Some(std::sync::Arc::new(move |event: MenuEvent| {
        let id = event.id.0.clone();
        if id == "open" {
            on_menu.open();
        } else if id == "quit" {
            on_menu.quit();
        } else if id == "combine" {
            on_menu.update(|s: &mut Ui, _| {
                s.config.enabled = !s.config.enabled;
                s.send();
                refresh(s);
            });
        } else if let Some((mode, _, _)) = MODES.iter().find(|(_, key, _)| *key == id) {
            let mode = *mode;
            on_menu.update(move |s: &mut Ui, _| {
                if s.config.mode != mode {
                    s.config.mode = mode;
                    s.send();
                }
                refresh(s);
            });
        } else if let Some(link) = id.strip_prefix("link:") {
            let link = link.to_string();
            on_menu.update(move |s: &mut Ui, _| {
                s.edit_link(&link, |c| c.enabled = !c.enabled);
                refresh(s);
            });
        }
    })));
    TrayIconEvent::set_event_handler(Some(move |event: TrayIconEvent| {
        if let TrayIconEvent::Click { button: MouseButton::Left, button_state: MouseButtonState::Up, .. } = event {
            app.open();
        }
    }));

    let Ok(icon) = TrayIconBuilder::new()
        .with_tooltip("DualLink")
        .with_icon(tray_mark(false))
        .with_menu(Box::new(menu.clone()))
        .build()
    else {
        return false;
    };
    TRAY.with(|tray| {
        *tray.borrow_mut() = Some(Tray { icon, menu, status, combine, spread, modes, links: Vec::new(), rule, shown: Shown::default() })
    });
    true
}

/// Brings the icon and its menu up to date with the window's state. Does nothing off the
/// icon's thread or before it is installed.
pub fn refresh(s: &Ui) {
    TRAY.with(|tray| {
        let mut tray = tray.borrow_mut();
        let Some(tray) = tray.as_mut() else { return };
        let next = Shown::of(s);
        if next == tray.shown {
            return;
        }
        let was = std::mem::replace(&mut tray.shown, next.clone());
        // Called every time so a check item never keeps the tick Windows gave it on a click
        // that the state then didn't follow.
        tray.combine.set_checked(next.enabled);
        tray.combine.set_enabled(next.reachable);
        for (mode, item) in &tray.modes {
            item.set_checked(*mode == next.mode);
        }
        tray.spread.set_enabled(next.reachable);
        if was.mode != next.mode || was == Shown::default() {
            let name = MODES.iter().find(|(mode, _, _)| *mode == next.mode).map_or("", |(_, _, name)| *name);
            tray.spread.set_text(format!("Spread traffic\t{name}"));
        }
        if was.status != next.status {
            tray.status.set_text(&next.status);
            let _ = tray.icon.set_tooltip(Some(next.tooltip()));
        }
        if was.combining != next.combining || was == Shown::default() {
            tray.status.set_icon(Some(menu_mark(next.combining)));
            let _ = tray.icon.set_icon(Some(tray_mark(next.combining)));
        }
        let same_links = was.links.len() == next.links.len() && was.links.iter().zip(&next.links).all(|(a, b)| a.0 == b.0);
        if same_links {
            for ((old, new), item) in was.links.iter().zip(&next.links).zip(&tray.links) {
                if old.1 != new.1 {
                    item.set_text(&new.1);
                }
                if old.2 != new.2 {
                    item.set_icon(Some(dot(new.3, new.2)));
                }
                item.set_enabled(next.reachable);
            }
            return;
        }
        // The connections changed: take the old lines out and put the new ones in.
        for item in tray.links.drain(..) {
            let _ = tray.menu.remove(&item);
        }
        let _ = tray.menu.remove(&tray.rule);
        for (offset, (id, text, used, colour)) in next.links.iter().enumerate() {
            let item = IconMenuItem::with_id(format!("link:{id}"), text, next.reachable, Some(dot(*colour, *used)), None);
            let _ = tray.menu.insert(&item, LINKS_AT + offset);
            tray.links.push(item);
        }
        if !tray.links.is_empty() {
            let _ = tray.menu.insert(&tray.rule as &dyn IsMenuItem, LINKS_AT + tray.links.len());
        }
    });
}

fn rgb(hex: &str) -> [f32; 3] {
    let value = u32::from_str_radix(hex.trim_start_matches('#'), 16).unwrap_or(0x808080);
    [(value >> 16 & 255) as f32, (value >> 8 & 255) as f32, (value & 255) as f32]
}

/// A square RGBA picture, `size` pixels a side, drawn by `paint` from layers laid one over
/// another. Each layer gives a colour and how much of the pixel it covers.
fn picture(size: u32, units: f32, paint: impl Fn([f32; 2], f32) -> Vec<([f32; 3], f32)>) -> Vec<u8> {
    let pixel = units / size as f32;
    let mut out = Vec::with_capacity((size * size * 4) as usize);
    for y in 0..size {
        for x in 0..size {
            let p = [(x as f32 + 0.5) * pixel, (y as f32 + 0.5) * pixel];
            let (mut colour, mut alpha) = ([0.0f32; 3], 0.0f32);
            for (c, cover) in paint(p, pixel) {
                let a = cover.clamp(0.0, 1.0);
                // Straight-alpha "over".
                let total = a + alpha * (1.0 - a);
                if total > 0.0 {
                    for k in 0..3 {
                        colour[k] = (c[k] * a + colour[k] * alpha * (1.0 - a)) / total;
                    }
                }
                alpha = total;
            }
            out.extend([colour[0] as u8, colour[1] as u8, colour[2] as u8, (alpha * 255.0).round() as u8]);
        }
    }
    out
}

fn distance_to_path(p: [f32; 2], points: &[[f32; 2]]) -> f32 {
    points
        .windows(2)
        .map(|pair| {
            let (a, b) = (pair[0], pair[1]);
            let (ab, ap) = ([b[0] - a[0], b[1] - a[1]], [p[0] - a[0], p[1] - a[1]]);
            let t = ((ap[0] * ab[0] + ap[1] * ab[1]) / (ab[0] * ab[0] + ab[1] * ab[1]).max(1e-6)).clamp(0.0, 1.0);
            ((ap[0] - ab[0] * t).powi(2) + (ap[1] - ab[1] * t).powi(2)).sqrt()
        })
        .fold(f32::MAX, f32::min)
}

fn curve(from: [f32; 2], c1: [f32; 2], c2: [f32; 2], to: [f32; 2]) -> Vec<[f32; 2]> {
    (0..=24)
        .map(|k| {
            let t = k as f32 / 24.0;
            let u = 1.0 - t;
            let w = [u * u * u, 3.0 * u * u * t, 3.0 * u * t * t, t * t * t];
            [
                w[0] * from[0] + w[1] * c1[0] + w[2] * c2[0] + w[3] * to[0],
                w[0] * from[1] + w[1] * c1[1] + w[2] * c2[1] + w[3] * to[1],
            ]
        })
        .collect()
}

/// DualLink's mark: two paths meeting and running on as one, on its dark tile. In colour while
/// combining; grey otherwise.
fn mark(size: u32, on: bool) -> Vec<u8> {
    let upper = curve([10.0, 14.0], [19.0, 14.0], [19.0, 24.0], [27.0, 24.0]);
    let lower = curve([10.0, 34.0], [19.0, 34.0], [19.0, 24.0], [27.0, 24.0]);
    let onward = [[27.0, 24.0], [38.0, 24.0]];
    let (first, second, out, knot) = if on {
        (rgb("#48caff"), rgb("#ffb145"), rgb("#c6ecff"), rgb("#f1f8ff"))
    } else {
        (rgb("#6f7787"), rgb("#6f7787"), rgb("#8d95a5"), rgb("#a3abbb"))
    };
    let tile = if on { rgb("#121829") } else { rgb("#1a1c22") };
    picture(size, 48.0, |p, px| {
        let stroke = |path: &[[f32; 2]]| ((2.75 - distance_to_path(p, path)) / px + 0.5).clamp(0.0, 1.0);
        // The tile: a 44-unit square with 10-unit corners.
        let q = [(p[0] - 24.0).abs() - 12.0, (p[1] - 24.0).abs() - 12.0];
        let outside = (q[0].max(0.0).powi(2) + q[1].max(0.0).powi(2)).sqrt() + q[0].max(q[1]).min(0.0) - 10.0;
        let dot = ((p[0] - 27.0).powi(2) + (p[1] - 24.0).powi(2)).sqrt();
        vec![
            (tile, (-outside / px + 0.5).clamp(0.0, 1.0)),
            (first, stroke(&upper)),
            (second, stroke(&lower)),
            (out, stroke(&onward)),
            (knot, ((2.25 - dot) / px + 0.5).clamp(0.0, 1.0)),
        ]
    })
}

fn tray_mark(on: bool) -> tray_icon::Icon {
    tray_icon::Icon::from_rgba(mark(32, on), 32, 32).expect("the mark is 32 by 32")
}

fn menu_mark(on: bool) -> tray_icon::menu::Icon {
    tray_icon::menu::Icon::from_rgba(mark(16, on), 16, 16).expect("the mark is 16 by 16")
}

/// A connection's colour as a dot while it is used, and as a ring while it isn't.
fn dot(colour: usize, used: bool) -> tray_icon::menu::Icon {
    let c = rgb(LINKS_DARK[colour % LINKS_DARK.len()]);
    let rgba = picture(16, 16.0, |p, px| {
        let d = ((p[0] - 8.0).powi(2) + (p[1] - 8.0).powi(2)).sqrt();
        let cover = if used { (5.0 - d) / px + 0.5 } else { (0.85 - (d - 4.4).abs()) / px + 0.5 };
        vec![(c, cover.clamp(0.0, 1.0))]
    });
    tray_icon::menu::Icon::from_rgba(rgba, 16, 16).expect("the dot is 16 by 16")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_mark_is_opaque_inside_its_tile_and_clear_at_its_corners() {
        let rgba = mark(32, true);
        assert_eq!(rgba.len(), 32 * 32 * 4);
        assert_eq!(rgba[3], 0, "corner is see-through");
        let centre = (16 * 32 + 16) * 4;
        assert_eq!(rgba[centre + 3], 255);
    }

    #[test]
    fn a_used_connection_is_a_dot_and_an_unused_one_a_ring() {
        let alpha_at_centre = |used| {
            let c = rgb(LINKS_DARK[0]);
            let rgba = picture(16, 16.0, |p, px| {
                let d = ((p[0] - 8.0).powi(2) + (p[1] - 8.0).powi(2)).sqrt();
                let cover = if used { (5.0 - d) / px + 0.5 } else { (0.85 - (d - 4.4).abs()) / px + 0.5 };
                vec![(c, cover.clamp(0.0, 1.0))]
            });
            rgba[(8 * 16 + 8) * 4 + 3]
        };
        assert_eq!(alpha_at_centre(true), 255);
        assert_eq!(alpha_at_centre(false), 0);
    }
}
