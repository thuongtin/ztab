//! Health check and its status, reopening, launch, Apple Events and the event tap (see `health.rs`,
//! `reopen.rs`).

use super::*;

/// The health check's tap probe: how long the tap thread gets to answer.
const TAP_PROBE_WAIT: Duration = Duration::from_millis(500);
/// The main thread stuck in one unit of work this long (`--wedge-restart-s`; 0: never), and still
/// [`WEDGE_CONFIRM`] later: ZTab restarts itself (`State::arm_wedge_watchdog`). The longest
/// real stall in the logs so far is about 0.1 s; tests inject up to 9 s.
pub(crate) const WEDGE_RESTART_S: f64 = 15.0;
pub(crate) const WEDGE_CONFIRM: Duration = Duration::from_secs(1);
/// After a restart for a stuck main thread, the restarted ZTab does not restart for that again
/// for this long (no restart loop when it gets stuck at once again).
pub(crate) const WEDGE_REPEAT_GUARD_S: f64 = 600.0;
/// When this process was started by a restart for a stuck main thread (unix ms; 0: it was not).
pub(crate) static WEDGE_RESTARTED_AT_MS: AtomicU64 = AtomicU64::new(0);

/// Write out the log (a restart off the main thread, before it ends this process).
pub(crate) fn flush_log() {
    log_flush(Duration::from_millis(500));
}

/// The listener's self-check found that another ZTab holds the instance lock now and answers
/// (this one lost its lock file): quit, so that one ZTab runs.
pub(crate) fn quit_for_holder(why: &str) {
    log(&format!("reopen: {why}"));
    DispatchQueue::main().exec_async(|| exit_now(0));
}
/// Re-runs of the check while the tap is being installed (every 500 ms).
const TAP_START_WAITS: u32 = 6;

impl State {
    /// ZTab was opened by hand (`trigger`): check that everything works, fix what can be fixed
    /// and show the result (the Settings window with a status line, or the Set up window when a
    /// permission is missing), or restart once when the event tap does not work. The checks that
    /// can block (permissions, the tap thread, the login agent, the lock and socket files) run
    /// off the main thread; this only reads ZTab's own state. While a switcher session is open it
    /// waits (250 ms at a time), so it never comes between the user and ⌥Tab. `quiet` (right after
    /// login): everything is checked and repaired the same, but a window opens only when something
    /// is wrong or was fixed (`health::worth_showing`).
    pub(crate) fn health_check(&self, trigger: Trigger, quiet: bool) {
        if self.active.get() {
            log(&format!("health ({trigger:?}): postponed (switcher open)"));
            after_on_main(Duration::from_millis(250), move || {
                if let Some(st) = state() {
                    st.health_check(trigger, quiet);
                }
            });
            return;
        }
        {
            let mut h = self.health.borrow_mut();
            if h.running {
                h.again = Some(trigger);
                h.show |= !quiet;
                log(&format!(
                    "health ({trigger:?}): a check is under way; it shows its result{}",
                    if h.show { "" } else { " if something is wrong" }
                ));
                return;
            }
            h.running = true;
            h.show = !quiet;
        }
        // What the watchdog does every 1.5 s, done now: the tap and the window model start once
        // Accessibility is granted.
        self.try_install_hotkey();
        let hk = self.hk_handle.get();
        let installing = self.hk_installing.get();
        let model = match self.model() {
            None => health::Model::NotStarted,
            Some(m) if m.ready() => health::Model::Ready { windows: m.snapshot().windows.len() },
            Some(_) => health::Model::Starting {
                secs: self.model_started_at.get().map(|t| t.elapsed().as_secs_f64()).unwrap_or(0.0),
            },
        };
        let longest_stall_ms = self.stall.borrow().iter().map(|d| d.stalls().1).fold(0.0, f64::max);
        let secure_input = self.secure.borrow().as_ref().map(|s| s.app_name.clone());
        let skip_screen = self.settings.borrow().skip_screen_recording;
        let (screen_at_launch, restart_saw_screen) = {
            let c = self.setup.borrow();
            (c.screen_at_launch, c.restart_saw_screen)
        };
        let (restarted_by_health, launch_notes, inject_tap) = {
            let h = self.health.borrow();
            (h.restarted_for.is_some(), h.launch_notes.clone(), h.inject_tap)
        };
        // The login agent on the settings thread (in order with the checkbox's writes): pointed
        // at this copy when it starts another one, only if it is on and this copy is installed.
        let (ltx, lrx) = mpsc::sync_channel::<health::Login>(1);
        let paths = self.paths.clone();
        let program = settings::current_program();
        self.writer.run(move || {
            let state = paths.login_state(&program);
            let placement = settings::install_placement(&program, settings::read_only_volume(&program));
            let login = match (health::login_repair(&state, placement), state) {
                (health::LoginRepair::Repoint, settings::LoginState::Elsewhere { program: from, exists }) => {
                    match paths.set_login_file(true, &program) {
                        Ok(()) => {
                            log(&format!(
                                "health: start at login started {from} ({}); {} now starts {program}",
                                if exists { "another copy" } else { "a removed copy" },
                                paths.agent_plist.display()
                            ));
                            health::Login::Repointed { from, existed: exists }
                        }
                        Err(e) => health::Login::RepointFailed { from, error: e.to_string() },
                    }
                }
                (health::LoginRepair::Leave(why), settings::LoginState::Elsewhere { program, exists }) => {
                    health::Login::LeftElsewhere { program, exists, why }
                }
                (_, settings::LoginState::On) => health::Login::On,
                _ => health::Login::Off,
            };
            let _ = ltx.send(login);
        });
        let exe = std::env::current_exe().unwrap_or_default();
        let t = Instant::now();
        let spawned = std::thread::Builder::new().name("ztab-health".into()).spawn(move || {
            let polled = setup::poll(&exe, true);
            let tap = if !polled.ax {
                health::Tap::NoAccess
            } else if let Some(h) = hk {
                match h.probe(TAP_PROBE_WAIT) {
                    _ if inject_tap => health::Tap::Installed { was_enabled: true, enabled: true, responsive: false },
                    None => health::Tap::Installed { was_enabled: false, enabled: false, responsive: false },
                    Some(true) => health::Tap::Installed { was_enabled: true, enabled: true, responsive: true },
                    Some(false) => {
                        h.reenable();
                        std::thread::sleep(Duration::from_millis(200));
                        let now = h.probe(TAP_PROBE_WAIT);
                        health::Tap::Installed { was_enabled: false, enabled: now == Some(true), responsive: now.is_some() }
                    }
                }
            } else if installing {
                health::Tap::Starting
            } else {
                health::Tap::Missing
            };
            let (lock, socket) = reopen::check_ipc();
            if matches!(lock, reopen::LockCheck::OtherHolder(_))
                && let Some(pid) = reopen::yield_to_holder(&reopen::Ipc::user(), true, quiet, log)
            {
                // This ZTab lost its lock file and another one runs with the lock: that one shows
                // its status; this one quits, so that one ZTab runs.
                log(&format!("health ({trigger:?}): another ZTab (pid {pid}) holds the instance lock now and shows its status: quitting"));
                DispatchQueue::main().exec_async(|| exit_now(0));
                return;
            }
            let login = lrx.recv_timeout(Duration::from_secs(3)).unwrap_or_else(|_| {
                log("health: the login agent was not checked within 3 s (settings thread busy)");
                health::Login::Off
            });
            let inputs = health::Inputs {
                ax: polled.ax,
                screen_now: polled.screen(),
                screen_at_launch,
                skip_screen,
                restart_saw_screen,
                tap,
                restarted_by_health,
                replaced: reopen::replaced_on_disk(reopen::identity()),
                secure_input,
                model,
                longest_stall_ms,
                login,
                lock,
                socket,
                launch_notes,
            };
            let plan = health::plan(&inputs);
            let ms = ms_since(t);
            DispatchQueue::main().exec_async(move || {
                if let Some(st) = state() {
                    st.apply_health(trigger, inputs, plan, ms);
                }
            });
        });
        if let Err(e) = spawned {
            log(&format!("health: could not start the check thread: {e}"));
            self.health.borrow_mut().running = false;
            self.show_settings();
        }
    }

    /// Carry out a health plan (main thread): log it, start what is not running, then restart,
    /// or show the Set up window or the status.
    fn apply_health(&self, trigger: Trigger, inputs: health::Inputs, plan: health::Plan, ms: f64) {
        log(&format!(
            "health ({trigger:?}): {} (checked off the main thread in {ms:.0} ms)",
            health::describe(&inputs)
        ));
        let again = {
            let mut h = self.health.borrow_mut();
            h.running = false;
            let again = h.again.take();
            let show = h.show;
            if inputs.tap == health::Tap::Starting && h.tap_waits < TAP_START_WAITS {
                h.tap_waits += 1;
                drop(h);
                log("health: the tap is being installed; checking again in 500 ms");
                after_on_main(Duration::from_millis(500), move || {
                    if let Some(st) = state() {
                        st.health_check(trigger, !show);
                    }
                });
                return;
            }
            if self.active.get() {
                drop(h);
                // ⌥Tab was pressed meanwhile: show nothing now; check again after the session.
                log("health: a switcher session opened meanwhile; checking again after it");
                self.health_check(trigger, !show);
                return;
            }
            h.tap_waits = 0;
            if !show && !health::worth_showing(&plan) {
                // Quiet (right after login): all is well, nothing to show. The launch notes stay
                // for the next status.
                drop(h);
                if plan.start_model {
                    self.ensure_model(false);
                }
                log(&format!(
                    "health ({trigger:?}): quiet check (right after login): nothing wrong, nothing fixed: no window (notes: {:?})",
                    plan.notes
                ));
                return;
            }
            // The notes of this launch are shown once.
            h.launch_notes.clear();
            again
        };
        if plan.start_model {
            self.ensure_model(false);
        }
        log(&format!(
            "health: plan: ui={:?} restart={:?} fixed={:?} problems={:?} notes={:?}",
            plan.ui, plan.restart, plan.fixed, plan.problems, plan.notes
        ));
        match &plan.restart {
            Some(health::Restart::ScreenRecording) => {
                // Seen granted (the new ZTab does not restart for it again); the Set up window
                // reopens there with the result.
                self.setup.borrow_mut().last = Some(setup::Polled {
                    ax: inputs.ax,
                    screen_here: false,
                    screen_child: Some(true),
                    ax_ms: 0.0,
                    screen_ms: 0.0,
                    child_ms: None,
                });
                self.restart_for_setup(&format!(
                    "opened by hand ({trigger:?}): Screen Recording was granted after launch"
                ));
                return;
            }
            Some(health::Restart::Tap(why)) => {
                self.show_status(&plan);
                self.restart_self(&format!("opened by hand ({trigger:?}): {why}"), Some(why.clone()), None);
                return;
            }
            Some(health::Restart::Replaced(path)) => {
                self.show_status(&plan);
                let why = format!("another ZTab binary was installed at {path}");
                self.restart_self(
                    &format!("opened by hand ({trigger:?}): {why}"),
                    Some(why),
                    Some(std::path::PathBuf::from(path)),
                );
                return;
            }
            None => {}
        }
        match plan.ui {
            health::Ui::Setup(why) => self.show_setup(&format!("opened by hand ({trigger:?}): {why}")),
            health::Ui::Settings => self.show_status(&plan),
        }
        if let Some(t) = again
            && t != trigger
        {
            log(&format!("health: another check was asked for meanwhile ({t:?}); its window is open already"));
        }
    }

    /// The Settings window with the health status as its message (and the first-launch note).
    fn show_status(&self, plan: &health::Plan) {
        let b = self.settings.borrow().hotkeys.all;
        let shortcut = format!("hold {} and press {}", b.hold.symbol(), hotkey::key_name(b.key));
        let (mut msg, warn) = health::message(plan, &shortcut);
        let (note, _) = self.login_note.borrow().settings();
        if !note.is_empty() {
            msg = format!("{msg} {note}");
        }
        self.show_settings();
        self.status_shown.set(true);
        if let Some(w) = self.settings_window() {
            w.set_message(&msg, if warn { MsgKind::Warning } else { MsgKind::Info });
        }
        log(&format!("health: status shown in the Settings window ({}): {msg}", if warn { "warning" } else { "info" }));
    }
}

/// A second ZTab asks through the socket (listener thread): handled on the main thread; the
/// listener answers the second process only once this block ran (a wedged main thread does not
/// answer, and is then replaced).
pub(crate) fn on_reopen_request(req: reopen::Request, resp: reopen::Responder) {
    DispatchQueue::main().exec_async(move || {
        let id = reopen::identity();
        let status = reopen::server_status(&id.binid, &req);
        let st = state();
        let deferred = st.as_ref().is_some_and(|s| s.active.get());
        let main_ms = resp.received.elapsed().as_secs_f64() * 1000.0;
        let reply = reopen::Reply {
            pid: id.pid,
            exe: id.exe.clone(),
            binid: id.binid.clone(),
            version: id.version.clone(),
            status,
            main_ms,
            deferred,
        };
        if !resp.reply(reply) {
            log(&format!("reopen: the request of pid {} reached the main thread after {main_ms:.0} ms, too late: it takes over", req.pid));
            return;
        }
        if req.probe {
            log(&format!("reopen: pid {} asked as a probe (ztab --reopen-check): answered {status:?} in {main_ms:.1} ms; nothing done", req.pid));
            return;
        }
        log(&format!(
            "reopen: ZTab {} (pid {}, {}) was opened and asked this one: {} (main thread took it in {main_ms:.1} ms{})",
            req.version,
            req.pid,
            req.exe,
            match (status, req.quiet) {
                (reopen::Status::Show, false) if reopen::same_binary(&id.binid, &req.binid) => "the same binary: checking and showing the status",
                (reopen::Status::Show, false) => "another binary that asked this one to stay: checking and showing the status",
                (reopen::Status::Show, true) =>
                    "opened right after login: checking quietly (a window only if something is wrong or was fixed)",
                (reopen::Status::Quitting, _) => "another binary: quitting so that it takes over",
                (reopen::Status::Staying, _) => "another binary, dry run: this ZTab would quit; it stays",
            },
            if deferred { "; a switcher session is open" } else { "" }
        ));
        match status {
            reopen::Status::Show => {
                if let Some(st) = st {
                    st.health_check(Trigger::Request(req.pid), req.quiet);
                }
            }
            reopen::Status::Quitting => after_on_main(Duration::from_millis(300), || exit_now(0)),
            reopen::Status::Staying => {}
        }
    });
}

define_class!(
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "ZTabAppDelegate"]
    #[ivars = ()]
    pub(crate) struct AppDelegate;

    unsafe impl NSObjectProtocol for AppDelegate {}

    unsafe impl NSApplicationDelegate for AppDelegate {
        /// The user opened this copy again while it runs (Finder, Spotlight, Launchpad, `open`):
        /// macOS activates ZTab and sends this. Always checked; right after login (where it may
        /// be a login item rather than the user) quietly: a window only if something is wrong or
        /// was fixed.
        #[unsafe(method(applicationShouldHandleReopen:hasVisibleWindows:))]
        fn should_handle_reopen(&self, _app: &NSApplication, visible: bool) -> bool {
            let since = reopen::secs_since_login();
            let ev = current_apple_event();
            let quiet = reopen::just_logged_in(since) || ev.as_ref().is_some_and(|e| e.login_item);
            log(&format!(
                "reopen: opened again (reopen event {}; visible windows: {visible}){}",
                ev.as_ref().map(|e| e.describe()).unwrap_or_else(|| "?".into()),
                if quiet {
                    format!(
                        ": {:.0} s after login, maybe a login item: checking quietly (a window only if something is wrong or was fixed)",
                        since.unwrap_or(0.0)
                    )
                } else {
                    String::new()
                }
            ));
            if let Some(st) = state() {
                st.health_check(Trigger::Reopen, quiet);
            }
            false
        }

        /// The launch's `oapp` event is the current Apple event here: whether a login item (or a
        /// service) started ZTab (`keyAELaunchedAsLogInItem`), for the launch status
        /// (`launch_status`).
        #[unsafe(method(applicationDidFinishLaunching:))]
        fn did_finish_launching(&self, n: &NSNotification) {
            let ev = current_apple_event();
            let default_launch = launch_is_default(n);
            log(&format!(
                "launch event: {} (NSApplicationLaunchIsDefaultLaunchKey={})",
                ev.as_ref().map(|e| e.describe()).unwrap_or_else(|| "none".into()),
                default_launch.map(|b| b.to_string()).unwrap_or_else(|| "absent".into())
            ));
            LAUNCH_EVENT.with(|c| c.set(Some(ev.is_some_and(|e| e.login_item))));
        }

        #[unsafe(method(applicationSupportsSecureRestorableState:))]
        fn secure_restorable_state(&self, _app: &NSApplication) -> bool {
            true
        }
    }
);

impl AppDelegate {
    pub(crate) fn new(mtm: MainThreadMarker) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(());
        unsafe { msg_send![super(this), init] }
    }
}

/// AppleEvents.h / AERegistry.h.
const AE_OPEN_APPLICATION: u32 = u32::from_be_bytes(*b"oapp");
const KEY_AE_PROP_DATA: u32 = u32::from_be_bytes(*b"prdt");
const KEY_AE_LAUNCHED_AS_LOGIN_ITEM: u32 = u32::from_be_bytes(*b"lgit");
const KEY_AE_LAUNCHED_AS_SERVICE_ITEM: u32 = u32::from_be_bytes(*b"svit");

/// The Apple event being handled (main thread), as far as the launch rules need it.
struct AeInfo {
    class: u32,
    id: u32,
    /// `keyAEPropData`'s enum code, if the event has one.
    prop: Option<u32>,
    /// An `oapp` event marked `keyAELaunchedAsLogInItem` or `keyAELaunchedAsServiceItem` (as its
    /// `keyAEPropData`, or as a parameter of its own).
    login_item: bool,
}

fn fourcc(v: u32) -> String {
    v.to_be_bytes().iter().map(|&b| if b.is_ascii_graphic() || b == b' ' { b as char } else { '?' }).collect()
}

impl AeInfo {
    fn describe(&self) -> String {
        format!(
            "{}/{}{}{}",
            fourcc(self.class),
            fourcc(self.id),
            self.prop.map(|p| format!(" prdt={}", fourcc(p))).unwrap_or_default(),
            if self.login_item { " (a login item)" } else { "" }
        )
    }
}

/// `NSAppleEventManager.currentAppleEvent` (main thread: the event AppKit is handling).
fn current_apple_event() -> Option<AeInfo> {
    let ev = objc2_foundation::NSAppleEventManager::sharedAppleEventManager().currentAppleEvent()?;
    // SAFETY: NSAppleEventDescriptor's eventClass / eventID (AEEventClass, AEEventID: FourCharCode)
    // and paramDescriptorForKeyword: (AEKeyword -> NSAppleEventDescriptor, nullable), as in
    // objc2-foundation's generated bindings (gated behind a feature this crate does not enable).
    let class: u32 = unsafe { msg_send![&*ev, eventClass] };
    let id: u32 = unsafe { msg_send![&*ev, eventID] };
    let param = |k: u32| -> Option<Retained<objc2_foundation::NSAppleEventDescriptor>> {
        unsafe { msg_send![&*ev, paramDescriptorForKeyword: k] }
    };
    let prop = param(KEY_AE_PROP_DATA).map(|d| d.enumCodeValue());
    let marked = |k: u32| prop == Some(k) || param(k).is_some();
    let login_item =
        id == AE_OPEN_APPLICATION && (marked(KEY_AE_LAUNCHED_AS_LOGIN_ITEM) || marked(KEY_AE_LAUNCHED_AS_SERVICE_ITEM));
    Some(AeInfo { class, id, prop, login_item })
}

/// `NSApplicationLaunchIsDefaultLaunchKey` of the did-finish-launching notification (for the log).
fn launch_is_default(n: &NSNotification) -> Option<bool> {
    let info = n.userInfo()?;
    // SAFETY: objectForKey: on an NSDictionary with an NSString key; boolValue on the NSNumber it
    // holds for this key.
    let v: Option<Retained<AnyObject>> =
        unsafe { msg_send![&*info, objectForKey: objc2_app_kit::NSApplicationLaunchIsDefaultLaunchKey] };
    v.map(|v| unsafe { msg_send![&*v, boolValue] })
}

thread_local! {
    /// What `applicationDidFinishLaunching` read from the launch event: whether a login item
    /// started ZTab (`None` until then).
    static LAUNCH_EVENT: Cell<Option<bool>> = const { Cell::new(None) };
}

/// The launch's status check (`feedback`, see `health::Feedback`), once
/// `applicationDidFinishLaunching` has read the launch event, which may say a login item started
/// ZTab (it waits for that up to 2 s, 100 ms at a time).
pub(crate) fn launch_status(delay: Duration, feedback: health::Feedback, health_restart: bool, tries: u32) {
    launch_step(delay, "launch status", move |st| {
        let f = match LAUNCH_EVENT.with(|c| c.get()) {
            None if tries < 20 => {
                launch_status(Duration::from_millis(100), feedback, health_restart, tries + 1);
                return;
            }
            None => {
                log("launch: no launch event within 2 s; going by how ZTab was started");
                feedback
            }
            Some(login_item) => health::feedback_for_launch_event(feedback, login_item, health_restart),
        };
        match f {
            health::Feedback::None => log("launch: the launch event says a login item started ZTab: no status window"),
            health::Feedback::Show => st.health_check(Trigger::Launch, false),
            health::Feedback::IfProblems => st.health_check(Trigger::Launch, true),
        }
    });
}

thread_local! {
    /// NSApplication keeps its delegate weakly.
    pub(crate) static APP_DELEGATE: OnceCell<Retained<AppDelegate>> = const { OnceCell::new() };
}

/// The first-launch rule's inputs and answer for this binary (see `settings::first_launch`):
/// the answer, the program a login agent would start (`settings::current_program`, a Homebrew keg
/// named by its stable `opt` path) and the milliseconds it took (a few `stat`s and a `statfs`).
pub(crate) fn decide_first_launch(
    paths: &Paths,
    s: &Settings,
    prior: settings::PriorRun,
) -> (FirstLaunch, String, f64) {
    let t = Instant::now();
    let program = settings::current_program();
    let placement = settings::install_placement(&program, settings::read_only_volume(&program));
    let d = settings::first_launch(&paths.first_launch_evidence(s, prior), placement);
    (d, program, ms_since(t))
}

/// `ztab --first-launch-check [--settings-dir <dir>]` (tests, diagnostics): the first-launch rule
/// as a launch runs it (the same evidence, decision and writes), without the GUI and without the
/// single-instance lock, so it runs beside a running ZTab. It writes only in the isolated mode;
/// for the user's own settings it only says what a launch would do. Prints the answer, the login
/// item and the record; exit 0 (1: a write failed). It writes no log line: a log it created would
/// itself count as a sign that ZTab ran before.
pub(crate) fn first_launch_check(paths: &Paths, prior: settings::PriorRun) -> i32 {
    let (loaded, _, _) = paths.load();
    let ev = paths.first_launch_evidence(&loaded, prior);
    let (d, program, ms) = decide_first_launch(paths, &loaded, prior);
    println!("first launch: {d:?} (program {program}; evidence {ev:?}; decided in {ms:.3} ms)");
    let mut code = 0;
    if paths.isolated {
        let a = paths.apply_first_launch(&d);
        println!(
            "applied: login item {:?}; record {:?}; {}",
            a.login,
            a.record,
            if a.done.is_empty() { "nothing to do".to_string() } else { a.done.join("; ") }
        );
        if !a.errors.is_empty() {
            println!("error: {}", a.errors.join("; "));
            code = 1;
        }
    } else {
        println!("dry run: --first-launch-check never changes the user's own settings or login item");
    }
    println!(
        "start at login: {} ({}){}",
        paths.login_state(&program).describe(),
        paths.agent_plist.display(),
        paths.login_program().map(|p| format!(" program {p}")).unwrap_or_default()
    );
    let after = paths.load().0;
    println!(
        "settings: login_item_offered = {} login_item_retry = {} ({})",
        after.login_item_offered,
        after.login_item_retry,
        paths.settings_file.display()
    );
    code
}

/// The Settings window's warning for a login agent that would not start this ZTab.
pub(crate) fn login_warning(state: &settings::LoginState) -> Option<String> {
    match state {
        settings::LoginState::Elsewhere { program, exists } => Some(format!(
            "The login item starts {}{}, not this ZTab. Tick the box to start this one at login.",
            if program.is_empty() { "an unknown program" } else { program },
            if *exists { "" } else { " (missing)" }
        )),
        _ => None,
    }
}

/// ZTab's own windows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum OwnWin {
    Settings = 0,
    Setup = 1,
}

impl OwnWin {
    pub(crate) fn name(self) -> &'static str {
        match self {
            OwnWin::Settings => "settings window",
            OwnWin::Setup => "setup window",
        }
    }
}

/// A switch to one of ZTab's own windows (the Settings window, or the Set up window when it is
/// fronted after being shown) was fronted (raise thread): order it in on the main thread.
pub(crate) fn raise_own_window(wid: u32) {
    DispatchQueue::main().exec_async(move || {
        let Some(st) = state() else { return };
        let settings = st.settings_window().map(|w| objc2::Message::retain(w.window()));
        let setup = st.setup_window().map(|w| objc2::Message::retain(w.window()));
        let Some(w) =
            settings.into_iter().chain(setup).find(|w| w.windowNumber() > 0 && w.windowNumber() as u32 == wid)
        else {
            return;
        };
        if w.isMiniaturized() {
            w.deminiaturize(None);
        }
        NSApplication::sharedApplication(st.mtm).activate();
        w.makeKeyAndOrderFront(None);
    });
}

/// A tap event, queued to the main thread by the tap's handler.
/// Start the event tap on its own `ztab-tap` thread with these shortcuts. Needs nothing else of
/// ZTab (main() calls it before AppKit starts up): every event is queued to the main queue, and
/// so is the result (`State::hotkey_installed`), which the main thread handles once it runs.
pub(crate) fn spawn_tap(bindings: hotkey::Bindings) -> Result<(), String> {
    let handler: hotkey::Handler = Box::new(|ev: HotkeyEvent, session: u64| {
        let at = Instant::now();
        DispatchQueue::main().exec_async(move || hotkey_on_main(ev, session, at));
    });
    Hotkey::spawn(handler, bindings, |res| {
        // On the tap thread: the tap is live from here on (keys are queued to the main queue
        // until the main thread gets to them).
        let live = Instant::now();
        DispatchQueue::main().exec_async(move || {
            if let Some(st) = state() {
                st.hotkey_installed(res, Some(live));
            }
        });
    })
}

fn hotkey_on_main(ev: HotkeyEvent, session: u64, at: Instant) {
    let Some(st) = state() else { return };
    st.hk_handled.set(st.hk_handled.get() + 1);
    // A panic must never unwind into the dispatch queue (that aborts the process).
    let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| st.on_hotkey(ev, session, ms_since(at))));
    if r.is_err() {
        log(&format!("panic while handling {ev:?}; session closed"));
        st.close_tap(session);
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| st.end_session()));
    }
}

pub(crate) fn icons_ready() {
    if let Some(st) = state() {
        st.on_icons_ready();
    }
}

/// Ask every running upstream ZTab ([`settings::LEGACY_LABEL`]) of this user to quit, as its own
/// Quit menu item would (NSApplication `terminate:`); it does not wait. Main thread, at launch.
pub(crate) fn quit_upstream_ztab() {
    let id = objc2_foundation::NSString::from_str(settings::LEGACY_LABEL);
    for app in objc2_app_kit::NSRunningApplication::runningApplicationsWithBundleIdentifier(&id).iter() {
        if app.isTerminated() {
            continue;
        }
        let pid = app.processIdentifier();
        let asked = app.terminate();
        log(&format!(
            "upstream ZTab ({}) runs as pid {pid}: {}",
            settings::LEGACY_LABEL,
            if asked { "asked it to quit" } else { "could not ask it to quit" }
        ));
    }
}
