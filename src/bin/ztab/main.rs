//! ZTab: a Windows-style Alt+Tab (Option+Tab) window switcher for macOS.
//!
//! Hold Option, press Tab to open the switcher showing every window (grouped by app),
//! keep pressing Tab / Shift+Tab (or arrows) to move, release Option to switch.
//! Click a tile with the mouse while holding Option to switch to it. Esc cancels.
//! Option+` opens the switcher for the frontmost app's windows only.
//!
//! Main-thread rule: nothing on the main thread may wait on another app, make an Accessibility
//! call, capture the screen or touch the disk. The keyboard event tap runs on its own
//! `ztab-tap` thread and queues its events to the main queue, so a busy main thread never holds
//! the keyboard; it only delays ZTab's reaction. The window list comes from the persistent
//! [`model::WindowModel`] (fed by background threads), thumbnails and icons load on background
//! queues, focusing runs on the [`windows::Focuser`] threads and the log is written by a logger
//! thread. A [`sysstate::StallDetector`] logs every main-thread stall. Background work
//! (thumbnail refresh, the model's safety-net rescans) pauses while nobody can see the screen or
//! the user is away, and the periodic timers slow down meanwhile.

use std::cell::{Cell, OnceCell, RefCell};
use std::collections::HashSet;
use std::io::Write as _;
use std::ptr::NonNull;
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use block2::RcBlock;
use dispatch2::{DispatchQoS, DispatchQueue, DispatchTime, GlobalQueueIdentifier};
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, NSObject, NSObjectProtocol, ProtocolObject, Sel};
use objc2::{AnyThread, MainThreadMarker, MainThreadOnly, define_class, msg_send, sel};
use objc2_app_kit::{
    NSApplication, NSApplicationActivationPolicy, NSApplicationDelegate, NSImage, NSMenu, NSMenuDelegate, NSMenuItem,
    NSStatusBar, NSStatusItem, NSVariableStatusItemLength, NSWorkspace, NSWorkspaceScreensDidSleepNotification,
    NSWorkspaceScreensDidWakeNotification, NSWorkspaceSessionDidBecomeActiveNotification,
    NSWorkspaceSessionDidResignActiveNotification,
};
use objc2_core_foundation::{CFAbsoluteTimeGetCurrent, CFRunLoop, CFRunLoopTimer, kCFRunLoopCommonModes};
use objc2_foundation::{
    NSDistributedNotificationCenter, NSNotification, NSNotificationName, NSOperationQueue, NSString, NSTimer,
};

use ztab::{
    health, hotkey, model, reopen, settings, settings_window, setup, setup_window, sysstate, thumbs, ui, windows,
};

use hotkey::{Binding, Hotkey, HotkeyEvent, HotkeyHandle, Mods, Which};
use model::{ModelEvent, OwnWindow, Snapshot, WindowModel};
use settings::{FirstLaunch, LoginApplied, PanelScreen, Paths, Record, Settings, Writer};
use settings_window::{MsgKind, SettingsEvent, SettingsWindow};
use setup::{GrantAction, Perm, Polled, Primary};
use setup_window::{SetupEvent, SetupWindow};
use sysstate::{Activity, IconPrefetcher, SecureInput, StallDetector};
use thumbs::Thumbnailer;
use ui::{Switcher, Tile};
use windows::{FocusStage, Focuser, WinInfo};

mod diag;
mod lifecycle;
mod logging;
mod menu;
mod session;
mod settings_ctl;
mod setup_ctl;
mod upkeep;

use diag::*;
use lifecycle::*;
use logging::*;
use menu::*;

/// Thumbnails are captured to fit this many points (2x pixels) — about the largest tile size.
const THUMB_MAX_W: f64 = 300.0;
const THUMB_MAX_H: f64 = 190.0;
/// Background thumbnail refresh: period, maximum age of an on-screen window's thumbnail, and
/// captures started per tick.
const REFRESH_EVERY_S: f64 = 2.0;
const REFRESH_MAX_AGE: Duration = Duration::from_secs(8);
const REFRESH_BUDGET: usize = 3;
/// When the panel appears, windows whose thumbnail is missing or older than this are captured
/// (a quick tap that never shows the panel captures nothing).
const SHOW_CAPTURE_MAX_AGE: Duration = Duration::from_secs(3);
/// Timer slack macOS may use to coalesce ZTab's periodic wake-ups with others.
const TIMER_TOLERANCE_S: f64 = 0.5;
/// Watchdog period while ZTab runs normally.
const WATCHDOG_EVERY_S: f64 = 1.5;
/// While background work is paused, one timer does the watchdog and the activity read: every
/// `IDLE_TICK_S` while the user is idle (any ⌥Tab resumes at once), every `SCREEN_OFF_TICK_S`
/// while the screen is off (locked, displays asleep, session switched out), which notifications
/// normally end before the next tick.
const IDLE_TICK_S: f64 = 10.0;
const SCREEN_OFF_TICK_S: f64 = 30.0;
/// A window that became current is captured this long afterwards (unless a fresh thumbnail
/// exists), so a window minimized while focused (Cmd+M, no FocusLeft) still has a real image.
const FOCUSED_CAPTURE_AFTER: Duration = Duration::from_millis(1000);
const FOCUSED_CAPTURE_MAX_AGE: Duration = Duration::from_secs(3);
/// Main-thread stall detector: a unit of main-thread work longer than this is a stall. The
/// summary interval can be changed with `--stall-summary-s`; `--stall-period-ms` adds the probe
/// mode (see `sysstate::StallDetector`).
const STALL_THRESHOLD_MS: u64 = 50;
const STALL_SUMMARY_S: u64 = 600;
/// Status-bar symbols: normal, and while secure input keeps ⌥Tab from reaching ZTab.
const SYMBOL_NORMAL: &str = "rectangle.on.rectangle";
const SYMBOL_SECURE: &str = "lock.rectangle.on.rectangle";
/// The status menu item that opens the Set up window.
const SETUP_MENU_TITLE: &str = "Set Up ZTab…";
/// The Set up window's line after the first launch's "Start ZTab when I log in" was answered yes
/// and the agent could not be written (see `State::answer_login`). One line of the window's width;
/// the Settings message adds the error.
const LOGIN_NOTE_SETUP_FAILED: &str = "ZTab could not turn on start at login; it asks again at its next launch.";

/// The first launch's start-at-login answer in this run when it could not be carried out, shown
/// until the user changes the Settings box (see `State::show_login_note`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
enum LoginNote {
    #[default]
    None,
    /// The agent could not be written (the error): it stays off and the next launch asks again.
    Failed(String),
}

impl LoginNote {
    /// The Set up window's line.
    fn setup(&self) -> (&'static str, MsgKind) {
        match self {
            LoginNote::None => ("", MsgKind::Info),
            LoginNote::Failed(_) => (LOGIN_NOTE_SETUP_FAILED, MsgKind::Error),
        }
    }

    /// The Settings window's message.
    fn settings(&self) -> (String, MsgKind) {
        match self {
            LoginNote::None => (String::new(), MsgKind::Info),
            LoginNote::Failed(e) => (
                format!("ZTab could not turn on start at login ({e}). It asks again at its next launch."),
                MsgKind::Error,
            ),
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Switcher state
// ---------------------------------------------------------------------------------------------

struct State {
    mtm: MainThreadMarker,
    switcher: Switcher,
    thumbs: Thumbnailer,
    icons: IconPrefetcher,
    /// Started once Accessibility is granted (or right away for the diagnostics modes).
    model: RefCell<Option<Rc<WindowModel>>>,
    model_ready_logged: Cell<bool>,
    /// "first ⌥Tab usable" was logged.
    usable_logged: Cell<bool>,
    /// Windows currently offered by the switcher (same order as the tiles).
    wins: RefCell<Vec<WinInfo>>,
    /// Tiles built for the current session but not shown yet (show is delayed).
    pending_tiles: RefCell<Option<Vec<Tile>>>,
    /// The current session's panel shows on the display containing this point (CG global
    /// coordinates: the focused window's center); `None`: the display with the mouse pointer.
    panel_anchor: Cell<Option<(f64, f64)>>,
    /// Tile indices whose app icon was not loaded yet when the session opened.
    icon_missing: RefCell<HashSet<usize>>,
    /// Tile indices whose window was closed during the session: faded, skipped by Tab, never
    /// switched to.
    closed: RefCell<HashSet<usize>>,
    selected: Cell<usize>,
    /// MRU order of `wins` (indices), for the capture order when the panel appears.
    mru_order: RefCell<Vec<usize>>,
    /// Bumped every time a session opens or ends; stale async work compares against it.
    generation: Cell<u64>,
    /// True between Open and Commit/Cancel.
    active: Cell<bool>,
    /// When the current session opened (for the "panel shown" latency), and how long its Open
    /// waited between the event tap and the main thread.
    opened_at: Cell<Option<Instant>>,
    open_tap_ms: Cell<Option<f64>>,
    /// Thumbnails that landed while the current session's panel was up: (wid, ms after the
    /// Open), for the `panel hidden` line.
    session_landed: RefCell<Vec<(u32, f64)>>,
    /// The event tap (on its own `ztab-tap` thread) once installed, and whether an install is
    /// under way.
    hk_handle: Cell<Option<HotkeyHandle>>,
    hk_installing: Cell<bool>,
    /// Tap events handled here so far (compared with the tap's count by the watchdog).
    hk_handled: Cell<u64>,
    /// Tap-thread panics already logged (`HotkeyHandle::panics`).
    hk_panics_seen: Cell<u32>,
    /// Tap session number of the current switcher session.
    tap_session: Cell<u64>,
    menu: RefCell<Option<MenuParts>>,
    install_failed_logged: Cell<bool>,
    /// Secure input state last shown in the menu (`None` = off).
    secure: RefCell<Option<SecureInput>>,
    /// Run-loop stall detector, plus the probe one with `--stall-period-ms`.
    stall: RefCell<Vec<StallDetector>>,
    /// Window switching (off the main thread).
    focuser: Focuser,
    /// Why background work is paused (None: running). See `update_pause`.
    paused: Cell<Option<&'static str>>,
    /// The current pause had a screen-off reason at some point (resuming rescans every app).
    pause_rescan: Cell<bool>,
    /// Latest session activity applied, and the slot the background reads fill.
    activity: Cell<Activity>,
    activity_slot: Arc<Mutex<ActivitySlot>>,
    /// The periodic timers and how they are set up (see `schedule_timers`).
    timers: RefCell<Vec<Retained<NSTimer>>>,
    timer_mode: Cell<Option<TimerMode>>,
    /// From NSWorkspace notifications.
    displays_asleep: Cell<bool>,
    session_active: Cell<bool>,
    /// Idle time after which background work pauses (`--idle-pause-s`, default 120 s).
    idle_limit_s: Cell<f64>,
    /// Last time the user opened the switcher (counts as input for the idle pause).
    user_active_at: Cell<Option<Instant>>,
    ws_observers: RefCell<Vec<Retained<ProtocolObject<dyn NSObjectProtocol>>>>,
    /// The settings in effect (the show delay is read at every Open; the shortcuts live in the
    /// tap, see `apply_settings`), where they are stored, and the thread that writes them.
    settings: RefCell<Settings>,
    paths: Paths,
    writer: Writer,
    /// The Settings window, built the first time it is opened, then kept.
    settings_win: RefCell<Option<Rc<SettingsWindow>>>,
    /// Start-at-login state last read from the agent file (None: not read yet).
    login_state: RefCell<Option<settings::LoginState>>,
    /// The first launch's start-at-login answer could not be carried out, until the user changes
    /// the box: the Set up and Settings windows say so (see `show_login_note`).
    login_note: RefCell<LoginNote>,
    /// The first launch's question ("Start ZTab when I log in" in the Set up window) is open in
    /// this run: the window shows the box, and closing it answers (see `answer_login`).
    login_ask: Cell<bool>,
    /// The "Set up ZTab" window, built the first time it is shown, then kept.
    setup_win: RefCell<Option<Rc<SetupWindow>>>,
    /// ZTab's windows that were closed (Settings, Set up) and not shown since: never listed in
    /// the switcher, whatever AppKit's visibility says while a close is under way (a key change
    /// can arrive in the middle of it).
    own_closed: Cell<[bool; 2]>,
    setup: RefCell<SetupCtl>,
    /// The health check run when ZTab is opened by hand (see `health_check`).
    health: RefCell<HealthCtl>,
    /// The Settings window shows a health status: the login state read afterwards does not
    /// replace it with its warning (the status says it). Until the window closes.
    status_shown: Cell<bool>,
    /// When the window model was started (the health check notes a model not ready for long).
    model_started_at: Cell<Option<Instant>>,
}

/// What started a health check.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Trigger {
    /// A launch by hand (or after a health restart).
    Launch,
    /// The reopen event: the user opened this same copy again (Finder, Spotlight, `open`).
    Reopen,
    /// A second process (pid) asked through the socket: the same binary, or one that asked this
    /// one to stay (right after login, or a ZTab that lost its lock file handing over).
    Request(i32),
}

/// The health check's state (see `State::health_check`).
#[derive(Default)]
struct HealthCtl {
    /// A check is under way; `again` asks for another once it is done.
    running: bool,
    again: Option<Trigger>,
    /// The check under way shows its result even when all is well (one trigger was not quiet;
    /// see `health::Feedback`).
    show: bool,
    /// Re-runs while the tap was being installed.
    tap_waits: u32,
    /// This process comes from a health restart (its reason): no second restart for the tap.
    restarted_for: Option<String>,
    /// What this launch did that the first status shows (a takeover, a health restart).
    launch_notes: Vec<String>,
    /// `--inject-health tap` (tests): the tap counts as not responding.
    inject_tap: bool,
}

/// The Set up window's state (see `setup.rs`).
#[derive(Default)]
struct SetupCtl {
    /// "Grant…" clicks in this run: Accessibility, Screen Recording.
    clicks: [u32; 2],
    /// The newest status check (off the main thread, about every second while the window is
    /// open); when the window opens, what this process knows without asking (`setup_known`).
    last: Option<Polled>,
    /// A status check arrived since the window opened (`last` is from this opening).
    checked: bool,
    /// Screen Recording as this process saw it at launch (a later grant needs a restart).
    screen_at_launch: bool,
    /// Accessibility as this process saw it at launch.
    ax_at_launch: bool,
    /// This process comes from a setup restart made after Screen Recording was seen granted: it
    /// does not restart itself for Screen Recording again (see `setup::should_auto_restart`).
    restart_saw_screen: bool,
    /// The status checks' stop flag, while they run.
    poll_stop: Option<Arc<std::sync::atomic::AtomicBool>>,
    /// The first check since the window opened was logged (later ones only when they differ).
    poll_logged: bool,
    /// The app in front before the window opened (the focus goes back to it when the window
    /// closes and there is no window model to pick the most recent window).
    prev_front: Option<i32>,
    /// A restart is under way.
    restarting: bool,
    /// Accessibility was granted while the window was open and the tap is not live yet.
    await_tap: bool,
}

thread_local! {
    static STATE: OnceCell<Rc<State>> = const { OnceCell::new() };
}

/// Session activity read on a background queue, for the main thread.
#[derive(Default)]
struct ActivitySlot {
    /// The newest read not applied yet.
    latest: Option<Activity>,
    /// What the main thread last applied, and the idle limit (to tell whether a read changes the
    /// pause decision).
    applied: Activity,
    idle_limit_s: f64,
}

impl ActivitySlot {
    /// Whether `a` may change the pause decision against what was applied.
    fn decisive(&self, a: &Activity) -> bool {
        let idle = |x: &Activity| x.idle_s >= self.idle_limit_s;
        a.locked != self.applied.locked || a.off_console != self.applied.off_console || idle(a) != idle(&self.applied)
    }
}

/// How the periodic timers run (see `State::schedule_timers`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TimerMode {
    /// Watchdog every 1.5 s, refresh every 2 s.
    Normal,
    /// Paused, user idle: one combined tick every `IDLE_TICK_S`.
    Idle,
    /// Paused, screen off: one combined tick every `SCREEN_OFF_TICK_S`.
    ScreenOff,
}

fn state() -> Option<Rc<State>> {
    STATE.with(|s| s.get().cloned())
}

// ---------------------------------------------------------------------------------------------
// Entry points
// ---------------------------------------------------------------------------------------------

fn make_state(mtm: MainThreadMarker, paths: Paths, settings: Settings) -> Rc<State> {
    let switcher = Switcher::new(
        mtm,
        Box::new(|idx| {
            if let Some(st) = state() {
                st.on_click(idx);
            }
        }),
        Box::new(|idx| {
            if let Some(st) = state() {
                st.on_hover(idx);
            }
        }),
    );
    // The panel is a tree of Core Animation layers (nothing rasterised on this thread but small
    // label bitmaps), in sRGB like every bitmap it shows (no colour conversion in the commit; see
    // `thumbs::srgb`), and stays ordered in, transparent, between sessions (no window ordering
    // when ⌥Tab opens it). See ui.rs. `ZTAB_PANEL_MODE` (a `--panel-bench` variant name such as
    // `draw` or `tree+rgba8`) overrides it, for measurements.
    let mode = std::env::var("ZTAB_PANEL_MODE").ok().and_then(|s| BenchVariant::parse(&s)).unwrap_or(PANEL_MODE);
    switcher.set_layer_tree(mode.layers);
    switcher.set_keep_ordered_in(mode.keep);
    switcher.set_backing_8bit(mode.rgba8);
    switcher.set_dark(settings.panel_look.forced_dark());
    let thumbs = Thumbnailer::new();
    thumbs.set_thumb_size(THUMB_MAX_W, THUMB_MAX_H);
    thumbs.set_on_update(|wid| {
        if let Some(st) = state() {
            st.on_thumb_update(wid);
        }
    });
    let st = Rc::new(State {
        mtm,
        switcher,
        thumbs,
        icons: IconPrefetcher::new(mtm, Some(icons_ready)),
        model: RefCell::new(None),
        model_ready_logged: Cell::new(false),
        usable_logged: Cell::new(false),
        wins: RefCell::new(Vec::new()),
        pending_tiles: RefCell::new(None),
        panel_anchor: Cell::new(None),
        closed: RefCell::new(HashSet::new()),
        icon_missing: RefCell::new(HashSet::new()),
        selected: Cell::new(0),
        generation: Cell::new(0),
        active: Cell::new(false),
        opened_at: Cell::new(None),
        open_tap_ms: Cell::new(None),
        session_landed: RefCell::new(Vec::new()),
        hk_handle: Cell::new(None),
        hk_installing: Cell::new(false),
        hk_handled: Cell::new(0),
        hk_panics_seen: Cell::new(0),
        tap_session: Cell::new(0),
        menu: RefCell::new(None),
        install_failed_logged: Cell::new(false),
        secure: RefCell::new(None),
        stall: RefCell::new(Vec::new()),
        focuser: Focuser::new(|w, stage, ms| match stage {
            FocusStage::Fronted { ok } => log(&format!("focus: wid={} fronted ok={ok} after {ms:.1} ms", w.wid)),
            FocusStage::Superseded => log(&format!("focus: wid={} skipped: a newer switch replaced it", w.wid)),
            FocusStage::Raised(what) => log(&format!("focus: wid={} {what} after {ms:.1} ms", w.wid)),
            FocusStage::Late => log(&format!(
                "focus: wid={} AX write returned after a newer switch started; checking the newest one",
                w.wid
            )),
            FocusStage::Refront { stale_wid, refronted: true } => log(&format!(
                "focus: wid={} re-fronted: wid={stale_wid} came out on top after its late AX write ({ms:.1} ms after the switch)",
                w.wid
            )),
            FocusStage::Refront { stale_wid, refronted: false } => {
                log(&format!("focus: wid={} kept: the late AX write of wid={stale_wid} did not put it on top", w.wid))
            }
        }),
        paused: Cell::new(None),
        pause_rescan: Cell::new(false),
        activity: Cell::new(Activity::default()),
        activity_slot: Arc::new(Mutex::new(ActivitySlot::default())),
        timers: RefCell::new(Vec::new()),
        timer_mode: Cell::new(None),
        displays_asleep: Cell::new(false),
        session_active: Cell::new(true),
        idle_limit_s: Cell::new(sysstate::IDLE_PAUSE_S),
        user_active_at: Cell::new(None),
        ws_observers: RefCell::new(Vec::new()),
        mru_order: RefCell::new(Vec::new()),
        settings: RefCell::new(settings),
        paths,
        writer: Writer::new(log),
        settings_win: RefCell::new(None),
        login_state: RefCell::new(None),
        login_note: RefCell::new(LoginNote::None),
        login_ask: Cell::new(false),
        setup_win: RefCell::new(None),
        own_closed: Cell::new([true, true]),
        setup: RefCell::new(SetupCtl::default()),
        health: RefCell::new(HealthCtl::default()),
        status_shown: Cell::new(false),
        model_started_at: Cell::new(None),
    });
    STATE.with(|s| {
        let _ = s.set(st.clone());
    });
    st
}

fn arg_value(args: &[String], name: &str) -> Option<String> {
    args.iter().position(|a| a == name).and_then(|i| args.get(i + 1).cloned())
}

fn exit_now(code: i32) -> ! {
    log_flush(Duration::from_millis(500));
    std::process::exit(code);
}

/// The run-loop stall detector (no cost while the main thread sleeps), plus the probe detector
/// when `probe_period_ms` is given (`--stall-period-ms`, for tests).
fn start_stall_detector(st: &State, probe_period_ms: Option<u64>, summary_s: u64, threshold_ms: u64) {
    let threshold = Duration::from_millis(threshold_ms.max(1));
    let summary = Some(Duration::from_secs(summary_s.max(1)));
    let mut v = st.stall.borrow_mut();
    if let Some(rl) = CFRunLoop::main() {
        v.push(StallDetector::observe(&rl, threshold, summary, stall_log));
    }
    if let Some(p) = probe_period_ms {
        v.push(StallDetector::start_with_summary(Duration::from_millis(p.max(1)), threshold, summary, stall_log));
    }
}

/// Unix time (ms) up to which every unit of main-thread work counts as launch work: the first
/// second of the run loop (set when it starts).
static LAUNCH_UNTIL_MS: AtomicU64 = AtomicU64::new(0);
/// Unix time (ms) when the last deferred launch step (`launch_step`) finished.
static LAUNCH_STEP_END_MS: AtomicU64 = AtomicU64::new(0);

fn now_ms() -> u64 {
    (now_secs() * 1000.0) as u64
}

/// The stall detectors' log. A unit of main-thread work above the threshold that is launch work
/// (it ended in the run loop's first second, or a deferred launch step ran in it) is logged as
/// `launch work on the main thread: <ms> ms (…)`, every other one as `main thread stall: …`. Both
/// are real waits for an event that arrives meanwhile (a ⌥Tab pressed during launch work is acted
/// on when it ends); the wording keeps `main thread stall` for ZTab in use.
fn stall_log(s: &str) {
    if let Some(rest) = s.strip_prefix("main thread stall: ") {
        let d = rest.split(' ').next().and_then(|v| v.parse::<u64>().ok()).unwrap_or(0);
        let now = now_ms();
        let step_end = LAUNCH_STEP_END_MS.load(Ordering::SeqCst);
        if now <= LAUNCH_UNTIL_MS.load(Ordering::SeqCst) || (step_end > 0 && now.saturating_sub(step_end) <= d + 20) {
            log(&format!("launch work on the main thread: {rest}"));
            return;
        }
    }
    log(s);
}

/// A deferred launch step, `delay` from now on the main thread. While a switcher session is open
/// it waits (250 ms at a time), so a ⌥Tab during launch is not held up by work that can wait.
fn launch_step<F: Fn(&State) + Send + Copy + 'static>(delay: Duration, name: &'static str, f: F) {
    after_on_main(delay, move || {
        let Some(st) = state() else { return };
        if st.active.get() {
            log(&format!("launch: {name} postponed (switcher open)"));
            launch_step(Duration::from_millis(250), name, f);
            return;
        }
        f(&st);
        LAUNCH_STEP_END_MS.store(now_ms(), Ordering::SeqCst);
    });
}

/// Launch timeline: (phase, unix time) marks, logged once the run loop is about to start.
struct Timeline(Vec<(&'static str, f64)>);

impl Timeline {
    fn mark(&mut self, what: &'static str) {
        self.0.push((what, now_secs()));
    }
    fn line(&self) -> String {
        let marks: Vec<String> = self.0.iter().map(|(w, t)| format!("{w}={}", since_launch(*t))).collect();
        format!("launch timeline (ms after process start): {}", marks.join(" "))
    }
}

fn main() {
    let mut timeline = Timeline(Vec::new());
    timeline.mark("main");
    let mtm = MainThreadMarker::new().expect("must run on the main thread");
    let args: Vec<String> = std::env::args().collect();

    // Internal: the Set up window's Screen Recording check in a fresh process (exit code 0:
    // granted). Before anything else (no log, no instance lock).
    if args.iter().any(|a| a == "--screen-status") {
        std::process::exit(if windows::screen_recording_granted() { 0 } else { 1 });
    }
    // This binary as it is now (another copy, or a file replaced at this path later, differs).
    let _ = reopen::identity();
    // Opening ZTab while it runs (see reopen.rs): the self-test in a scratch directory (and its
    // child), and the dry run against the running ZTab. No log, no instance lock.
    if let Some(i) = args.iter().position(|a| a == "--reopen-selftest-server") {
        let (Some(dir), Some(mode)) = (args.get(i + 1), args.get(i + 2)) else { std::process::exit(2) };
        reopen::selftest_server(std::path::Path::new(dir), mode);
    }
    if let Some(dir) = arg_value(&args, "--reopen-selftest") {
        std::process::exit(reopen::selftest(std::path::Path::new(&dir)));
    }
    if args.iter().any(|a| a == "--reopen-check") {
        std::process::exit(reopen::reopen_check(&reopen::Ipc::user()));
    }

    if let Some(i) = args.iter().position(|a| a == "--dump-windows") {
        dump_windows(args.get(i + 1).map(String::as_str).unwrap_or("/dev/stdout"));
        return;
    }

    // Settings location: the user's, or `--settings-dir <dir>` / $ZTAB_SETTINGS_DIR (tests).
    let paths = Paths::from_args(&args);
    // Traces of an earlier run for the first-launch rule, before this run makes them: nothing
    // has logged yet (the first line creates the log) and the instance lock (its file) is not
    // taken yet. Three `stat`s.
    let prior = settings::PriorRun::capture(std::path::Path::new(&log_path()));

    // Command line: the login item (scripts/install.sh --login runs `ztab --set-login on`).
    if let Some(v) = arg_value(&args, "--set-login") {
        let on = match v.as_str() {
            "on" | "true" | "1" => true,
            "off" | "false" | "0" => false,
            _ => {
                eprintln!("usage: ztab --set-login on|off [--settings-dir <dir>] [--program <path>]");
                std::process::exit(2);
            }
        };
        let program = arg_value(&args, "--program").unwrap_or_else(settings::current_program);
        match settings::cli_set_login(&paths, on, &program) {
            Ok(line) => {
                println!("{line}");
                log(&format!("--set-login {v}: {line} (program {program})"));
                exit_now(0);
            }
            Err(e) => {
                eprintln!("ztab --set-login {v}: {e}");
                log(&format!("--set-login {v} failed: {e}"));
                exit_now(1);
            }
        }
    }
    if args.iter().any(|a| a == "--login-status") {
        // Relative to this binary: "on" only when the agent starts it.
        let state = paths.login_state(&settings::current_program());
        println!(
            "start at login: {} ({}){}",
            state.describe(),
            paths.agent_plist.display(),
            paths.login_program().map(|p| format!(" program {p}")).unwrap_or_default()
        );
        std::process::exit(match state {
            settings::LoginState::On => 0,
            settings::LoginState::Off => 1,
            settings::LoginState::Elsewhere { .. } => 3,
        });
    }

    if args.iter().any(|a| a == "--first-launch-check") {
        // No log line (see `first_launch_check`), so nothing to flush.
        std::process::exit(first_launch_check(&paths, prior));
    }

    let diag =
        ["--snapshot", "--dump-model", "--panel-bench", "--label-check"].iter().any(|f| args.iter().any(|a| a == f));
    // One ZTab at a time, whatever settings it uses (the diagnostics modes run beside it). A ZTab
    // opened by hand while another runs asks it to check itself and show its status, or replaces
    // it (another binary, or one that does not answer); right after login it asks quietly; one
    // started by launchd or a script just exits (see reopen.rs).
    let launch_kind =
        reopen::launch_kind(std::env::var("XPC_SERVICE_NAME").ok().as_deref(), &args, reopen::secs_since_login());
    let mut launch_notes: Vec<String> = Vec::new();
    if !diag {
        let ipc = reopen::Ipc::user();
        let mut held = reopen::take_lock(&ipc);
        if held && reopen::someone_listens(&ipc) {
            // A ZTab whose lock file was removed (the temporary directory is cleaned up) still runs.
            log(&format!(
                "reopen: the instance lock was free, but a ZTab listens on {} (its lock file was removed?): it is the running one",
                ipc.socket.display()
            ));
            reopen::release_lock();
            held = false;
        }
        if !held {
            let dry_run = reopen::dry_run(&args, std::env::var("ZTAB_TAKEOVER").ok().as_deref());
            match reopen::second_instance(&ipc, launch_kind, dry_run, log) {
                reopen::Second::Exit => {
                    log_flush(Duration::from_millis(300));
                    return;
                }
                reopen::Second::Continue(note) => launch_notes.push(note),
            }
        }
        if let Err(e) = reopen::serve(&ipc, Arc::new(on_reopen_request), log, quit_for_holder) {
            log(&format!("reopen: not listening ({e}): a second ZTab opened by hand cannot ask this one"));
        }
        // This is the running ZTab: take over the upstream ZTab's settings and login agent, once,
        // before the settings are read (a few `stat`s when there is nothing to do).
        let m = paths.migrate(&settings::current_program());
        for line in m
            .done
            .iter()
            .map(|d| format!("migrate: {d}"))
            .chain(m.errors.iter().map(|e| format!("migrate failed: {e}")))
        {
            log(&line);
        }
        // Two ZTabs would both grab ⌥Tab: an upstream ZTab still running (another bundle id, so
        // another lock) is asked to quit. Tests (isolated settings) leave it alone.
        if !paths.isolated {
            quit_upstream_ztab();
        }
    }

    // A tiny file: read here (well under a millisecond) so the tap starts with the right shortcuts.
    let t_settings = Instant::now();
    let (loaded, notes, existed) = paths.load();
    let settings_ms = ms_since(t_settings);

    timeline.mark("settings");

    // Login start: first what the first ⌥Tab needs, each on its own thread, so both work while
    // AppKit starts up below: the event tap (it needs only the shortcuts) and the window model
    // (its background thread enumerates the apps and reads the window list; the per-app threads
    // start once the main run loop runs). Everything else comes after, and what the first switch
    // does not need (status menu, icons, panel and Settings warm-ups, the capture pipeline)
    // waits until the run loop is up.
    let trusted = !diag && windows::ax_trusted();
    // The window-server connection is made here, on the main thread, before any other thread
    // talks to the window server (AppKit adopts it below).
    let _ = windows::main_cid();
    timeline.mark("connection");
    let early_tap = trusted && spawn_tap(loaded.hotkeys).is_ok();
    timeline.mark("tap_spawned");
    let early_model = trusted.then(|| WindowModel::start(mtm));
    timeline.mark("model_started");

    let app = NSApplication::sharedApplication(mtm);
    app.setActivationPolicy(NSApplicationActivationPolicy::Accessory);
    // ZTab's login agent starts it at login (when the user wants that): never macOS's own relaunch
    // of the apps that ran at logout, which would start it when start at login is off and show
    // up as an argument-free launch right after login (Apple's recommended use for apps that
    // launchd starts: once, never paired with enableRelaunchOnLogin).
    app.disableRelaunchOnLogin();
    // Opening this copy again while it runs (the reopen event): the health check.
    APP_DELEGATE.with(|d| {
        let d = d.get_or_init(|| AppDelegate::new(mtm));
        app.setDelegate(Some(ProtocolObject::from_ref(&**d)));
    });
    timeline.mark("nsapp");

    let st = make_state(mtm, paths, loaded);
    windows::set_own_window_raiser(raise_own_window);
    st.hk_installing.set(early_tap);
    if let Some(m) = early_model {
        st.adopt_model(m);
    }
    timeline.mark("state");

    if let Some(path) = arg_value(&args, "--label-check") {
        let _ = DIAG_PATH.set(path);
        label_check(50, Vec::new());
        app.run();
        return;
    }
    for (flag, f) in [
        ("--snapshot", snapshot_png as fn(&Rc<State>, bool)),
        ("--dump-model", dump_model),
        ("--panel-bench", panel_bench),
    ] {
        if args.iter().any(|a| a == flag) {
            let path = arg_value(&args, flag).unwrap_or_else(|| "/dev/stdout".into());
            let _ = DIAG_PATH.set(path);
            st.ensure_model(true);
            when_model_ready(Instant::now(), Duration::from_secs(10), f);
            app.run();
            return;
        }
    }

    let probe_period: Option<u64> = arg_value(&args, "--stall-period-ms").and_then(|v| v.parse().ok());
    let stall_summary = arg_value(&args, "--stall-summary-s").and_then(|v| v.parse().ok()).unwrap_or(STALL_SUMMARY_S);
    let stall_threshold =
        arg_value(&args, "--stall-threshold-ms").and_then(|v| v.parse().ok()).unwrap_or(STALL_THRESHOLD_MS);
    if let Some(s) = arg_value(&args, "--idle-pause-s").and_then(|v| v.parse::<f64>().ok()) {
        st.idle_limit_s.set(s.max(1.0));
    }
    // One preflight (it costs a few ms of main-thread time), cached from here on when granted.
    let screen_granted = thumbs::screen_capture_allowed();
    log(&format!(
        "starting pid={} ({} ms after process start) ax={} screen={screen_granted} stall_probe_period_ms={probe_period:?} idle_pause_s={}",
        std::process::id(),
        since_launch(now_secs()),
        windows::ax_trusted(),
        st.idle_limit_s.get()
    ));
    log(&format!(
        "settings: {}{} ({}, read in {settings_ms:.2} ms): {}",
        st.paths.settings_file.display(),
        if st.paths.isolated { " [isolated]" } else { "" },
        if existed { "loaded" } else { "no file: defaults" },
        st.settings.borrow().describe()
    ));
    for n in notes {
        log(&format!("settings: {n}"));
    }
    // Ask about start at login on the very first launch (after the diagnostics modes returned
    // above, and only in the ZTab that holds the instance lock): the Set up window asks.
    let ask_login = st.first_launch_login(prior);

    // Permissions are only checked here, never requested (no system dialog at launch): when one
    // is missing the Set up window opens, and its buttons ask macOS (see setup.rs). It also opens
    // for `--setup-window` and after a restart it made (marker file).
    let reopen = setup::take_marker(&setup::marker_path(), now_secs());
    if let Some(r) = reopen {
        log(&format!("setup: started by a setup restart (screen recording seen granted before it: {})", r.screen_seen));
    }
    {
        let mut c = st.setup.borrow_mut();
        c.screen_at_launch = screen_granted;
        c.ax_at_launch = trusted;
        c.restart_saw_screen = reopen.is_some_and(|r| r.screen_seen);
    }
    let setup_reason = setup::launch_reason(
        trusted,
        screen_granted,
        st.settings.borrow().skip_screen_recording,
        args.iter().any(|a| a == "--setup-window"),
        reopen.is_some(),
    )
    .or(ask_login.then_some("first launch: asks about start at login"));
    if let Some(why) = setup_reason {
        log(&format!("setup: the Set up window opens at launch: {why}"));
        launch_step(Duration::from_millis(150), "setup window", move |st| st.show_setup(why));
    }
    // Opened by hand (or restarted by a health check): check and show the status once ZTab is up;
    // right after login without arguments: checked, shown only when something is wrong or was
    // fixed; started by a login item (its launch event says so): nothing (see `launch_status`).
    let health_restart = health::take_marker(&health::marker_path(), now_secs());
    if let Some(r) = &health_restart {
        log(&format!("health: started by a health restart ({r})"));
        launch_notes.push(format!("ZTab restarted itself ({r})"));
        if setup::is_wedge_reason(r) {
            // Not again for a while (see `arm_wedge_watchdog`).
            WEDGE_RESTARTED_AT_MS.store(now_ms(), Ordering::SeqCst);
        }
    }
    {
        let mut h = st.health.borrow_mut();
        h.restarted_for = health_restart.clone();
        h.launch_notes = launch_notes;
        h.inject_tap = arg_value(&args, "--inject-health").as_deref() == Some("tap");
    }
    let feedback = health::launch_feedback(launch_kind, setup_reason.is_some(), health_restart.is_some());
    if diag {
        // Never (the diagnostics modes returned above).
    } else if feedback != health::Feedback::None {
        log(&format!(
            "launch: {launch_kind:?}: {} once ZTab is up (unless its launch event says a login item started it)",
            if feedback == health::Feedback::Show {
                "the status is shown"
            } else {
                "checked quietly (a window only if something is wrong or was fixed: maybe a login item)"
            }
        ));
        launch_status(Duration::from_millis(500), feedback, health_restart.is_some(), 0);
    } else {
        log(&format!(
            "launch: {launch_kind:?}: no status window{}",
            if setup_reason.is_some() { " (the Set up window opens)" } else { "" }
        ));
    }
    st.install_workspace_observers();
    // No-ops when they were started above (Accessibility granted).
    st.try_install_hotkey();
    st.ensure_model(false);
    st.schedule_timers();
    timeline.mark("observers");

    // The status item and its menu (a few ms of AppKit work, nothing the first switch needs):
    // right after the run loop's first turns, when the tap and the model are up.
    // Each deferred step waits while a switcher session is open (`launch_step`).
    let menu_warmup = !args.iter().any(|a| a == "--no-menu-warmup");
    launch_step(Duration::from_millis(60), "status item", move |st| {
        let t = Instant::now();
        *st.menu.borrow_mut() = Some(build_status_item(st.mtm));
        if menu_warmup && let Some(m) = st.menu.borrow().as_ref() {
            warm_up_menu(m);
        }
        st.refresh_menu();
        st.refresh_secure_ui();
        log(&format!(
            "status item built in {:.1} ms ({} ms after process start)",
            ms_since(t),
            since_launch(now_secs())
        ));
    });
    // The capture pipeline (a ScreenCaptureKit content fetch, off the main thread) once the
    // window model has its first window list, so the two do not compete for the window server.
    launch_step(Duration::from_millis(300), "capture warm-up", |st| st.thumbs.warm_up());
    launch_step(Duration::from_millis(400), "panel warm-up", |st| st.warm_up_panel());
    launch_step(Duration::from_millis(700), "settings window", |st| {
        st.build_settings_window("at launch");
    });
    // The detectors run from the first turn of the run loop: launch work is logged too, as such
    // (`stall_log`).
    LAUNCH_UNTIL_MS.store(now_ms() + 1000, Ordering::SeqCst);
    start_stall_detector(&st, probe_period, stall_summary, stall_threshold);
    // A main thread stuck in one unit of work: restart from the watcher's thread (0: never).
    let wedge_s = arg_value(&args, "--wedge-restart-s").and_then(|v| v.parse::<f64>().ok()).unwrap_or(WEDGE_RESTART_S);
    if wedge_s > 0.0 {
        st.arm_wedge_watchdog(Duration::from_secs_f64(wedge_s));
    } else {
        log("wedge watchdog: off (--wedge-restart-s 0)");
    }
    // Verification aid: block the main thread once, so the stall detectors can be checked in the
    // real app (`--inject-stall-ms 150` must log one stall of about 150 ms), `--inject-stall-at-s`
    // (default 3) after launch.
    if let Some(ms) = arg_value(&args, "--inject-stall-ms").and_then(|v| v.parse::<u64>().ok()) {
        let at = arg_value(&args, "--inject-stall-at-s").and_then(|v| v.parse::<f64>().ok()).unwrap_or(3.0);
        after_on_main(Duration::from_secs_f64(at.max(0.0)), move || {
            log(&format!("injecting a {ms} ms main-thread stall"));
            std::thread::sleep(Duration::from_millis(ms));
        });
    }

    timeline.mark("run_loop");
    log(&timeline.line());
    app.run();
}
