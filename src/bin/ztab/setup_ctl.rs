//! The Set up window's controller (permissions; see `setup.rs`).

use super::*;

impl State {
    pub(crate) fn setup_window(&self) -> Option<Rc<SetupWindow>> {
        self.setup_win.borrow().clone()
    }

    /// What this process knows without asking macOS (no TCC call on the main thread): the tap or
    /// the window model only start with Accessibility (granted at launch, or since); Screen
    /// Recording as checked at launch.
    pub(crate) fn setup_known(&self) -> Polled {
        let ax = self.setup.borrow().ax_at_launch || self.hk_handle.get().is_some() || self.model.borrow().is_some();
        let screen = self.setup.borrow().screen_at_launch;
        Polled { ax, screen_here: screen, screen_child: None, ax_ms: 0.0, screen_ms: 0.0, child_ms: None }
    }

    /// Show the Set up window (`why`: for the log), building it the first time, and start the
    /// status checks. It never asks macOS for a permission by itself: only its buttons do.
    pub(crate) fn show_setup(&self, why: &str) {
        let t = Instant::now();
        let existing = self.setup_window();
        let built = existing.is_none();
        let win = existing.unwrap_or_else(|| {
            let w = Rc::new(SetupWindow::new(
                self.mtm,
                Rc::new(|e| {
                    if let Some(st) = state() {
                        st.on_setup_event(e);
                    }
                }),
            ));
            *self.setup_win.borrow_mut() = Some(w.clone());
            w
        });
        let build_ms = ms_since(t);
        let p = if win.is_visible() {
            let last = self.setup.borrow().last;
            last.unwrap_or_else(|| self.setup_known())
        } else {
            // A new opening: what this process knows without asking (an earlier opening's checks
            // may be minutes old) until this opening's first check arrives, milliseconds later.
            // The main button waits for that check.
            let me = std::process::id() as i32;
            let p = self.setup_known();
            let mut c = self.setup.borrow_mut();
            c.prev_front = NSWorkspace::sharedWorkspace()
                .frontmostApplication()
                .map(|a| a.processIdentifier())
                .filter(|&p| p != me);
            c.last = Some(p);
            c.checked = false;
            drop(c);
            win.set_primary_enabled(false);
            p
        };
        self.render_setup(&win, &p);
        let msg = if !p.ax {
            "Start with Accessibility: click Grant…, then turn on ZTab in System Settings."
        } else if !p.screen() {
            "⌥Tab works. Thumbnails are optional: Grant… turns them on. Skip Thumbnails (or closing) \
             stops this window from opening at launch."
        } else {
            "Everything is set up."
        };
        win.set_message(msg, MsgKind::Info);
        let (note, note_kind) = self.login_note.borrow().setup();
        win.set_login_note(note, note_kind);
        let asks = self.login_ask.get();
        win.set_login_question(asks);
        let t2 = Instant::now();
        self.set_own_closed(OwnWin::Setup, false);
        win.show(self.mtm);
        self.update_own_windows();
        log(&format!(
            "setup window shown ({why}): {} in {build_ms:.1} ms, shown in {:.1} ms, wid={}{}",
            if built { "built" } else { "reused" },
            ms_since(t2),
            win.window().windowNumber(),
            if asks {
                ", asking Start ZTab when I log in"
            } else if note.is_empty() {
                ""
            } else {
                ", with the start-at-login line"
            }
        ));
        self.start_setup_poll();
        self.front_setup_later("shown");
    }

    /// An accessory app may be refused activation (at launch nothing was clicked; after a grant
    /// the user is in System Settings): 300 ms after `SetupWindow::show`, if ZTab is not active
    /// with the window key, front it like a switch does (WindowServer request, then ordered in on
    /// this thread).
    fn front_setup_later(&self, why: &'static str) {
        after_on_main(Duration::from_millis(300), move || {
            let Some(st) = state() else { return };
            let Some(win) = st.setup_window() else { return };
            let active = NSApplication::sharedApplication(st.mtm).isActive();
            let key = win.window().isKeyWindow();
            log(&format!("setup window ({why}): app active={active} key={key}"));
            if win.is_visible()
                && !(active && key)
                && let Some(w) = st.win_info_of(win.window(), setup_window::WINDOW_TITLE)
            {
                log("setup window: not frontmost after activate; fronting it through the focuser");
                st.focuser.focus(w);
            }
        });
    }

    /// A permission was just granted while the window is open: bring it back in front of System
    /// Settings, so the result (and the next step) is seen. Only on that change, never per check.
    fn refront_setup(&self, win: &SetupWindow, why: &'static str) {
        if !win.is_visible() {
            return;
        }
        log(&format!("setup window: {why}: bringing it to the front"));
        win.show(self.mtm);
        self.update_own_windows();
        self.front_setup_later(why);
    }

    /// Show `p` in the window: the rows, the buttons' titles and the main button.
    fn render_setup(&self, win: &SetupWindow, p: &Polled) {
        let (clicks, at_launch) = {
            let c = self.setup.borrow();
            (c.clicks, c.screen_at_launch)
        };
        win.set_ax(p.ax, setup::grant_title(clicks[0]));
        win.set_row(Perm::ScreenRecording, setup::screen_row(p.screen(), at_launch), setup::grant_title(clicks[1]));
        win.set_primary(setup::primary(p.ax, p.screen()));
    }

    fn on_setup_event(&self, e: SetupEvent) {
        let Some(win) = self.setup_window() else { return };
        match e {
            SetupEvent::Grant(perm) => {
                let i = match perm {
                    Perm::Accessibility => 0,
                    Perm::ScreenRecording => 1,
                };
                let before = {
                    let mut c = self.setup.borrow_mut();
                    c.clicks[i] += 1;
                    c.clicks[i] - 1
                };
                let name = perm.name();
                let requested = self.settings.borrow().screen_recording_requested;
                match setup::grant_action(perm, before, requested) {
                    GrantAction::Request => {
                        if perm == Perm::ScreenRecording && !requested {
                            // macOS shows this dialog once per app: later runs open the page.
                            let s = Settings { screen_recording_requested: true, ..*self.settings.borrow() };
                            self.apply_settings(s, "asked macOS for Screen Recording");
                        }
                        // The request APIs talk to tccd and can take a while: never on this thread.
                        log(&format!(
                            "setup: Grant {name}: asking macOS (its dialog lists ZTab and offers Open System Settings)"
                        ));
                        let spawned = std::thread::Builder::new().name("ztab-setup-request".into()).spawn(move || {
                            let t = Instant::now();
                            let granted = match perm {
                                Perm::Accessibility => setup::request_accessibility(),
                                Perm::ScreenRecording => setup::request_screen_recording(),
                            };
                            log(&format!(
                                "setup: {name} request returned granted={granted} after {:.1} ms",
                                ms_since(t)
                            ));
                        });
                        if let Err(e) = spawned {
                            log(&format!(
                                "setup: could not start the request thread: {e}; opening System Settings instead"
                            ));
                            setup::open_pane(perm);
                        }
                        win.set_message(
                            &format!(
                                "In macOS's dialog, click Open System Settings, then turn on ZTab under {name}. \
                                 No dialog? Click Open System Settings… here."
                            ),
                            MsgKind::Info,
                        );
                    }
                    GrantAction::OpenPane => {
                        log(&format!("setup: Grant {name}: opening System Settings ({})", perm.pane_url()));
                        setup::open_pane(perm);
                        win.set_message(
                            &format!(
                                "System Settings › Privacy & Security › {name}: turn on ZTab. \
                                 Not in the list? Click + and choose ZTab in Applications."
                            ),
                            MsgKind::Info,
                        );
                    }
                }
                let last = self.setup.borrow().last;
                self.render_setup(&win, &last.unwrap_or_else(|| self.setup_known()));
            }
            SetupEvent::Restart => self.restart_for_setup("Restart ZTab clicked"),
            SetupEvent::Key(_) | SetupEvent::Moved => self.update_own_windows(),
            SetupEvent::LoginBox(on) => log(&format!(
                "setup window: Start ZTab when I log in {} (answered when the window closes)",
                if on { "ticked" } else { "unticked" }
            )),
            SetupEvent::Primary => {
                let kind = win.primary();
                log(&format!("setup window: {} clicked", kind.title()));
                if kind == Primary::SkipThumbnails && !self.settings.borrow().skip_screen_recording {
                    let s = Settings { skip_screen_recording: true, ..*self.settings.borrow() };
                    self.apply_settings(s, "Skip Thumbnails (Set up window)");
                }
                win.close();
            }
            SetupEvent::Closing => {
                self.stop_setup_poll();
                // Closed (not through the main button) with Accessibility on and Screen Recording
                // off, as this opening's checks saw it: the same as Skip Thumbnails, so it does
                // not open at every launch for a permission the user did not give.
                let (checked, restarting) = {
                    let c = self.setup.borrow();
                    (c.checked.then_some(c.last).flatten(), c.restarting)
                };
                // Closing answers the first launch's question, except for a restart: this ZTab is
                // about to exit, and the restarted one asks again.
                if !restarting {
                    self.answer_login("window closed");
                }
                if !restarting
                    && setup::skip_on_close(checked.as_ref())
                    && !self.settings.borrow().skip_screen_recording
                {
                    let s = Settings { skip_screen_recording: true, ..*self.settings.borrow() };
                    self.apply_settings(s, "Set up window closed without Screen Recording (as Skip Thumbnails)");
                }
                log("setup window closed");
                self.set_own_closed(OwnWin::Setup, true);
                self.update_own_windows();
                let wid = win.window().windowNumber();
                if wid > 0 {
                    self.thumbs.forget(wid as u32);
                }
                self.focus_away(OwnWin::Setup, "closed");
            }
        }
    }

    /// Check the permissions about every second on a `ztab-setup-poll` thread while the window
    /// is open (see `setup::poll`); each result is handled on the main thread.
    fn start_setup_poll(&self) {
        if self.setup.borrow().poll_stop.is_some() {
            return;
        }
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        {
            let mut c = self.setup.borrow_mut();
            c.poll_stop = Some(stop.clone());
            c.poll_logged = false;
        }
        let exe = std::env::current_exe().unwrap_or_default();
        let spawned = std::thread::Builder::new().name("ztab-setup-poll".into()).spawn(move || {
            let mut first = true;
            while !stop.load(Ordering::SeqCst) {
                let p = setup::poll(&exe, std::mem::replace(&mut first, false));
                if stop.load(Ordering::SeqCst) {
                    break;
                }
                DispatchQueue::main().exec_async(move || {
                    if let Some(st) = state() {
                        st.on_setup_poll(p);
                    }
                });
                for _ in 0..10 {
                    if stop.load(Ordering::SeqCst) {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(100));
                }
            }
        });
        if let Err(e) = spawned {
            log(&format!("setup: could not start the status checks: {e}"));
            self.setup.borrow_mut().poll_stop = None;
            if let Some(w) = self.setup_window() {
                w.set_primary_enabled(true);
            }
        }
    }

    fn stop_setup_poll(&self) {
        if let Some(stop) = self.setup.borrow_mut().poll_stop.take() {
            stop.store(true, Ordering::SeqCst);
        }
    }

    /// A status check: show it; Accessibility granted starts the tap and the window model now;
    /// Screen Recording granted after launch restarts ZTab (once).
    fn on_setup_poll(&self, p: Polled) {
        if self.setup.borrow().poll_stop.is_none() {
            return; // the window closed meanwhile
        }
        let (prev, logged) = {
            let mut c = self.setup.borrow_mut();
            c.checked = true;
            (c.last.replace(p), std::mem::replace(&mut c.poll_logged, true))
        };
        if !logged || prev.is_none_or(|q| !q.same_state(&p)) {
            log(&format!(
                "setup: accessibility={} screen_recording={} (this process {}, helper process {}); checked off the main thread in {:.1} / {:.1} / {} ms",
                p.ax,
                p.screen(),
                p.screen_here,
                p.screen_child.map(|b| b.to_string()).unwrap_or_else(|| "not asked".into()),
                p.ax_ms,
                p.screen_ms,
                p.child_ms.map(|v| format!("{v:.1}")).unwrap_or_else(|| "-".into())
            ));
        }
        let Some(win) = self.setup_window() else { return };
        self.render_setup(&win, &p);
        win.set_primary_enabled(true);
        let ax_flipped = p.ax && prev.is_some_and(|q| !q.ax);
        if p.ax && (ax_flipped || self.hk_handle.get().is_none() || self.model.borrow().is_none()) {
            if ax_flipped {
                log("setup: Accessibility granted: starting the tap and the window model");
                self.setup.borrow_mut().await_tap = self.hk_handle.get().is_none();
                // "⌥Tab works" is said once the tap is live (`hotkey_installed`); if it is not
                // after a few seconds, point at Restart ZTab.
                after_on_main(Duration::from_secs(4), || {
                    let Some(st) = state() else { return };
                    if st.hk_handle.get().is_none()
                        && let Some(w) = st.setup_window().filter(|w| w.is_visible())
                    {
                        log("setup: Accessibility is granted but the tap is not live after 4 s");
                        w.set_message(
                            "Accessibility is on, but ⌥Tab did not start. Click Restart ZTab.",
                            MsgKind::Warning,
                        );
                    }
                });
            }
            self.try_install_hotkey();
            self.ensure_model(false);
            self.refresh_menu();
        }
        let (at_launch, restart_saw_screen, restarting) = {
            let c = self.setup.borrow();
            (c.screen_at_launch, c.restart_saw_screen, c.restarting)
        };
        if restarting {
            return;
        }
        let screen_flipped = p.screen() && !prev.is_some_and(|q| q.screen());
        if setup::should_auto_restart(&p, at_launch, restart_saw_screen) {
            win.set_message("Screen Recording is on: restarting ZTab so that it can use it…", MsgKind::Info);
            self.restart_for_setup("Screen Recording was granted");
        } else if p.screen() && !at_launch && restart_saw_screen && screen_flipped {
            win.set_message(
                "Screen Recording is on, but macOS has not given it to this ZTab yet. Click Restart ZTab.",
                MsgKind::Warning,
            );
            self.refront_setup(&win, "Screen Recording granted");
        } else if ax_flipped {
            win.set_message(
                if self.hk_handle.get().is_some() {
                    self.ax_works_message(&p)
                } else {
                    "Accessibility is on: starting ⌥Tab…"
                },
                MsgKind::Info,
            );
            self.refront_setup(&win, "Accessibility granted");
        }
    }

    fn ax_works_message(&self, p: &Polled) -> &'static str {
        if p.screen() {
            "Accessibility is on: ⌥Tab works now."
        } else {
            "Accessibility is on: ⌥Tab works now. Thumbnails are optional."
        }
    }

    /// The tap went live: say so in the Set up window when it is waiting for it.
    pub(crate) fn setup_tap_live(&self) {
        if !std::mem::replace(&mut self.setup.borrow_mut().await_tap, false) {
            return;
        }
        let Some(w) = self.setup_window().filter(|w| w.is_visible()) else { return };
        let Some(p) = self.setup.borrow().last else { return };
        w.set_message(self.ax_works_message(&p), MsgKind::Info);
    }

    /// Restart ZTab (see `setup::relaunch_plan`): the new ZTab opens the window again (marker).
    /// Off the main thread: the marker, the plan and launchctl or the helper.
    pub(crate) fn restart_for_setup(&self, why: &str) {
        self.restart_self(why, None, None);
    }

    /// What a restart runs: `$XPC_SERVICE_NAME` for `setup::relaunch_plan` and the arguments.
    /// Isolated through $ZTAB_SETTINGS_DIR (the restarted ZTab does not inherit it): kept isolated
    /// with the flag, and never restarted through the (user's) login agent.
    fn restart_args(&self) -> (Option<String>, Vec<String>) {
        let mut args: Vec<String> = std::env::args().skip(1).collect();
        let mut xpc = std::env::var("XPC_SERVICE_NAME").ok();
        if self.paths.isolated {
            xpc = None;
            if !args.iter().any(|a| a == "--settings-dir")
                && let Some(dir) = self.paths.settings_file.parent()
            {
                args.push("--settings-dir".into());
                args.push(dir.to_string_lossy().into_owned());
            }
        }
        (xpc, args)
    }

    /// The stall watcher restarts ZTab when its main thread has been stuck in one unit of work
    /// for `after` and still is a second later (`sysstate::StallDetector::escalate`): the reopen
    /// event of a ZTab opened again while stuck lands on that stuck thread, and nothing else
    /// would end it. The restarted ZTab shows its status, saying it restarted and why. After
    /// such a restart it does not restart for this again within `WEDGE_REPEAT_GUARD_S`.
    pub(crate) fn arm_wedge_watchdog(&self, after: Duration) {
        let (xpc, args) = self.restart_args();
        let exe = std::env::current_exe().map(|p| std::fs::canonicalize(&p).unwrap_or(p)).unwrap_or_default();
        let fallback_exe = Some(std::path::PathBuf::from(&reopen::identity().stable));
        let w =
            setup::WedgeRestart { xpc, exe, fallback_exe, args, marker: health::marker_path(), log, flush: flush_log };
        let action = Box::new(move |blocked: Duration| {
            let at = WEDGE_RESTARTED_AT_MS.load(Ordering::SeqCst);
            let ago_s = now_ms().saturating_sub(at) as f64 / 1000.0;
            if at > 0 && ago_s < WEDGE_REPEAT_GUARD_S {
                log(&format!(
                    "wedge: the main thread has been stuck for {:.1} s; not restarting: this ZTab comes from a restart for that {ago_s:.0} s ago",
                    blocked.as_secs_f64()
                ));
                return;
            }
            setup::wedge_restart(&w, blocked, now_secs());
        });
        // The run-loop detector comes first (`start_stall_detector`); a probe one cannot escalate.
        let armed = self.stall.borrow().first().is_some_and(|d| d.escalate(after, WEDGE_CONFIRM, action));
        log(&format!(
            "wedge watchdog: {} (main thread stuck in one unit of work for {:.0} s, and still {} ms later: ZTab restarts itself)",
            if armed { "armed" } else { "not armed (no run-loop stall detector)" },
            after.as_secs_f64(),
            WEDGE_CONFIRM.as_millis()
        ));
    }

    /// Restart ZTab: for the Set up window (`health` None: its marker makes the new ZTab open
    /// that window again), or for a health check (`health`: the reason; its marker makes the new
    /// ZTab show its status, saying why it restarted, and keeps it from restarting again for the
    /// tap). Isolated settings stay isolated and never go through the user's login agent.
    /// `exe`: start this binary (the path ZTab is opened by, when another binary was installed
    /// there) instead of this process's own (which an upgrade may have removed).
    pub(crate) fn restart_self(&self, why: &str, health: Option<String>, exe: Option<std::path::PathBuf>) {
        if std::mem::replace(&mut self.setup.borrow_mut().restarting, true) {
            return;
        }
        if health.is_none()
            && let Some(w) = self.setup_window()
        {
            w.set_message("Restarting ZTab…", MsgKind::Info);
        }
        let (xpc, args) = self.restart_args();
        // Whether Screen Recording was seen granted: then the new ZTab does not restart itself
        // for it again (see `setup::should_auto_restart`).
        let screen_seen = self.setup.borrow().last.is_some_and(|p| p.screen());
        let who = if health.is_some() { "health" } else { "setup" };
        log(&format!("{who}: restarting ZTab ({why}); XPC_SERVICE_NAME={xpc:?}; screen recording seen={screen_seen}"));
        let spawned = std::thread::Builder::new().name("ztab-restart".into()).spawn(move || {
            let uid = unsafe { libc::getuid() };
            let exe = exe.unwrap_or_else(|| {
                std::env::current_exe().map(|p| std::fs::canonicalize(&p).unwrap_or(p)).unwrap_or_default()
            });
            let marker = match &health {
                None => setup::write_marker(&setup::marker_path(), now_secs(), screen_seen),
                Some(reason) => health::write_marker(&health::marker_path(), now_secs(), reason),
            };
            if let Err(e) = marker {
                log(&format!("{who}: could not write the restart marker: {e}"));
            }
            let flush = || log_flush(Duration::from_millis(500));
            let exit = || DispatchQueue::main().exec_async(|| exit_now(0));
            if setup::relaunch_then_exit(xpc.as_deref(), uid, &exe, &args, who, log, &flush, &exit).is_ok() {
                return;
            }
            DispatchQueue::main().exec_async(|| {
                let Some(st) = state() else { return };
                st.setup.borrow_mut().restarting = false;
                let msg = "ZTab could not restart itself (see ~/Library/Logs/ztab.log). Quit it and open it again.";
                if let Some(w) = st.setup_window().filter(|w| w.is_visible()) {
                    w.set_message(msg, MsgKind::Error);
                }
                if let Some(w) = st.settings_window().filter(|w| w.is_visible()) {
                    w.set_message(msg, MsgKind::Error);
                }
            });
        });
        if let Err(e) = spawned {
            log(&format!("setup: could not start the restart thread: {e}"));
            self.setup.borrow_mut().restarting = false;
        }
    }
}
