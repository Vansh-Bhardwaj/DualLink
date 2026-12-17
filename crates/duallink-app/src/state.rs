//! What the window shows, and how it stays in step with the service.

use crate::apps::{self, AppInfo};
use crate::client::Client;
use duallink_core::{Config, EngineState, LinkChoice, LinkStatus, Status};
use rune::Waker;
use std::collections::{HashMap, VecDeque};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::time::{Duration, SystemTime};

/// How many one-second samples the speed graph keeps.
pub const HISTORY: usize = 60;
pub const CAPS_MBPS: [u32; 9] = [0, 5, 10, 25, 50, 100, 250, 500, 1000];
const LOG_TAIL_CHUNK: usize = 16 * 1024;

/// Bytes down and up per link id, as last reported.
type Counters = HashMap<String, (u64, u64)>;

/// What the service said, tagged with the last change of ours it had seen.
pub struct Report {
    pub seen: u64,
    pub result: Result<Status, String>,
}

#[derive(Clone, Copy, Default, PartialEq)]
pub struct Speed {
    pub down: f32,
    pub up: f32,
}

/// The pages of the window.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Page {
    #[default]
    Overview,
    Programs,
    Settings,
    Activity,
}

pub struct Ui {
    pub page: Page,
    /// Whether the desktop window is currently shown (false when hidden in the tray).
    pub visible: bool,
    /// The window's width in points, for fitting the layout to it.
    pub width: f32,
    pub prefs: crate::prefs::Prefs,
    /// Whether Windows opens DualLink at sign-in.
    pub autostart: bool,
    /// The end of the service's log, newest last.
    pub log: Vec<String>,
    /// Connections this PC has, found by the window itself, shown while the service can't be reached.
    pub local: Vec<LinkStatus>,
    /// The latest report from the service; `None` until the first one arrives.
    pub status: Option<Status>,
    /// Why the service can't be reached, when it can't.
    pub offline: Option<String>,
    /// A change the service turned down.
    pub refused: Option<String>,
    /// What the user wants. Edited here first so controls answer at once, then sent.
    pub config: Config,
    /// Megabits per second through DualLink, per link id.
    pub speeds: HashMap<String, Speed>,
    /// Download speed per link for each of the last [`HISTORY`] seconds, oldest first.
    pub history: VecDeque<Vec<(String, f32)>>,
    pub peak: f32,
    pub expanded: Option<String>,
    /// Names and icons of programs, by lower-cased full path.
    pub apps: HashMap<String, AppInfo>,
    /// Programs with a window on screen, as lower-cased full paths, in the order found.
    pub open_now: Vec<String>,
    /// The travelling pulses in the picture.
    pub flow: crate::flow::Flow,
    previous: Option<(u64, Counters)>,
    sent: u64,
    last_wanted: Vec<String>,
    changes: Option<Sender<ServiceCommand>>,
    reports: Option<Receiver<Report>>,
    watch: Option<Sender<WatchEvent>>,
    app_news: Option<Receiver<AppNews>>,
}

/// Commands sent from the UI to the service-polling thread.
enum ServiceCommand {
    Apply(u64, Config),
    ToggleEnabled(u64),
    SetVisible(bool),
}

/// Which background sweeps the program-watching thread should run.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct WatchInterest {
    pub visible: bool,
    pub page: Page,
    pub offline: bool,
}

impl WatchInterest {
    pub(crate) fn should_poll_programs(self) -> bool {
        self.visible && self.page == Page::Programs
    }

    pub(crate) fn should_poll_log(self) -> bool {
        self.visible && self.page == Page::Activity
    }

    pub(crate) fn should_poll_links(self) -> bool {
        self.visible && self.offline
    }

    pub(crate) fn any_active(self) -> bool {
        self.should_poll_programs() || self.should_poll_log() || self.should_poll_links()
    }
}

/// Updates sent from the UI to the program-watching thread.
enum WatchEvent {
    Interest(WatchInterest),
    Wanted(Vec<String>),
}

/// What the program-watching thread found.
pub enum AppNews {
    Info(AppInfo),
    OpenNow(Vec<String>),
    Log(Vec<String>),
    Links(Vec<duallink_core::LinkInfo>),
}

impl Default for Ui {
    fn default() -> Self {
        Ui {
            page: Page::Overview,
            visible: true,
            width: 1000.0,
            prefs: crate::prefs::Prefs::default(),
            autostart: false,
            log: Vec::new(),
            local: Vec::new(),
            status: None,
            offline: None,
            refused: None,
            config: Config::default(),
            speeds: HashMap::new(),
            history: VecDeque::new(),
            peak: 0.0,
            expanded: None,
            apps: HashMap::new(),
            open_now: Vec::new(),
            flow: crate::flow::Flow::default(),
            previous: None,
            sent: 0,
            last_wanted: Vec::new(),
            changes: None,
            reports: None,
            watch: None,
            app_news: None,
        }
    }
}

impl Ui {
    /// Starts the thread that asks the service how things are while visible and passes on
    /// the user's changes. `wake` redraws the window when there is news.
    pub fn connect(&mut self, wake: Waker) {
        let wake2 = wake.clone();
        let (change_tx, change_rx) = mpsc::channel::<ServiceCommand>();
        let (report_tx, report_rx) = mpsc::channel();
        self.changes = Some(change_tx);
        self.reports = Some(report_rx);
        let initial_visible = self.visible;
        std::thread::spawn(move || {
            let mut client = Client::default();
            let mut seen = 0;
            let mut visible = initial_visible;
            let mut last_reported: Option<(u64, Result<Status, String>)> = None;
            let mut poll_now = initial_visible;
            loop {
                let (is_poll, result) = if poll_now {
                    poll_now = false;
                    (false, client.status())
                } else {
                    let received = if visible {
                        match change_rx.recv_timeout(Duration::from_secs(1)) {
                            Ok(cmd) => Some(cmd),
                            Err(RecvTimeoutError::Timeout) => None,
                            Err(RecvTimeoutError::Disconnected) => return,
                        }
                    } else {
                        match change_rx.recv() {
                            Ok(cmd) => Some(cmd),
                            Err(_) => return,
                        }
                    };
                    match received {
                        Some(ServiceCommand::Apply(mut change_seen, mut config)) => {
                            // Only the newest of a burst of Apply changes matters, without
                            // dropping SetVisible or ToggleEnabled commands.
                            let mut pending_cmd = None;
                            while let Ok(next) = change_rx.try_recv() {
                                match next {
                                    ServiceCommand::Apply(s, c) => {
                                        change_seen = s;
                                        config = c;
                                    }
                                    other => {
                                        pending_cmd = Some(other);
                                        break;
                                    }
                                }
                            }
                            seen = change_seen;
                            let res = client.apply(config);
                            if let Some(other) = pending_cmd {
                                match other {
                                    ServiceCommand::SetVisible(v) => {
                                        if v && !visible {
                                            poll_now = true;
                                        }
                                        visible = v;
                                    }
                                    ServiceCommand::ToggleEnabled(toggle_seen) => {
                                        seen = toggle_seen;
                                        let toggled = match res {
                                            Ok(status) => {
                                                let mut next_cfg = status.config;
                                                next_cfg.enabled = !next_cfg.enabled;
                                                client.apply(next_cfg)
                                            }
                                            Err(problem) => Err(problem),
                                        };
                                        last_reported = Some((seen, toggled.clone()));
                                        if report_tx.send(Report { seen, result: toggled }).is_err() {
                                            return;
                                        }
                                        wake();
                                        continue;
                                    }
                                    ServiceCommand::Apply(_, _) => unreachable!(),
                                }
                            }
                            (false, res)
                        }
                        Some(ServiceCommand::ToggleEnabled(change_seen)) => {
                            seen = change_seen;
                            let res = match client.status() {
                                Ok(status) => {
                                    let mut config = status.config;
                                    config.enabled = !config.enabled;
                                    client.apply(config)
                                }
                                Err(problem) => Err(problem),
                            };
                            (false, res)
                        }
                        Some(ServiceCommand::SetVisible(next_visible)) => {
                            let reopened = next_visible && !visible;
                            visible = next_visible;
                            if !reopened {
                                continue;
                            }
                            (false, client.status())
                        }
                        None => (true, client.status()),
                    }
                };
                if is_poll && !poll_should_notify(last_reported.as_ref(), seen, &result) {
                    continue;
                }
                last_reported = Some((seen, result.clone()));
                if report_tx.send(Report { seen, result }).is_err() {
                    return;
                }
                wake();
            }
        });
        self.watch_programs(wake2);
    }

    /// Starts the thread that reads program names and icons, recent log lines, and offline
    /// adapter info only when the window is visible and the relevant view needs them.
    fn watch_programs(&mut self, wake: Waker) {
        let (watch_tx, watch_rx) = mpsc::channel::<WatchEvent>();
        let (news_tx, news_rx) = mpsc::channel();
        self.watch = Some(watch_tx);
        self.app_news = Some(news_rx);
        self.last_wanted = self.listed_paths();
        let initial_interest = self.watch_interest();
        let initial_wanted = self.last_wanted.clone();
        std::thread::spawn(move || {
            let mut known = std::collections::HashSet::new();
            let mut interest = initial_interest;
            let mut wanted = initial_wanted;
            let mut log_reader = LogTailReader::default();
            let mut last_open: Option<Vec<String>> = None;
            let mut last_log: Option<Vec<String>> = None;
            let mut last_links: Option<Vec<duallink_core::LinkInfo>> = None;
            loop {
                let mut fresh = false;
                if interest.visible {
                    for path in &wanted {
                        if known.insert(path.to_lowercase()) {
                            if news_tx.send(AppNews::Info(AppInfo::read(path))).is_err() {
                                return;
                            }
                            fresh = true;
                        }
                    }
                }
                if interest.should_poll_programs() {
                    let open = apps::open_now();
                    let lower: Vec<String> = open.iter().map(|p| p.to_lowercase()).collect();
                    for path in &open {
                        if known.insert(path.to_lowercase()) {
                            if news_tx.send(AppNews::Info(AppInfo::read(path))).is_err() {
                                return;
                            }
                            fresh = true;
                        }
                    }
                    if last_open.as_ref() != Some(&lower) {
                        last_open = Some(lower.clone());
                        if news_tx.send(AppNews::OpenNow(lower)).is_err() {
                            return;
                        }
                        fresh = true;
                    }
                }
                if interest.should_poll_log()
                    && let Some(lines) = log_reader.read_if_changed(40)
                    && last_log.as_ref() != Some(&lines)
                {
                    last_log = Some(lines.clone());
                    if news_tx.send(AppNews::Log(lines)).is_err() {
                        return;
                    }
                    fresh = true;
                }
                if interest.should_poll_links() {
                    let found = duallink_core::links::discover().unwrap_or_default();
                    if last_links.as_ref() != Some(&found) {
                        last_links = Some(found.clone());
                        if news_tx.send(AppNews::Links(found)).is_err() {
                            return;
                        }
                        fresh = true;
                    }
                }
                if fresh {
                    wake();
                }
                let first = if interest.any_active() {
                    match watch_rx.recv_timeout(Duration::from_secs(4)) {
                        Ok(event) => Some(event),
                        Err(RecvTimeoutError::Timeout) => None,
                        Err(RecvTimeoutError::Disconnected) => return,
                    }
                } else {
                    match watch_rx.recv() {
                        Ok(event) => Some(event),
                        Err(_) => return,
                    }
                };
                if let Some(event) = first {
                    match event {
                        WatchEvent::Interest(next) => interest = next,
                        WatchEvent::Wanted(list) => wanted = list,
                    }
                    while let Ok(next) = watch_rx.try_recv() {
                        match next {
                            WatchEvent::Interest(next) => interest = next,
                            WatchEvent::Wanted(list) => wanted = list,
                        }
                    }
                }
            }
        });
    }

    pub(crate) fn watch_interest(&self) -> WatchInterest {
        WatchInterest { visible: self.visible, page: self.page, offline: self.offline.is_some() }
    }

    fn notify_watch_interest(&self) {
        if let Some(watch) = &self.watch {
            let _ = watch.send(WatchEvent::Interest(self.watch_interest()));
        }
    }

    fn sync_wanted(&mut self) {
        let paths = self.listed_paths();
        if paths != self.last_wanted {
            self.last_wanted = paths.clone();
            if let Some(watch) = &self.watch {
                let _ = watch.send(WatchEvent::Wanted(paths));
            }
        }
    }

    /// Switches the active page and wakes the background watcher if needed.
    pub fn set_page(&mut self, page: Page) {
        if self.page != page {
            self.page = page;
            self.notify_watch_interest();
        }
    }

    /// Updates whether the desktop window is shown and pauses or resumes background polling.
    pub fn set_visible(&mut self, visible: bool) {
        if self.visible != visible {
            self.visible = visible;
            if let Some(changes) = &self.changes {
                let _ = changes.send(ServiceCommand::SetVisible(visible));
            }
            self.notify_watch_interest();
        }
    }

    /// Refreshes status from the service and flips combining on or off, so tray toggles never
    /// rely on stale cached state while hidden.
    pub fn toggle_combining(&mut self) {
        self.sent += 1;
        self.refused = None;
        if let Some(changes) = &self.changes {
            let _ = changes.send(ServiceCommand::ToggleEnabled(self.sent));
        } else {
            self.config.enabled = !self.config.enabled;
        }
    }

    /// The listed programs given as full paths: the ones whose icons can be read without
    /// the program running.
    fn listed_paths(&self) -> Vec<String> {
        self.config.apps.iter().chain(&self.config.excluded).filter(|p| p.contains(['\\', '/'])).cloned().collect()
    }

    /// What is known about a listed program: by full path, or for a bare file name, any
    /// known program with that name.
    pub fn info(&self, entry: &str) -> Option<&AppInfo> {
        let entry = entry.trim().to_lowercase();
        if entry.contains(['\\', '/']) {
            return self.apps.get(&entry);
        }
        self.apps.values().find(|app| app.path.rsplit(['\\', '/']).next() == Some(entry.as_str()))
    }

    /// Programs open now that aren't listed yet, to offer with a click.
    pub fn suggestions(&self) -> Vec<&AppInfo> {
        let listed = self.programs();
        self.open_now
            .iter()
            .filter_map(|path| self.apps.get(path))
            .filter(|app| !listed.iter().any(|entry| self.info(entry).is_some_and(|known| known.path == app.path)))
            .take(10)
            .collect()
    }

    /// Takes in everything the service has reported since the last frame.
    pub fn absorb(&mut self) -> bool {
        let pending: Vec<Report> = self.reports.as_ref().map(|r| r.try_iter().collect()).unwrap_or_default();
        let mut changed = false;
        for report in pending {
            changed |= self.take(report);
        }
        let news: Vec<AppNews> = self.app_news.as_ref().map(|n| n.try_iter().collect()).unwrap_or_default();
        for item in news {
            changed |= match item {
                AppNews::Info(app) => self.apps.insert(app.path.clone(), app).is_none(),
                AppNews::OpenNow(open) => {
                    if self.open_now != open {
                        self.open_now = open;
                        true
                    } else {
                        false
                    }
                }
                AppNews::Log(lines) => {
                    if self.log != lines {
                        self.log = lines;
                        true
                    } else {
                        false
                    }
                }
                AppNews::Links(found) => {
                    let local: Vec<LinkStatus> = found.into_iter().map(|info| idle_link(&self.config, info)).collect();
                    if self.local != local {
                        self.local = local;
                        true
                    } else {
                        false
                    }
                }
            };
        }
        changed
    }

    pub fn take(&mut self, report: Report) -> bool {
        let was_offline = self.offline.is_some();
        let changed = match report.result {
            Ok(status) => {
                let offline_changed = self.offline.take().is_some();
                let same_visible = self.status.as_ref().is_some_and(|prev| status_visible_eq(prev, &status));
                let mut config_changed = false;
                let mut refused_changed = false;
                // While a change of ours is still on its way, the service's copy is older than ours.
                if report.seen == self.sent {
                    if self.config != status.config {
                        self.config = status.config.clone();
                        config_changed = true;
                    }
                    refused_changed = self.refused.take().is_some();
                }
                let has_nonzero_speed = self.speeds.values().any(|s| s.down != 0.0 || s.up != 0.0);
                let idle_no_op = status.state == EngineState::Off
                    && same_visible
                    && !offline_changed
                    && !config_changed
                    && !refused_changed
                    && !has_nonzero_speed;
                let measured_change = if idle_no_op {
                    // Keep the baseline timestamp fresh without emitting empty samples.
                    let now: Counters =
                        status.links.iter().map(|l| (l.info.id.clone(), (l.downloaded, l.uploaded))).collect();
                    self.previous = Some((status.uptime_ms, now));
                    false
                } else {
                    self.measure(&status)
                };
                self.status = Some(status);
                if config_changed {
                    self.sync_wanted();
                }
                offline_changed || !same_visible || config_changed || refused_changed || measured_change
            }
            Err(problem) if problem == crate::client::NOT_RUNNING => {
                let offline_changed = self.offline.as_deref() != Some(problem.as_str());
                let speeds_changed = !self.speeds.is_empty();
                self.offline = Some(problem);
                self.speeds.clear();
                self.previous = None;
                offline_changed || speeds_changed
            }
            Err(problem) => {
                // The service is there but said no: go back to what it has.
                let refused_changed = self.refused.as_deref() != Some(problem.as_str());
                self.refused = Some(problem);
                self.sent = report.seen;
                refused_changed
            }
        };
        if self.offline.is_some() != was_offline {
            self.notify_watch_interest();
        }
        changed
    }

    /// Turns the byte counters of two reports into speeds and adds a point to the graph.
    /// Returns whether visible speeds or history changed.
    fn measure(&mut self, status: &Status) -> bool {
        let now: HashMap<String, (u64, u64)> =
            status.links.iter().map(|l| (l.info.id.clone(), (l.downloaded, l.uploaded))).collect();
        let mut changed = false;
        if let Some((then_ms, then)) = &self.previous {
            let elapsed = status.uptime_ms.saturating_sub(*then_ms) as f32 / 1000.0;
            if elapsed < 0.2 {
                if status.state == EngineState::Off && self.speeds.values().any(|s| s.down != 0.0 || s.up != 0.0) {
                    self.speeds.clear();
                    return true;
                }
                return false; // two reports in quick succession: keep the earlier baseline
            }
            let mut next_speeds = HashMap::with_capacity(now.len());
            for (id, (down, up)) in &now {
                let (old_down, old_up) = then.get(id).copied().unwrap_or((*down, *up));
                let mbps = |new: u64, old: u64| new.saturating_sub(old) as f32 * 8.0 / 1_000_000.0 / elapsed;
                next_speeds.insert(id.clone(), Speed { down: mbps(*down, old_down), up: mbps(*up, old_up) });
            }
            if self.speeds != next_speeds {
                self.speeds = next_speeds;
                changed = true;
            }
            let sample: Vec<(String, f32)> =
                status.links.iter().map(|l| (l.info.id.clone(), self.speeds.get(&l.info.id).map_or(0.0, |s| s.down))).collect();
            let total_down: f32 = sample.iter().map(|(_, v)| *v).sum();
            let next_peak = self.peak.max(total_down);
            if next_peak != self.peak {
                self.peak = next_peak;
                changed = true;
            }
            if status.state == EngineState::On || total_down > 0.0 {
                self.history.push_back(sample);
                while self.history.len() > HISTORY {
                    self.history.pop_front();
                }
                changed = true;
            }
        }
        self.previous = Some((status.uptime_ms, now));
        changed
    }

    /// Sends the user's configuration to the service.
    pub fn send(&mut self) {
        self.sent += 1;
        self.refused = None;
        if let Some(changes) = &self.changes {
            let _ = changes.send(ServiceCommand::Apply(self.sent, self.config.clone()));
        }
        self.sync_wanted();
    }

    /// The connections to show: the service's, or while it can't be reached, the ones this PC has.
    pub fn links(&self) -> &[LinkStatus] {
        self.status.as_ref().filter(|_| self.offline.is_none()).map_or(&self.local, |s| &s.links)
    }

    pub fn state(&self) -> EngineState {
        self.status.as_ref().map_or(EngineState::Off, |s| s.state)
    }

    pub fn total(&self) -> Speed {
        self.speeds.values().fold(Speed::default(), |a, s| Speed { down: a.down + s.down, up: a.up + s.up })
    }

    /// Makes sure every link found has an entry, in the order shown, then edits one of them.
    pub fn edit_link(&mut self, id: &str, edit: impl FnOnce(&mut LinkChoice)) {
        self.arrange();
        if let Some(choice) = self.config.links.iter_mut().find(|c| c.id.eq_ignore_ascii_case(id)) {
            edit(choice);
            self.send();
        }
    }

    /// Moves a link one place up the priority order.
    pub fn raise_link(&mut self, id: &str) {
        self.arrange();
        if let Some(at) = self.config.links.iter().position(|c| c.id.eq_ignore_ascii_case(id)).filter(|&at| at > 0) {
            self.config.links.swap(at, at - 1);
            self.send();
        }
    }

    fn arrange(&mut self) {
        let found: Vec<String> = self.ordered().iter().map(|l| l.info.id.clone()).collect();
        let mut arranged: Vec<LinkChoice> = found.iter().map(|id| self.config.choice(id)).collect();
        // Links that are unplugged right now keep their settings for when they return.
        arranged.extend(self.config.links.iter().filter(|c| !found.iter().any(|id| id.eq_ignore_ascii_case(&c.id))).cloned());
        self.config.links = arranged;
    }

    /// The links in the user's priority order: arranged ones first, then the rest as found.
    pub fn ordered(&self) -> Vec<&LinkStatus> {
        let links = self.links();
        let place = |l: &LinkStatus| self.config.links.iter().position(|c| c.id.eq_ignore_ascii_case(&l.info.id));
        let mut ordered: Vec<&LinkStatus> = links.iter().collect();
        ordered.sort_by_key(|l| place(l).unwrap_or(usize::MAX));
        ordered
    }

    /// Adds what is typed in the program box to the list in use, if it names a program.
    pub fn add_program(&mut self, name: &str) {
        let name = name.trim().trim_matches('"').to_string();
        if name.is_empty() {
            return;
        }
        let name = if name.to_ascii_lowercase().ends_with(".exe") { name } else { format!("{name}.exe") };
        let list = self.programs_mut();
        if !list.iter().any(|p| p.eq_ignore_ascii_case(&name)) {
            list.push(name);
            self.send();
        }
    }

    pub fn remove_program(&mut self, index: usize) {
        let list = self.programs_mut();
        if index < list.len() {
            list.remove(index);
            self.send();
        }
    }

    /// The list that goes with the current choice: programs to combine, or programs to leave alone.
    pub fn programs(&self) -> &[String] {
        match self.config.scope {
            duallink_core::Scope::Everything => &self.config.excluded,
            duallink_core::Scope::Chosen => &self.config.apps,
        }
    }

    fn programs_mut(&mut self) -> &mut Vec<String> {
        match self.config.scope {
            duallink_core::Scope::Everything => &mut self.config.excluded,
            duallink_core::Scope::Chosen => &mut self.config.apps,
        }
    }
}

/// A connection the window found itself, with nothing measured yet.
pub fn idle_link(config: &Config, info: duallink_core::LinkInfo) -> LinkStatus {
    let choice = config.choice(&info.id);
    LinkStatus {
        info,
        enabled: choice.enabled,
        weight: choice.weight,
        limit_mbps: choice.limit_mbps,
        healthy: true,
        active_connections: 0,
        total_connections: 0,
        failures: 0,
        latency_ms: None,
        downloaded: 0,
        uploaded: 0,
    }
}

/// Compares all displayed fields of two status snapshots, ignoring `uptime_ms`.
fn status_visible_eq(a: &Status, b: &Status) -> bool {
    a.version == b.version
        && a.state == b.state
        && a.problem == b.problem
        && a.config == b.config
        && a.links == b.links
        && a.active_connections == b.active_connections
        && a.routed_connections == b.routed_connections
        && a.bypassed_connections == b.bypassed_connections
}

/// Returns whether a periodic status poll should be sent to the UI and wake its event loop.
fn poll_should_notify(last: Option<&(u64, Result<Status, String>)>, seen: u64, next: &Result<Status, String>) -> bool {
    let Some((last_seen, prev)) = last else { return true };
    if *last_seen != seen {
        return true;
    }
    match (prev, next) {
        (Ok(a), Ok(b)) => !(b.state == EngineState::Off && status_visible_eq(a, b)),
        (Err(a), Err(b)) => a != b,
        _ => true,
    }
}

fn service_log_path() -> PathBuf {
    let base = std::env::var_os("ProgramData").map_or_else(|| PathBuf::from(r"C:\ProgramData"), PathBuf::from);
    base.join("DualLink").join("service.log")
}

/// Reads the last `count` non-empty lines of `path` by seeking from the end in bounded chunks,
/// returning `(lines, bytes_read)`.
fn read_log_tail_from_path(path: &Path, count: usize, initial_chunk: usize) -> std::io::Result<(Vec<String>, u64)> {
    if count == 0 {
        return Ok((Vec::new(), 0));
    }
    let mut file = File::open(path)?;
    let file_len = file.metadata()?.len();
    if file_len == 0 {
        return Ok((Vec::new(), 0));
    }
    let mut chunk_size = (initial_chunk.max(1)) as u64;
    let mut total_read = 0u64;
    let mut buf = Vec::new();
    loop {
        let read_len = file_len.min(chunk_size);
        let start = file_len - read_len;
        file.seek(SeekFrom::Start(start))?;
        buf.clear();
        buf.reserve(read_len as usize);
        let n = file.by_ref().take(read_len).read_to_end(&mut buf)?;
        total_read += n as u64;
        let slice = if start > 0 {
            match buf.iter().position(|&b| b == b'\n') {
                Some(pos) => &buf[pos + 1..],
                None => &[],
            }
        } else {
            &buf[..]
        };
        let text = String::from_utf8_lossy(slice);
        let lines: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
        if start == 0 || lines.len() >= count {
            let tail = lines[lines.len().saturating_sub(count)..].iter().map(|l| (*l).to_string()).collect();
            return Ok((tail, total_read));
        }
        chunk_size = chunk_size.saturating_mul(2);
    }
}

/// Caches file length and modification time so unchanged logs perform zero reads.
#[derive(Default)]
struct LogTailReader {
    last_stamp: Option<(u64, Option<SystemTime>)>,
    last_lines: Vec<String>,
}

impl LogTailReader {
    fn read_if_changed(&mut self, count: usize) -> Option<Vec<String>> {
        let path = service_log_path();
        let Ok(meta) = std::fs::metadata(&path) else {
            if self.last_stamp.take().is_some() || !self.last_lines.is_empty() {
                self.last_lines.clear();
                return Some(Vec::new());
            }
            return None;
        };
        let stamp = (meta.len(), meta.modified().ok());
        if self.last_stamp == Some(stamp) {
            return None;
        }
        let lines = log_tail(count);
        self.last_stamp = Some(stamp);
        self.last_lines = lines.clone();
        Some(lines)
    }

    #[cfg(test)]
    fn read_path_if_changed(&mut self, path: &Path, count: usize) -> Option<(Vec<String>, u64)> {
        let Ok(meta) = std::fs::metadata(path) else {
            if self.last_stamp.take().is_some() || !self.last_lines.is_empty() {
                self.last_lines.clear();
                return Some((Vec::new(), 0));
            }
            return None;
        };
        let stamp = (meta.len(), meta.modified().ok());
        if self.last_stamp == Some(stamp) {
            return None;
        }
        let Ok((lines, bytes_read)) = read_log_tail_from_path(path, count, LOG_TAIL_CHUNK) else {
            return None;
        };
        self.last_stamp = Some(stamp);
        self.last_lines = lines.clone();
        Some((lines, bytes_read))
    }
}

/// The last `count` lines of the service's log, oldest first.
pub fn log_tail(count: usize) -> Vec<String> {
    read_log_tail_from_path(&service_log_path(), count, LOG_TAIL_CHUNK).map_or_else(|_| Vec::new(), |(lines, _)| lines)
}

/// The next speed cap up or down from `current` in [`CAPS_MBPS`].
pub fn step_cap(current: u32, up: bool) -> u32 {
    let at = CAPS_MBPS.iter().position(|&c| c >= current).unwrap_or(CAPS_MBPS.len() - 1);
    // "No cap" (0) sits above the fastest cap, so stepping up from 1000 lifts the cap.
    match (current, up) {
        (0, true) => 0,
        (0, false) => *CAPS_MBPS.last().unwrap(),
        (_, true) if at + 1 >= CAPS_MBPS.len() => 0,
        (_, true) => CAPS_MBPS[at + 1],
        (_, false) => CAPS_MBPS[at.saturating_sub(1).max(1)],
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use duallink_core::{LinkInfo, LinkKind};

    fn link(id: &str, downloaded: u64) -> LinkStatus {
        LinkStatus {
            info: LinkInfo {
                id: id.into(),
                name: id.into(),
                description: String::new(),
                kind: LinkKind::Ethernet,
                if_index: 1,
                address: [10, 0, 0, 2].into(),
                gateway: [10, 0, 0, 1].into(),
            },
            enabled: true,
            weight: 1,
            limit_mbps: 0,
            healthy: true,
            active_connections: 0,
            total_connections: 0,
            failures: 0,
            latency_ms: None,
            downloaded,
            uploaded: 0,
        }
    }

    fn report(seen: u64, uptime_ms: u64, links: Vec<LinkStatus>, config: Config) -> Report {
        Report { seen, result: Ok(Status { uptime_ms, links, config, ..Status::default() }) }
    }

    #[test]
    fn speeds_come_from_two_reports() {
        let mut ui = Ui::default();
        ui.take(report(0, 1000, vec![link("a", 0), link("b", 0)], Config::default()));
        assert!(ui.speeds.is_empty(), "one report says nothing about speed");
        ui.take(report(0, 2000, vec![link("a", 12_500_000), link("b", 2_500_000)], Config::default()));
        assert_eq!(ui.speeds["a"].down, 100.0);
        assert_eq!(ui.speeds["b"].down, 20.0);
        assert_eq!(ui.total().down, 120.0);
        assert_eq!((ui.history.len(), ui.peak), (1, 120.0));
    }

    #[test]
    fn a_change_in_flight_is_not_overwritten_by_an_older_report() {
        let mut ui = Ui::default();
        ui.config.enabled = true;
        ui.send();
        ui.take(report(0, 1000, vec![], Config::default()));
        assert!(ui.config.enabled, "the service had not seen the change yet");
        ui.take(report(1, 2000, vec![], Config { enabled: true, ..Config::default() }));
        assert!(ui.config.enabled);
    }

    #[test]
    fn a_refused_change_falls_back_to_what_the_service_has() {
        let mut ui = Ui::default();
        ui.config.enabled = true;
        ui.send();
        ui.take(Report { seen: 1, result: Err("A program entry is invalid.".into()) });
        assert_eq!(ui.refused.as_deref(), Some("A program entry is invalid."));
        ui.take(report(1, 1000, vec![], Config::default()));
        assert!(!ui.config.enabled && ui.refused.is_none());
    }

    #[test]
    fn links_can_be_reordered_and_missing_ones_keep_their_settings() {
        let mut ui = Ui::default();
        ui.config.links = vec![LinkChoice { weight: 7, ..LinkChoice::new("unplugged") }];
        ui.take(report(0, 1000, vec![link("a", 0), link("b", 0)], ui.config.clone()));
        ui.raise_link("b");
        let ids: Vec<&str> = ui.config.links.iter().map(|c| c.id.as_str()).collect();
        assert_eq!(ids, ["b", "a", "unplugged"]);
        assert_eq!(ui.config.links[2].weight, 7);
        assert_eq!(ui.ordered()[0].info.id, "b");
    }

    #[test]
    fn programs_get_their_extension_and_are_not_repeated() {
        let mut ui = Ui::default();
        ui.add_program(" steam ");
        ui.add_program("Steam.exe");
        ui.add_program(r#""C:\Tools\fetch.exe""#);
        assert_eq!(ui.config.excluded, ["steam.exe", r"C:\Tools\fetch.exe"]);
    }

    #[test]
    fn caps_step_through_the_presets() {
        assert_eq!(step_cap(0, false), 1000);
        assert_eq!(step_cap(1000, true), 0);
        assert_eq!(step_cap(50, true), 100);
        assert_eq!(step_cap(50, false), 25);
        assert_eq!(step_cap(5, false), 5);
        assert_eq!(step_cap(0, true), 0);
    }

    fn reference_log_tail(text: &str, count: usize) -> Vec<String> {
        let lines: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
        lines[lines.len().saturating_sub(count)..].iter().map(|l| (*l).to_string()).collect()
    }

    fn temp_log_path(name: &str) -> PathBuf {
        let unique = format!("duallink-test-{name}-{}-{:?}.log", std::process::id(), std::thread::current().id());
        std::env::temp_dir().join(unique)
    }

    #[test]
    fn log_tail_matches_reference_across_empty_small_blank_large_and_rotated_files() {
        let path = temp_log_path("tail-cases");

        // Empty file.
        std::fs::write(&path, "").unwrap();
        let (lines, bytes) = read_log_tail_from_path(&path, 40, LOG_TAIL_CHUNK).unwrap();
        assert!(lines.is_empty());
        assert_eq!(bytes, 0);

        // Small file with blank/whitespace lines and CRLF.
        let small = "\r\n  \r\nfirst line\r\n\t\r\nsecond line\n   \nthird line\n";
        std::fs::write(&path, small).unwrap();
        let (lines, _) = read_log_tail_from_path(&path, 40, LOG_TAIL_CHUNK).unwrap();
        assert_eq!(lines, reference_log_tail(small, 40));

        // 1 MiB file: must match full-file reference while reading only the 16 KiB tail.
        let mut large = String::with_capacity(1_400_000);
        for i in 0..20_000 {
            large.push_str(&format!("2026-12-17 08:00:00Z event #{i:05} status=ok payload=αβγδε\n"));
        }
        assert!(large.len() > 1024 * 1024);
        std::fs::write(&path, &large).unwrap();
        let (lines, bytes_read) = read_log_tail_from_path(&path, 40, LOG_TAIL_CHUNK).unwrap();
        assert_eq!(lines, reference_log_tail(&large, 40));
        assert_eq!(lines.len(), 40);
        assert_eq!(bytes_read, LOG_TAIL_CHUNK as u64, "must read only the trailing 16 KiB chunk");

        // File with >16 KiB of trailing blank lines must expand chunk and still match reference.
        let mut padded = String::from("line-a\nline-b\n");
        padded.push_str(&"   \n".repeat(5_000));
        padded.push_str("line-c\n");
        std::fs::write(&path, &padded).unwrap();
        let (lines, _) = read_log_tail_from_path(&path, 3, LOG_TAIL_CHUNK).unwrap();
        assert_eq!(lines, reference_log_tail(&padded, 3));

        // LogTailReader caches unchanged metadata and handles rotation when file shrinks.
        let mut reader = LogTailReader::default();
        std::fs::write(&path, &large).unwrap();
        let (first, first_bytes) = reader.read_path_if_changed(&path, 40).expect("initial read");
        assert_eq!(first, reference_log_tail(&large, 40));
        assert_eq!(first_bytes, LOG_TAIL_CHUNK as u64);
        assert!(reader.read_path_if_changed(&path, 40).is_none(), "unchanged file must skip read");

        // Rotate: replace 1 MiB file with a fresh small file.
        let rotated = "2026-12-17 09:00:00Z rotated fresh log\n";
        std::fs::write(&path, rotated).unwrap();
        let (after_rotate, _) = reader.read_path_if_changed(&path, 40).expect("rotation must re-read");
        assert_eq!(after_rotate, vec!["2026-12-17 09:00:00Z rotated fresh log"]);

        // Deleted file resets cleanly.
        let _ = std::fs::remove_file(&path);
        let (after_delete, _) = reader.read_path_if_changed(&path, 40).expect("deletion must clear");
        assert!(after_delete.is_empty());
        assert!(reader.read_path_if_changed(&path, 40).is_none());
    }

    #[test]
    fn absorb_skips_idle_uptime_only_ticks_and_detects_all_visible_changes() {
        let mut ui = Ui::default();
        let (report_tx, report_rx) = mpsc::channel();
        let (news_tx, news_rx) = mpsc::channel();
        ui.reports = Some(report_rx);
        ui.app_news = Some(news_rx);

        // Initial idle report is a visible change.
        report_tx.send(report(0, 1_000, vec![link("a", 0)], Config::default())).unwrap();
        assert!(ui.absorb());

        // Consecutive idle reports differing only in uptime_ms must return false.
        report_tx.send(report(0, 2_000, vec![link("a", 0)], Config::default())).unwrap();
        assert!(!ui.absorb());
        report_tx.send(report(0, 3_000, vec![link("a", 0)], Config::default())).unwrap();
        assert!(!ui.absorb());

        // Changing state returns true; while On, consecutive ticks continue 1 Hz updates.
        report_tx
            .send(Report {
                seen: 0,
                result: Ok(Status { state: EngineState::On, uptime_ms: 4_000, links: vec![link("a", 0)], ..Status::default() }),
            })
            .unwrap();
        assert!(ui.absorb());
        report_tx
            .send(Report {
                seen: 0,
                result: Ok(Status { state: EngineState::On, uptime_ms: 5_000, links: vec![link("a", 0)], ..Status::default() }),
            })
            .unwrap();
        assert!(ui.absorb());
        assert!(!ui.history.is_empty());

        // Returning to Off, then changing links/speeds, config, offline, refused each return true.
        report_tx.send(report(0, 6_000, vec![link("a", 0)], Config::default())).unwrap();
        assert!(ui.absorb());
        report_tx.send(report(0, 7_000, vec![link("a", 1_000_000)], Config::default())).unwrap();
        assert!(ui.absorb());
        // Speeds drop back to 0 on the next idle tick (visible speed change).
        report_tx.send(report(0, 8_000, vec![link("a", 1_000_000)], Config::default())).unwrap();
        assert!(ui.absorb());
        // Now stable idle again -> false.
        report_tx.send(report(0, 9_000, vec![link("a", 1_000_000)], Config::default())).unwrap();
        assert!(!ui.absorb());

        // Config change -> true.
        let mut cfg = Config::default();
        cfg.steer_quic = !cfg.steer_quic;
        report_tx.send(report(0, 10_000, vec![link("a", 1_000_000)], cfg)).unwrap();
        assert!(ui.absorb());

        // Offline transition -> true; repeated offline -> false.
        report_tx.send(Report { seen: 0, result: Err(crate::client::NOT_RUNNING.into()) }).unwrap();
        assert!(ui.absorb());
        report_tx.send(Report { seen: 0, result: Err(crate::client::NOT_RUNNING.into()) }).unwrap();
        assert!(!ui.absorb());

        // Refused error -> true; repeated same refused -> false.
        report_tx.send(Report { seen: 0, result: Err("bad config".into()) }).unwrap();
        assert!(ui.absorb());
        report_tx.send(Report { seen: 0, result: Err("bad config".into()) }).unwrap();
        assert!(!ui.absorb());

        // AppNews: open_now, log, local return true on change and false on duplicate.
        news_tx.send(AppNews::OpenNow(vec!["c:\\app.exe".into()])).unwrap();
        assert!(ui.absorb());
        news_tx.send(AppNews::OpenNow(vec!["c:\\app.exe".into()])).unwrap();
        assert!(!ui.absorb());

        news_tx.send(AppNews::Log(vec!["line 1".into()])).unwrap();
        assert!(ui.absorb());
        news_tx.send(AppNews::Log(vec!["line 1".into()])).unwrap();
        assert!(!ui.absorb());

        let found = vec![link("eth0", 0).info];
        news_tx.send(AppNews::Links(found.clone())).unwrap();
        assert!(ui.absorb());
        news_tx.send(AppNews::Links(found)).unwrap();
        assert!(!ui.absorb());
    }

    #[test]
    fn poll_should_notify_suppresses_only_idle_no_op_polls() {
        let s1 = Status { uptime_ms: 1_000, links: vec![link("a", 0)], ..Status::default() };
        let s2 = Status { uptime_ms: 2_000, links: vec![link("a", 0)], ..Status::default() };
        let s_on = Status { state: EngineState::On, uptime_ms: 3_000, links: vec![link("a", 0)], ..Status::default() };
        let s_on2 = Status { state: EngineState::On, uptime_ms: 4_000, links: vec![link("a", 0)], ..Status::default() };

        assert!(poll_should_notify(None, 0, &Ok(s1.clone())));
        assert!(!poll_should_notify(Some(&(0, Ok(s1.clone()))), 0, &Ok(s2)));
        assert!(poll_should_notify(Some(&(0, Ok(s1))), 0, &Ok(s_on.clone())));
        assert!(poll_should_notify(Some(&(0, Ok(s_on))), 0, &Ok(s_on2)));
        assert!(!poll_should_notify(
            Some(&(0, Err(crate::client::NOT_RUNNING.into()))),
            0,
            &Err(crate::client::NOT_RUNNING.into()),
        ));
    }

    #[test]
    fn watch_interest_gates_each_sweep_by_visibility_page_and_offline_state() {
        // Hidden in tray disables all sweeps even on Programs/Activity or offline.
        for page in [Page::Overview, Page::Programs, Page::Settings, Page::Activity] {
            for offline in [false, true] {
                let interest = WatchInterest { visible: false, page, offline };
                assert!(!interest.should_poll_programs());
                assert!(!interest.should_poll_log());
                assert!(!interest.should_poll_links());
                assert!(!interest.any_active());
            }
        }

        // Visible on Overview or Settings while online runs zero sweeps.
        for page in [Page::Overview, Page::Settings] {
            let online = WatchInterest { visible: true, page, offline: false };
            assert!(!online.any_active());
            let offline = WatchInterest { visible: true, page, offline: true };
            assert!(!offline.should_poll_programs());
            assert!(!offline.should_poll_log());
            assert!(offline.should_poll_links());
            assert!(offline.any_active());
        }

        // Visible on Programs runs only programs sweep when online.
        let programs = WatchInterest { visible: true, page: Page::Programs, offline: false };
        assert!(programs.should_poll_programs());
        assert!(!programs.should_poll_log());
        assert!(!programs.should_poll_links());

        // Visible on Activity runs only log sweep when online.
        let activity = WatchInterest { visible: true, page: Page::Activity, offline: false };
        assert!(!activity.should_poll_programs());
        assert!(activity.should_poll_log());
        assert!(!activity.should_poll_links());
    }

    #[test]
    fn page_visibility_offline_and_listed_path_changes_notify_workers_immediately() {
        let mut ui = Ui::default();
        let (change_tx, change_rx) = mpsc::channel();
        let (watch_tx, watch_rx) = mpsc::channel();
        ui.changes = Some(change_tx);
        ui.watch = Some(watch_tx);

        ui.set_page(Page::Programs);
        assert!(matches!(
            watch_rx.try_recv().unwrap(),
            WatchEvent::Interest(WatchInterest { visible: true, page: Page::Programs, offline: false })
        ));

        ui.set_visible(false);
        assert!(matches!(change_rx.try_recv().unwrap(), ServiceCommand::SetVisible(false)));
        assert!(matches!(
            watch_rx.try_recv().unwrap(),
            WatchEvent::Interest(WatchInterest { visible: false, page: Page::Programs, offline: false })
        ));

        ui.set_visible(true);
        assert!(matches!(change_rx.try_recv().unwrap(), ServiceCommand::SetVisible(true)));
        assert!(matches!(
            watch_rx.try_recv().unwrap(),
            WatchEvent::Interest(WatchInterest { visible: true, page: Page::Programs, offline: false })
        ));

        // Transitioning offline wakes watch_programs immediately.
        assert!(ui.take(Report { seen: 0, result: Err(crate::client::NOT_RUNNING.into()) }));
        assert!(matches!(
            watch_rx.try_recv().unwrap(),
            WatchEvent::Interest(WatchInterest { visible: true, page: Page::Programs, offline: true })
        ));

        // Changing listed_paths wakes watch_programs; non-path changes do not.
        ui.config.enabled = true;
        ui.send();
        assert!(matches!(change_rx.try_recv().unwrap(), ServiceCommand::Apply(1, _)));
        assert!(watch_rx.try_recv().is_err());

        ui.add_program(r"C:\Tools\fetch.exe");
        assert!(matches!(change_rx.try_recv().unwrap(), ServiceCommand::Apply(2, _)));
        assert!(matches!(watch_rx.try_recv().unwrap(), WatchEvent::Wanted(paths) if paths == [r"C:\Tools\fetch.exe"]));

        // Tray toggle emits ToggleEnabled command.
        ui.toggle_combining();
        assert!(matches!(change_rx.try_recv().unwrap(), ServiceCommand::ToggleEnabled(3)));
    }
}
