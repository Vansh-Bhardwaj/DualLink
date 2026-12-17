# Changelog

All notable DualLink changes are recorded here. Versions follow semantic versioning.

## 5.1.0-dev.3 - 2026-12-17

- Smart sharing uses every connection for speed tests and downloads that open more connections as they go. Before, loading one small page was taken as a measurement of how fast a connection was, so after a little browsing a whole speed test could run on one connection while the other carried nothing. Only transfers that stay heavy for a few seconds count now, connections that open together are shared out as they open, and a server that has carried a heavy transfer is no longer kept on one connection. Sign-ins still keep one address.
- Looking up which program opened a new connection no longer holds up the connections DualLink is already carrying: they can start and finish while the lookup runs.
- Only Windows and administrators can change DualLink's data folder now. Before, any account on the PC could add files there, where the service, which runs with system rights, reads its settings and writes its log. The service refuses links and files it can't trust, setup moves an untrusted folder aside and makes a clean one, and uninstalling never follows a link out of the folder.
- Slow work in the service no longer holds up connections: finding links, saving settings, starting and stopping the packet engine, and writing the log each run apart from the traffic. The app gets an answer while combining is still starting, and unchanged links are no longer applied again every two seconds.
- The window does less while nothing happens. It looks for open programs only on the Programs page and reads the log only on Activity, only when it has grown, and only its end; and it redraws only when something it shows has changed. The notification-area menu keeps its live speeds.
- The app and the service share one copy of the helpers for the data folder, program paths and unmeasured connections.
- The tag check also compares a development tag with `VERSION`, and reads the tag name as data rather than as part of its script.

## 5.1.0-dev.2 - 2026-12-02

- The notification-area menu shows what DualLink is doing and switches it from there: the combined speed beside DualLink's mark, a tick for combining, a submenu with the current way of spreading traffic, and each connection in its colour with its speed. A connection's dot is filled while it is used and hollow while it isn't; choosing it switches it. The icon is in colour while combining and grey while not, and its tooltip gives the speed. The menu follows the service even while the window is closed.
- Smart sharing measures how fast each connection carries data each way, a second at a time, and notices when a server is in the middle of a big upload or download. New connections to it go where they should get the most speed that way, instead of being spread by count alone or kept on the connection the server used before. In a speed test over Ethernet and a phone hotspot, every upload connection could land on the hotspot, which uploads at about a tenth of the Ethernet's speed, and the upload measured 4 Mbps; uploads now go to the Ethernet while the hotspot still takes its share of downloads. A connection not yet measured that way is tried first, and measurements are forgotten after a minute without use. Sign-ins and light browsing are placed as before.
- The overview is redrawn around the combined speed. Each connection's line is drawn by the graphics card, and everything in it follows a measurement: a line is as thick and bright as its share of the session's busiest moment, its packets travel faster the more it carries and stand still when nothing flows, and the point where the lines meet shines as brightly as all of them together. Off, the lines are thin and dim. Under it, one bar splits the traffic between connections, with each connection's speed, share and response time beneath (press one for its settings); a chart of the last minute stacks each connection in its colour on labelled gridlines and reads out any second the pointer is over; and a row counts what was downloaded and uploaded, connections open now, and downloads moved over. The picture only redraws while something moves, so an idle window costs nothing; while combining at full speed it used about 1% of the processor and under 1% of the graphics card here.
- Connection colours are retuned so that neighbouring connections stay apart for colour-blind readers and every colour holds 3:1 contrast on its panel, in light and dark. Amber and cyan still come first.
## 5.1.0-dev.1 - 2026-12-02

- Downloads that were already running when combining switched on are combined without pausing them. DualLink reads how fast each running connection is receiving, and ends the busy ones once, as a dropped connection would end, so their programs reconnect through DualLink. Quiet connections are left alone, a server's connections are only moved once every two minutes, and IPv6 downloads are only moved when Prefer IPv4 is on. The same happens when a program is added or a connection joins. **Move downloads already running** in Settings switches it off; Activity counts the downloads moved.
- Smart sharing spreads a download that opens several connections at once even in the first 15 seconds after switching on. Before, everything opened in that time stayed on the first connection, so a download resumed right after switching on was never combined.
- Updates the interface framework to its 2 December revision (about 1,650 changes: paint, scrolling, focus, accessibility and Windows window fixes), the notification-area icon library to 0.27, and the other crates to their latest compatible releases. The Windows API crates stay on the version the framework and the packet driver library use, so only one copy is built.
- The installer is about 25 MB smaller and no longer installs the Visual C++ runtime: the app and the service now carry the C runtime inside them.
- Removes the DualLink 4 app, its tests and build script, and the ProxiFyre and .NET files from the repository. CI and the candidate build now build only DualLink 5, CodeQL scans the Rust code, Dependabot watches the Rust crates, and the tag check reads the version from `Cargo.toml`.
- The service reuses a copy of Windows' connection table for half a second when looking up which program owns a connection it already lists, so checking many running connections at once costs one read of the table instead of one each. New connections are always looked up afresh.

## 5.0.0 - 2026-11-17

- DualLink 5: a native rewrite that combines any number of connections, for everything on the PC or only chosen programs, with one small background service and a new window. See [the release notes](docs/RELEASE_NOTES_5.0.0.md) and the dev entries below.
- The README, privacy statement and security policy describe DualLink 5. Packaging lists every Rust crate in the third-party notices and writes an SPDX software bill of materials.

## 5.0.0-dev.3 - 2026-11-17

- Smart sharing now spreads a download or speed test that opens many connections to one server across the links. Before, it kept every connection to a server on the link it used first, so those never combined. Sign-ins, which connect one after another, still keep one address.
- Activity no longer counts the service's own outgoing connections as left alone.
- The on/off control is a solid indigo pill with a standard switch, replacing the liquid-metal edge.
- The overview shows a card per connection with its speed, share of traffic and response time.
- Recent events scroll inside a fixed-height box.

## 5.0.0-dev.2 - 2026-11-17

- Long pages scroll again: the content of every scroll area was stretched to its visible height, so Settings and Activity could be cut off with no way to reach the rest.
- Activity and the overview no longer show the previous session's counts and totals once combining is off.

## 5.0.0-dev.1 - 2026-11-17

- Begins the DualLink 5 rewrite as a fully native app. The DualLink 4 app stays in the tree until the new one has passed live testing.
- Combines any number of connections: Ethernet, Wi-Fi, phones on USB, and mobile data, each tied to its adapter so two phones handing out the same address range don't collide.
- Combines for everything on the PC, with a list of programs to leave alone, or only for chosen programs.
- Replaces the separate filter service with one background service that watches packets and carries connections itself. If it stops, the adapters return to normal with nothing left pointing at it. No administrator prompt on each start.
- Keeps browsers on traffic that can be combined by turning away QUIC and IPv6 for combined programs; both can be switched off.
- New window: each connection is a thin line of its own colour running into one line that ends at the combined speed, with pulses of light travelling along each line, faster the more it carries. Pulses stay still when Windows asks for less motion. Laid out like a native desktop app: connections in a sidebar, a raised main panel, and settings in grouped cards with the platform's own switches and segmented controls. The on/off control wears a band of moving liquid metal while combining. DualLink 4's indigo and connection colours carry over, in light and dark.
- Programs show as the icon and name Windows gives them. Programs open on screen are offered with one click. Everything and Only chosen each keep their own list.
- DualLink draws its own title bar, keeps the Windows snap and resize behaviour, and fits any window size: the sidebar narrows to icons and the speed moves above the lines in a small window.
- Pages for Overview, Programs, Settings and Activity. Settings brings back opening with Windows, staying in the notification area when closed, appearance, update checks and the log folder; Activity shows each connection's details and the service's recent events.
- A notification-area icon opens the window, switches combining on or off, and quits.
- Shows this PC's connections even while the service isn't running.
- The installer now ships DualLink 5: the app, the service and the network driver. It removes DualLink 4's parts and no longer installs ProxiFyre. `tools\Package-Native.ps1` builds it.
- First live check on Windows 11 with Ethernet and Wi-Fi: combining switched on and off, connections spread across both links, downloads completed, and traffic returned to normal when switched off.
- Not yet in this build: automatic updates (Settings links to the releases page), sleep and cable-unplug testing, and per-crate third-party notices for the native build.

## 4.2.0-dev.1 - 2026-10-12

- Explains when a selected app's downloads are not reaching DualLink: connections opened before **Start** stay on normal routing until the download is paused and resumed, and a single connection can only use one link. JDownloader users are pointed to its chunk setting.
- Stacks Ethernet and Wi-Fi in the speed graph, adds average and peak speed, shows how much faster both connections were than the busier one alone, and gives each connection's share and response time.
- Uses plain language throughout the main window, settings, and details, with units on every speed and a guide line for first-time use.

## 4.1.0 - 2026-10-07

- Replaces the dashboard with a compact links, speed, and apps view, short labels, real executable icons, and on-demand settings.
- Scans Windows registrations, known install folders, and running supported apps; absent launchers no longer appear by default. Retains custom apps and provides Scan and Add.
- Reconciles stopped helper sessions, bounds filter recovery, serializes route updates, and restores confirmed settings after a rejected change.
- Reports real watchdog health, preserves retired-route traffic totals, resets graphs when the traffic scope changes, and discards damaged helper connections.
- Moves app discovery, adapter sampling, icon loading, and settings writes away from the UI thread; virtualizes the app list.
- Shares one routing core between the desktop and helper, retries multiple IPv4 DNS answers, preserves request-side TCP half-close responses, and separates speed caps from connection sharing.
- Adds window failure tests, installed-app and IPC regressions, durable bounded local logs, and a repeatable loopback benchmark.
- Makes IPv4 TCP filtering explicit. Selected-app IPv6 is blocked by the filter to allow IPv4 fallback; UDP is outside DualLink's routing scope.

## 4.0.0 - 2026-08-31

- Runs the desktop interface with ordinary user permissions and elevates only the short-lived local network helper after **Enable boost** is selected.
- Applies per-route speed changes live, supports either connection by itself, and keeps Smart, Balanced, and Backup routing responsive as adapters change.
- Protects recovery state with machine-wide ACLs, bounded IPC, exact client-process checks, verified service transitions, and an independent fail-safe watchdog.
- Reduces interface stalls, routing allocations, background process work, and stale limiter waits.
- Finishes the v4 interface with embedded Inter typography, keyboard focus, accessible control sizes, higher-contrast dropdowns, full-name tooltips, and compact-window support.
- Adds explicit local alpha, beta, release-candidate, and stable build gates with an offline installer, SPDX SBOM, SHA-256 checksums, and exactly three project-owned release files.

## 4.0.0-beta.1 - 2026-08-31

- Promoted the completed DualLink 4 architecture to beta after full routing, security, recovery, accessibility, packaging, and release-asset validation.
- Added bounded service IPC, protected machine-wide recovery state, verified stop/start transitions, and watchdog-safe failure reporting.
- Confirmed live manual speed changes, Wi-Fi-only routing, route churn, application target updates, and 120-connection cleanup under regression tests.

## 4.0.0-alpha.3 - 2026-08-31

- Moved packet-filter control, local routing, and recovery into a short-lived elevated helper while the desktop interface now runs with ordinary user permissions.
- Added authenticated, bounded local IPC tied to the exact requesting process, with a versioned protocol and fail-safe restoration when either side exits.
- Restricted active filter configuration files to administrators and SYSTEM while temporary local proxy credentials exist, then restored the original access rules.
- Kept an independent elevated watchdog alive for recovery if the interface or helper stops unexpectedly.
- Reduced routing allocations, bounded retired-route history, serialized recovery, and made live speed-limit changes release stale waits immediately.
- Improved keyboard focus, control sizing, dropdown contrast, text truncation, tooltips, and compact-window layout.
- Added local alpha, beta, and stable branch gates plus reproducible three-file release validation.

## 4.0.0-alpha.2 - 2026-08-31

- Moved running-application discovery off the interface thread so inspecting Windows processes cannot stall animation, input, or scrolling.
- Inspect executable paths only for process names that require exact-path matching instead of opening every running process.
- Reuse network-adapter handles between dashboard samples while retaining immediate refresh after Windows reports a network change.
- Reduced background application scans while keeping active download detection responsive.

## 4.0.0-alpha.1 - 2026-08-31

- Added a Smart-mode compatibility guard that keeps startup sign-in traffic on the primary connection before using both links.
- Keep repeated connections to the same destination on one public route for ten minutes, reducing address changes during authenticated and stateful traffic.
- Preserve live manual route limits: choosing a route speed still switches to Balanced mode, where changes apply immediately without destination affinity.
- Added a bounded, expiring destination-memory cache that is cleared on shutdown and when a route is removed.
- Introduced a coherent type scale based on embedded Inter, tabular throughput numerals, calmer labels, and clearer plain-language Smart-mode state.
- Documented the Apple, Google, and Microsoft design principles used without redistributing proprietary fonts or imitating another platform.

## 3.1.1 - 2026-08-31

- Fixed nearby Wi-Fi names losing their first two characters by matching the native Windows structure layout exactly.
- Wait for Windows to finish each requested Wi-Fi scan before displaying results, preventing stale or incomplete network lists.

## 3.1.0 - 2026-08-31

- Added an in-app Wi-Fi network drawer using the native Windows WLAN service: saved networks connect directly, while new password entry stays in the Windows network picker.
- Upgraded the Stable update channel from a release-page link to a confirmed download, exact release-asset selection, SHA-256 verification, routing restoration, and installer launch flow.
- Kept Preview useful for inspecting development tags while reserving installable packages for substantial stable releases.
- Added installer maintenance detection for an existing DualLink AppId with visible Update/reinstall, Repair, and Uninstall choices, while preserving the previous install path, Start menu group, and shortcut choices.
- Detected supported multi-process download managers together with their background download engines, so the process that owns the real download connections is routed instead of only its launcher.
- Made setup open DualLink in its existing installer security context, preventing the confusing second elevation failure after installation.

## 3.0.0 - 2026-08-30

- Added accurate selected-application download, upload, connection, and per-route contribution evidence for each boost.
- Added independent live Mbps controls for Ethernet and Wi-Fi, including Off and Full speed; established transfers react without restarting the app, proxy, or filter.
- Made a manual route-speed choice switch to Balanced mode automatically so the user's selected capacities take control immediately.
- Made Balanced routing favor the route with the higher selected speed and kept Smart routing aware of each route's capacity, quality, and active load.
- Added a running-application picker and live target changes that preserve established transfers.
- Kept turned-off routes visible while their existing connections drain, with byte-accurate accounting until completion.
- Strengthened route/filter recovery, secure local proxy authentication, full-path application matching, watchdog validation, bounded connection cleanup, and automatic adapter refresh.
- Simplified the main interface, kept diagnostics on demand, and improved notification-area status and controls.

## 3.0.0-dev.5 - 2026-08-30

- Turning a link off now keeps its existing sessions visible as draining, continues byte-accurate accounting until they finish, and still prevents new connections from using that link.
- Added a 120-connection soak test that proves exact connection accounting and complete client-task cleanup after concurrent traffic.
- Replaced the misleading route-share buttons with independent 0–500 Mbps route controls; Off disables new sessions, Full removes the cap, and every intermediate value throttles that route's active download and upload traffic immediately.
- Made Balanced routing distribute new connections in proportion to each route's live speed setting, while Smart routing uses the same setting in its load score.
- Simplified the connection pane to compact independent Mbps dropdowns plus Automatic and Mode controls, removing the combined total limiter.

## 3.0.0-dev.4 - 2026-08-30

- Application selections now update the filter in place while the local proxy and established downloads keep running; the original recovery state remains intact.

## 3.0.0-dev.3 - 2026-08-30

- Added a plain-language “This boost” summary with byte-accurate download, upload, and successful-connection contribution for each link, plus regression coverage that proves the evidence resets for every boost.

## 3.0.0-dev.2 - 2026-08-30

- Added an on-demand running-application picker with a file-browse fallback, keeping local process discovery out of background polling and documenting its privacy behavior.

## 3.0.0-dev.1 - 2026-08-30

- Opened the DualLink 3.0 development line around accurate app-scoped traffic intelligence, clearer connection evidence, and stronger recovery behavior.
- Kept one shared upload/download bandwidth limit and intentionally excluded per-application setting profiles and settings import/export.
- Added byte-accurate per-route upload and download accounting inside the local proxy, and switched the dashboard, graph, and tray to selected-application traffic while boost is active.
- Added per-route successful-connection evidence so Details and the tray can confirm when both links have actually carried selected-app sessions.
- Replaced session-count guesses in diagnostics with authoritative per-route contribution evidence and a plain explanation of single-connection limits.
- Added duplicate-safe custom application selection and a quiet Remove action for custom targets, without adding per-application settings profiles.

## 2.3.0-dev.3 - 2026-08-29

- Replaced the download-only limiter with one combined bandwidth limit shared by upload and download traffic.
- Added smoothed real-session connection latency and quality labels to route status and Smart routing decisions.
- Added plain-language checks for each selected connection, DNS, route independence, the application filter, and active session distribution.
- Added automatic adapter refresh after cable, hotspot, address, sleep, and wake network changes.
- Kept routing alive on one available connection and automatically reintroduced a recovered route for new sessions.
- Added restrained tray notifications for connection loss, recovery, and filter-service recovery.
- Hid technical activity behind an explicit control while keeping diagnostic results readable by default.
- Added a compact one-minute Ethernet and Wi-Fi traffic history without additional network probes.
- Added manual Stable and Preview update checks; updates never download or install silently.
- Made the traffic history time-based while minimized and made settings updates crash-safe through same-directory atomic replacement.
- Preserved temporarily disconnected adapter choices and route weights so automatic recovery cannot be undone by another settings change.
- Added smoothed per-route connection reliability so Smart routing remembers intermittent failures after a short quarantine expires.
- Cancelled and drained the opposite relay as soon as either side of a proxied connection closes, preventing idle transfer tasks and rented buffers from lingering.
- Made the tray quality summary report unstable, fair, and slow routes instead of describing every available route as healthy.
- Hardened the emergency watchdog so it rejects corrupted or redirected recovery paths before touching the filter service or configuration files.
- Stopped destination refusals and app shutdown cancellation from lowering a connection's reliability or falsely quarantining a healthy route.
- Added bounded retry backoff after controller failures to avoid rapid filter-service churn, while allowing an explicit re-arm to retry immediately.
- Corrected the active status when only Ethernet or only Wi-Fi is currently available, and surfaced restoration failures without crashing the UI event loop.
- Ensured Exit still completes when foreground restoration fails so the independent watchdog can perform its recovery pass instead of leaving a half-closed window.
- Made development installers, checksums, and SBOM metadata carry the exact preview identity while retaining a Windows-compatible numeric file version.

## 2.3.0-dev.2 - 2026-08-29

- Added Smart, Balanced, and Backup connection behaviors with live switching.
- Added per-route load tracking, failure cooldown, and automatic healthy-link failover.
- Secured the local SOCKS endpoint with random per-session username/password authentication and a dynamic loopback port.
- Bounded local proxy concurrency and added a handshake deadline to resist stalled-client resource exhaustion.
- Matched custom applications and the detected browser by full executable path in addition to process name.
- Replaced the second full WPF recovery process with a trimmed, self-contained watchdog; measured working set fell from about 146 MB to 23 MB.
- Reduced background process scanning and slowed refresh work while the window is hidden.
- Disabled ReadyToRun for the desktop publish to favor package and working-set efficiency.
- Constrained elevated recovery to the expected DualLink and ProxiFyre paths and made active config writes atomic.
- Added deterministic, privacy-safe UI snapshots plus Windows CI, CodeQL, Dependabot, and an attested manual candidate build.
- Replaced the letter-based shell icon with an original two-routes-to-one confluence mark and exact multi-resolution Windows ICO frames.
- Added a branded notification-area menu plus live hover details for combined download, upload, active sessions, and routing mode.
- Expanded integration tests for proxy authentication, failed-route quarantine, and full-path matching.
- Clarified the SOCKS credential gate and added malformed-protocol regression coverage for a clean CodeQL security scan.

## 2.2.0 - 2026-08-29

- Embedded the Inter 4.1 type family and retuned hierarchy, weights, line spacing, and text colors for calmer desktop reading.
- Fixed adapter dropdown entries displaying `DualLink.LinkInfo`; network choices now show human-readable names and descriptions.
- Added connected Wi-Fi SSID discovery, so hotspot and wireless choices use the actual network name.
- Added live upload usage alongside download usage for each link and for the combined connection mix.
- Added a live download speed limiter with simple 25–300 Mbps presets to leave bandwidth for streaming, calls, and browsing.
- Replaced technical route multipliers with plain-language shares and clearer connection copy.
- Added repository screenshots, an architecture visual, and a limiter timing integration test.

## 2.1.0 - 2026-08-28

- Reworked the interface into a quiet utility pane and a single application list with clearer hierarchy, restrained color, and native-feeling controls.
- Added live combined throughput and kept diagnostics, IP addresses, and activity logs in an on-demand drawer.
- Added an AGPL-3.0 project license, privacy and security policies, installation disclosure, corrected third-party notices, SPDX SBOM, and release checksums.
- Documented the Windows Packet Filter driver and Inno Setup restrictions that apply before commercial distribution.
- Preserved live route switching, automatic browser discovery, tray behavior, watchdog recovery, and 2.0.1 service recovery.

## 2.0.1 - 2026-08-28

- Fixed a false green “BOOSTING” state when the application filter service had stopped.
- Added a two-second health check and automatic filter-service recovery.
- Serialized timer, target-selection, arm/disarm, and shutdown operations to prevent service stop/start races.
- Remembered the armed state across updates and restarts; explicit Exit and Restore still clears it.

## 2.0.0 - 2026-08-28

- Rebuilt the interface around two focused surfaces: connection mix and applications.
- Moved IP addresses, filter state, and activity logs into an on-demand Details drawer.
- Added automatic discovery of the Windows default browser.
- Added live route updates, including a zero-weight/off state for either link.
- Added close-to-tray behavior with Open, Arm/Disarm, and Exit/Restore actions.
- Added fail-safe restoration on exit and watchdog recovery after an unexpected stop.
- Added a self-contained win-x64 publish profile and offline Windows installer.
- Added an integration test for dual-link rotation and live single-link switching.
