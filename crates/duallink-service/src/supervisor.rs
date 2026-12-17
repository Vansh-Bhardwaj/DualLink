//! Keeps what is running in line with what the user asked for and what links exist.

use crate::engine::{Engine, Policy, Shared};
use crate::store::{self, log};
use duallink_core::ipc::{PROTOCOL, Request, Response};
use duallink_core::relay::relay;
use duallink_core::router::{Route, Router, RouterOptions};
use duallink_core::{Config, EngineState, LinkInfo, LinkStatus, Mode, Status, links};
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::net::TcpListener;
use tokio::sync::{Mutex as AsyncMutex, Notify};

/// How often links are looked for again. Also the longest a lost link goes unnoticed.
const TICK: Duration = Duration::from_secs(2);
/// How long to wait before trying again after the engine fails to start.
const RETRY: Duration = Duration::from_secs(10);

trait RunningEngine: Send {
    fn is_running(&self) -> bool;
}

impl RunningEngine for Engine {
    fn is_running(&self) -> bool {
        Engine::is_running(self)
    }
}

type DiscoverFn = Arc<dyn Fn() -> std::io::Result<Vec<LinkInfo>> + Send + Sync>;
type SaveFn = Arc<dyn Fn(&Config) -> std::io::Result<()> + Send + Sync>;
type StartEngineFn = Arc<dyn Fn(Arc<Shared>, fn(&str)) -> Result<Box<dyn RunningEngine>, String> + Send + Sync>;

struct Ops {
    discover: DiscoverFn,
    save: SaveFn,
    start_engine: StartEngineFn,
}

impl Ops {
    fn live() -> Self {
        Ops {
            discover: Arc::new(links::discover),
            save: Arc::new(store::save),
            start_engine: Arc::new(|shared, logger| {
                Engine::start(shared, logger).map(|engine| Box::new(engine) as Box<dyn RunningEngine>)
            }),
        }
    }
}

async fn drop_engine(engine: Option<Box<dyn RunningEngine>>) {
    if let Some(engine) = engine {
        let _ = tokio::task::spawn_blocking(move || drop(engine)).await;
    }
}

pub struct Supervisor {
    router: Arc<Router>,
    shared: Arc<Shared>,
    inner: Mutex<Inner>,
    reconcile_lock: AsyncMutex<()>,
    ops: Ops,
    started: Instant,
}

struct Inner {
    config: Config,
    engine: Option<Box<dyn RunningEngine>>,
    state: EngineState,
    problem: Option<String>,
    retry_at: Option<Instant>,
    links: Vec<LinkInfo>,
    /// How many moved downloads the log has mentioned.
    moved_logged: u64,
    /// The routes the router was last given, so unchanged ones aren't given again.
    last_routes: Option<(Vec<Route>, Mode)>,
}

impl Supervisor {
    /// Opens the listener that taken-over connections arrive on and loads the saved configuration.
    pub async fn new() -> std::io::Result<(Arc<Supervisor>, TcpListener)> {
        let listener = TcpListener::bind("0.0.0.0:0").await?;
        let config = tokio::task::spawn_blocking(store::load).await.unwrap_or_default();
        let supervisor = Self::with_parts(listener.local_addr()?.port(), config, Ops::live());
        Ok((supervisor, listener))
    }

    fn with_parts(listener_port: u16, config: Config, ops: Ops) -> Arc<Supervisor> {
        let shared = Arc::new(Shared::new(listener_port));
        let router = Arc::new(Router::new(RouterOptions::default(), Some(shared.clone())));
        Arc::new(Supervisor {
            router,
            shared,
            inner: Mutex::new(Inner {
                config,
                engine: None,
                state: EngineState::Off,
                problem: None,
                retry_at: None,
                links: Vec::new(),
                moved_logged: 0,
                last_routes: None,
            }),
            reconcile_lock: AsyncMutex::new(()),
            ops,
            started: Instant::now(),
        })
    }

    /// Runs until `stop` is notified, then switches combining off cleanly.
    pub async fn run(self: Arc<Self>, listener: TcpListener, stop: Arc<Notify>) {
        let accepting = tokio::spawn(self.clone().accept(listener));
        loop {
            self.reconcile().await;
            tokio::select! {
                _ = stop.notified() => break,
                _ = tokio::time::sleep(TICK) => {}
            }
        }
        accepting.abort();
        let _guard = self.reconcile_lock.lock().await;
        let engine = self.inner.lock().unwrap().engine.take();
        drop_engine(engine).await;
    }

    /// Carries each connection the engine turned around to its real destination.
    async fn accept(self: Arc<Self>, listener: TcpListener) {
        loop {
            let Ok((stream, peer)) = listener.accept().await else {
                tokio::time::sleep(Duration::from_millis(200)).await;
                continue;
            };
            let SocketAddr::V4(peer) = peer else { continue };
            // Anything that was not turned around by the engine is a stranger: close it.
            let Some(destination) = self.shared.nat.lock().unwrap().claim(peer) else { continue };
            let this = self.clone();
            tokio::spawn(async move {
                let _ = stream.set_nodelay(true);
                if let Ok((remote, lease)) = this.router.connect(destination).await {
                    let _ = relay(stream, remote, &lease).await;
                }
                this.shared.nat.lock().unwrap().release(peer, Instant::now());
            });
        }
    }

    /// Finds the links, updates the router, and starts or stops the engine as needed.
    async fn reconcile(&self) {
        let _guard = self.reconcile_lock.lock().await;
        self.reconcile_locked().await;
    }

    async fn reconcile_locked(&self) {
        let discover = self.ops.discover.clone();
        let found = match tokio::task::spawn_blocking(move || discover()).await {
            Ok(Ok(links)) => links,
            Ok(Err(error)) => {
                log(&format!("Looking for connections failed: {error}"));
                Vec::new()
            }
            Err(error) => {
                log(&format!("Looking for connections failed: {error}"));
                Vec::new()
            }
        };

        enum Action {
            Done,
            DropOnly { engine: Option<Box<dyn RunningEngine>>, log_off: bool },
            Start { dead: Option<Box<dyn RunningEngine>> },
        }

        let action = {
            let mut inner = self.inner.lock().unwrap();
            if inner.links != found {
                let names: Vec<String> = found.iter().map(|l| format!("{} ({})", l.name, l.address)).collect();
                log(&format!("Connections: {}", if names.is_empty() { "none".into() } else { names.join(", ") }));
                inner.links = found;
            }

            let routes = routes(&inner.config, &inner.links);
            let mode = inner.config.mode;
            self.shared.set_policy(Policy::new(&inner.config, routes.iter().map(|r| r.info.id.clone())));
            let have_routes = !routes.is_empty();
            let routes_changed = match &inner.last_routes {
                Some((prev_routes, prev_mode)) => *prev_mode != mode || *prev_routes != routes,
                None => true,
            };
            if routes_changed {
                inner.last_routes = Some((routes.clone(), mode));
                self.router.set_routes(routes, mode);
            }

            if !inner.config.enabled {
                let engine = inner.engine.take();
                let log_off = engine.is_some();
                inner.state = EngineState::Off;
                inner.problem = None;
                inner.retry_at = None;
                Action::DropOnly { engine, log_off }
            } else {
                let dead = if inner.engine.as_ref().is_some_and(|e| !e.is_running()) {
                    let dead = inner.engine.take();
                    inner.problem = Some("The packet engine stopped unexpectedly and is being restarted.".into());
                    log("The packet engine stopped unexpectedly.");
                    dead
                } else {
                    None
                };

                if !have_routes {
                    // Nothing to combine: step out of the way entirely until a link returns.
                    let engine = inner.engine.take().or(dead);
                    inner.state = EngineState::NoLinks;
                    Action::DropOnly { engine, log_off: false }
                } else if inner.engine.is_none() {
                    if inner.retry_at.is_some_and(|at| Instant::now() < at) {
                        Action::DropOnly { engine: dead, log_off: false }
                    } else {
                        inner.state = EngineState::Starting;
                        Action::Start { dead }
                    }
                } else {
                    inner.state = EngineState::On;
                    let moved = self.shared.moved.load(std::sync::atomic::Ordering::Relaxed);
                    if moved > inner.moved_logged {
                        let count = moved - inner.moved_logged;
                        let noun = if count == 1 { "download that was already running" } else { "downloads that were already running" };
                        log(&format!("Moved {count} {noun}; the programs reconnected through DualLink."));
                        inner.moved_logged = moved;
                    }
                    Action::Done
                }
            }
        };

        match action {
            Action::Done => {}
            Action::DropOnly { engine, log_off } => {
                drop_engine(engine).await;
                if log_off {
                    log("Combining switched off.");
                }
            }
            Action::Start { dead } => {
                drop_engine(dead).await;
                let start_engine = self.ops.start_engine.clone();
                let shared = self.shared.clone();
                let started = tokio::task::spawn_blocking(move || start_engine(shared, log))
                    .await
                    .unwrap_or_else(|e| Err(format!("The packet engine task failed: {e}")));

                let mut inner = self.inner.lock().unwrap();
                match started {
                    Ok(engine) => {
                        self.router.begin_session();
                        self.shared.routed.store(0, std::sync::atomic::Ordering::Relaxed);
                        self.shared.bypassed.store(0, std::sync::atomic::Ordering::Relaxed);
                        self.shared.moved.store(0, std::sync::atomic::Ordering::Relaxed);
                        inner.moved_logged = 0;
                        inner.engine = Some(engine);
                        inner.problem = None;
                        inner.retry_at = None;
                        inner.state = EngineState::On;
                        log("Combining switched on.");
                    }
                    Err(problem) => {
                        log(&format!("Combining could not start: {problem}"));
                        inner.problem = Some(problem);
                        inner.state = EngineState::Failed;
                        inner.retry_at = Some(Instant::now() + RETRY);
                    }
                }
            }
        }
    }

    pub fn status(&self) -> Status {
        use std::sync::atomic::Ordering::Relaxed;
        let inner = self.inner.lock().unwrap();
        let measured = self.router.statuses();
        let links = inner
            .links
            .iter()
            .map(|info| {
                measured.iter().find(|m| m.info.id == info.id).cloned().map_or_else(
                    || LinkStatus::idle(&inner.config, info.clone()),
                    |m| LinkStatus { info: info.clone(), enabled: inner.config.choice(&info.id).enabled, ..m },
                )
            })
            .collect();
        Status {
            version: env!("CARGO_PKG_VERSION").into(),
            state: inner.state,
            problem: inner.problem.clone(),
            config: inner.config.clone(),
            links,
            active_connections: self.router.active_connections(),
            routed_connections: self.shared.routed.load(Relaxed),
            bypassed_connections: self.shared.bypassed.load(Relaxed),
            moved_connections: self.shared.moved.load(Relaxed),
            uptime_ms: self.started.elapsed().as_millis() as u64,
        }
    }

    /// Answers one request from the app.
    pub async fn answer(&self, request: Request) -> Response {
        if request.protocol() != PROTOCOL {
            return Response::Error { message: "The app and the service are different versions. Restart DualLink.".into() };
        }
        if let Request::Apply { config, .. } = request {
            if let Err(message) = config.validate() {
                return Response::Error { message };
            }
            let _guard = self.reconcile_lock.lock().await;
            let save = self.ops.save.clone();
            let to_save = config.clone();
            match tokio::task::spawn_blocking(move || save(&to_save)).await {
                Ok(Ok(())) => {}
                Ok(Err(error)) => log(&format!("The configuration could not be saved: {error}")),
                Err(error) => log(&format!("The configuration could not be saved: {error}")),
            }
            {
                let mut inner = self.inner.lock().unwrap();
                inner.retry_at = None;
                inner.config = config;
            }
            self.reconcile_locked().await;
        }
        Response::Ok { status: Box::new(self.status()) }
    }
}

/// The links to use, in the user's order: links they have arranged first, then any others
/// found, leaving out the ones they switched off.
fn routes(config: &Config, found: &[LinkInfo]) -> Vec<Route> {
    let arranged = config.links.iter().filter_map(|c| found.iter().find(|l| l.id.eq_ignore_ascii_case(&c.id)));
    let others = found.iter().filter(|l| !config.links.iter().any(|c| c.id.eq_ignore_ascii_case(&l.id)));
    arranged
        .chain(others)
        .filter_map(|info| {
            let choice = config.choice(&info.id);
            choice.enabled.then(|| Route { info: info.clone(), weight: choice.weight, limit_mbps: choice.limit_mbps })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use duallink_core::{LinkChoice, LinkKind};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::mpsc;

    fn link(id: &str) -> LinkInfo {
        LinkInfo {
            id: id.into(),
            name: id.into(),
            description: String::new(),
            kind: LinkKind::Ethernet,
            if_index: 1,
            address: [10, 0, 0, 2].into(),
            gateway: [10, 0, 0, 1].into(),
        }
    }

    struct FakeEngine;

    impl RunningEngine for FakeEngine {
        fn is_running(&self) -> bool {
            true
        }
    }

    #[test]
    fn links_follow_the_users_order_and_new_ones_join_at_the_end() {
        let config = Config {
            links: vec![
                LinkChoice { weight: 4, ..LinkChoice::new("{WIFI}") },
                LinkChoice { enabled: false, ..LinkChoice::new("{PHONE}") },
                LinkChoice::new("{UNPLUGGED}"),
            ],
            ..Config::default()
        };
        let found = [link("{eth}"), link("{phone}"), link("{wifi}")];
        let routes = routes(&config, &found);
        let ids: Vec<&str> = routes.iter().map(|r| r.info.id.as_str()).collect();
        assert_eq!(ids, ["{wifi}", "{eth}"], "switched-off and missing links are left out");
        assert_eq!((routes[0].weight, routes[1].weight), (4, 1));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn status_returns_starting_immediately_while_engine_start_is_pending() {
        let discover_calls = Arc::new(AtomicUsize::new(0));
        let (entered_tx, entered_rx) = mpsc::channel::<()>();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let entered_tx = Mutex::new(Some(entered_tx));
        let release_rx = Mutex::new(release_rx);

        let discover_counter = discover_calls.clone();
        let ops = Ops {
            discover: Arc::new(move || {
                discover_counter.fetch_add(1, Ordering::Relaxed);
                Ok(vec![link("{eth}")])
            }),
            save: Arc::new(|_| Ok(())),
            start_engine: Arc::new(move |_, _| {
                if let Some(tx) = entered_tx.lock().unwrap().take() {
                    let _ = tx.send(());
                }
                let _ = release_rx.lock().unwrap().recv();
                Ok(Box::new(FakeEngine) as Box<dyn RunningEngine>)
            }),
        };

        let supervisor = Supervisor::with_parts(0, Config::default(), ops);
        let apply_sup = supervisor.clone();
        let apply_task = tokio::spawn(async move {
            apply_sup
                .answer(Request::Apply {
                    protocol: PROTOCOL,
                    config: Config { enabled: true, ..Config::default() },
                })
                .await
        });

        // Wait until the injected engine start is actively blocking on the blocking pool.
        entered_rx.recv_timeout(Duration::from_secs(2)).expect("engine start did not begin");

        // Status must return immediately with EngineState::Starting without waiting for engine start.
        assert_eq!(supervisor.status().state, EngineState::Starting);
        let status_response = supervisor.answer(Request::Status { protocol: PROTOCOL }).await;
        match status_response {
            Response::Ok { status } => assert_eq!(status.state, EngineState::Starting),
            Response::Error { message } => panic!("unexpected error: {message}"),
        }

        // Release the pending engine start and verify Request::Apply completes cleanly in 1 pass.
        release_tx.send(()).unwrap();
        let apply_response = apply_task.await.unwrap();
        match apply_response {
            Response::Ok { status } => assert_eq!(status.state, EngineState::On),
            Response::Error { message } => panic!("unexpected error: {message}"),
        }
        assert_eq!(discover_calls.load(Ordering::Relaxed), 1, "Request::Apply should reconcile once");
    }
}
