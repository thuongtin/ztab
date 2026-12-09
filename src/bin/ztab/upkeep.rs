//! Background upkeep while ZTab runs: thumbnail refresh, activity and pause, timers, workspace
//! observers, hotkey install, watchdog and secure input.

use super::*;

impl State {
    /// Every couple of seconds: update the pause state, and while the switcher is closed and
    /// background work is not paused, refresh stale thumbnails of on-screen windows in the
    /// background and drop cached thumbnails of windows that are gone.
    fn refresh_tick(&self) {
        self.read_activity();
        if self.active.get() || self.paused.get().is_some() {
            return;
        }
        let Some(m) = self.model() else { return };
        let ready = m.ready();
        let snap = m.snapshot();
        if ready {
            // Only a complete list may evict (a partial one would drop live thumbnails).
            let all: Vec<u32> = snap.windows.iter().map(|w| w.wid).collect();
            self.thumbs.retain_only(&all);
        }
        let onscreen: Vec<u32> = snap
            .mru
            .iter()
            .map(|&i| &snap.windows[i])
            .filter(|w| w.on_current_space && !w.minimized && !w.hidden_app)
            .map(|w| w.wid)
            .collect();
        self.thumbs.refresh_stale(&onscreen, REFRESH_MAX_AGE, REFRESH_BUDGET);
    }

    /// Apply the activity read the previous tick started, and start the next read. The read
    /// (WindowServer session dictionary, input idle time) runs on a background queue. Its result
    /// waits in a slot for the next tick, so it costs the main thread no extra wake-up, unless it
    /// changes the pause decision (screen locked or unlocked, the user went idle or came back):
    /// then it is applied at once.
    fn read_activity(&self) {
        self.apply_activity();
        let slot = self.activity_slot.clone();
        DispatchQueue::global_queue(GlobalQueueIdentifier::QualityOfService(DispatchQoS::Utility)).exec_async(
            move || {
                let a = objc2::rc::autoreleasepool(|_| sysstate::activity_now());
                let decisive = {
                    let mut s = slot.lock().unwrap_or_else(|e| e.into_inner());
                    s.latest = Some(a);
                    s.decisive(&a)
                };
                if decisive {
                    DispatchQueue::main().exec_async(|| {
                        if let Some(st) = state() {
                            st.apply_activity();
                        }
                    });
                }
            },
        );
    }

    /// Apply the newest background activity read, if any.
    fn apply_activity(&self) {
        let Some(mut a) = self.activity_slot.lock().unwrap_or_else(|e| e.into_inner()).latest.take() else { return };
        // The read may predate a ⌥Tab that `note_user_active` already counted.
        if let Some(t) = self.user_active_at.get() {
            a.idle_s = a.idle_s.min(t.elapsed().as_secs_f64());
        }
        self.set_activity(a);
    }

    fn set_activity(&self, a: Activity) {
        self.activity.set(a);
        {
            let mut s = self.activity_slot.lock().unwrap_or_else(|e| e.into_inner());
            s.applied = a;
            s.idle_limit_s = self.idle_limit_s.get();
        }
        self.update_pause();
    }

    /// The user just used ZTab: count them as present (resumes an idle pause at once). While
    /// paused for another reason, read the session state now (the screen cannot be locked if
    /// ⌥Tab reached ZTab, but a lock read can be up to a tick old).
    pub(crate) fn note_user_active(&self) {
        self.user_active_at.set(Some(Instant::now()));
        let mut a = self.activity.get();
        if a.idle_s > 0.0 {
            a.idle_s = 0.0;
            self.set_activity(a);
        }
        if self.paused.get().is_some() {
            self.read_activity();
        }
    }

    /// Pause or resume background work (thumbnail refresh here, the model's safety-net rescans
    /// and periodic window-list refresh) from the latest activity read and the NSWorkspace state.
    pub(crate) fn update_pause(&self) {
        let reason = sysstate::pause_reason(
            &self.activity.get(),
            self.displays_asleep.get(),
            self.session_active.get(),
            self.idle_limit_s.get(),
        );
        if reason == self.paused.get() {
            return;
        }
        match reason {
            Some(r) => log(&format!("background work paused ({r})")),
            None => log("background work resumed"),
        }
        self.paused.set(reason);
        // The app threads followed notifications all along; only a pause during which the screen
        // was off (locked, displays asleep, session switched out) warrants rescanning every app.
        if reason.is_some_and(|r| r != sysstate::PAUSE_IDLE) {
            self.pause_rescan.set(true);
        }
        let rescan = reason.is_none() && self.pause_rescan.replace(false);
        if let Some(m) = self.model() {
            m.set_paused(reason.is_some(), rescan);
        }
        self.schedule_timers();
    }

    /// Set up the periodic timers for the current state: the 1.5 s watchdog and the 2 s refresh
    /// while ZTab runs, or a single slow tick doing both while background work is paused (and
    /// the tap and the model are up and no session is open). Resuming restores them at once.
    pub(crate) fn schedule_timers(&self) {
        let installed = self.hk_handle.get().is_some() && self.model.borrow().is_some();
        let mode = match self.paused.get() {
            Some(r) if installed && !self.active.get() => {
                if r == sysstate::PAUSE_IDLE {
                    TimerMode::Idle
                } else {
                    TimerMode::ScreenOff
                }
            }
            _ => TimerMode::Normal,
        };
        if self.timer_mode.get() == Some(mode) {
            return;
        }
        for t in self.timers.borrow_mut().drain(..) {
            t.invalidate();
        }
        let make = |every: f64, tolerance: f64, f: fn(&State)| {
            let block = RcBlock::new(move |_t: NonNull<NSTimer>| {
                if let Some(st) = state() {
                    f(&st);
                }
            });
            // SAFETY: a repeating block timer on the current (main) run loop.
            let t = unsafe { NSTimer::scheduledTimerWithTimeInterval_repeats_block(every, true, &block) };
            t.setTolerance(tolerance);
            t
        };
        let timers = match mode {
            TimerMode::Normal => vec![
                make(WATCHDOG_EVERY_S, TIMER_TOLERANCE_S, State::watchdog),
                make(REFRESH_EVERY_S, TIMER_TOLERANCE_S, State::refresh_tick),
            ],
            TimerMode::Idle => vec![make(IDLE_TICK_S, 1.0, State::paused_tick)],
            TimerMode::ScreenOff => vec![make(SCREEN_OFF_TICK_S, 3.0, State::paused_tick)],
        };
        *self.timers.borrow_mut() = timers;
        if self.timer_mode.replace(Some(mode)).is_some() {
            log(&format!("timers: {mode:?}"));
        }
    }

    /// The single tick while background work is paused.
    fn paused_tick(&self) {
        self.watchdog();
        self.refresh_tick();
    }

    /// Displays asleep / awake and session switched out / back (NSWorkspace notifications, main
    /// queue).
    pub(crate) fn install_workspace_observers(&self) {
        let nc = NSWorkspace::sharedWorkspace().notificationCenter();
        let queue = NSOperationQueue::mainQueue();
        // SAFETY: the notification names are valid static NSStrings exported by AppKit.
        let names: [(&NSNotificationName, u8); 4] = unsafe {
            [
                (NSWorkspaceScreensDidSleepNotification, 0),
                (NSWorkspaceScreensDidWakeNotification, 1),
                (NSWorkspaceSessionDidResignActiveNotification, 2),
                (NSWorkspaceSessionDidBecomeActiveNotification, 3),
            ]
        };
        let mut obs = self.ws_observers.borrow_mut();
        for (name, kind) in names {
            let block = RcBlock::new(move |_n: NonNull<NSNotification>| {
                let Some(st) = state() else { return };
                match kind {
                    0 => st.displays_asleep.set(true),
                    1 => st.displays_asleep.set(false),
                    2 => st.session_active.set(false),
                    _ => st.session_active.set(true),
                }
                st.update_pause();
                // The lock state may have changed meanwhile (a display wake shows the lock screen).
                st.read_activity();
            });
            // SAFETY: valid name, nil object, main queue (the block runs on the main thread).
            obs.push(unsafe { nc.addObserverForName_object_queue_usingBlock(Some(name), None, Some(&queue), &block) });
        }
        // Screen lock / unlock (posted by loginwindow): read the session state at once instead of
        // at the next tick, which is 30 s apart while the screen is off.
        let dnc = NSDistributedNotificationCenter::defaultCenter();
        for name in ["com.apple.screenIsLocked", "com.apple.screenIsUnlocked"] {
            let block = RcBlock::new(move |_n: NonNull<NSNotification>| {
                if let Some(st) = state() {
                    log(name);
                    st.read_activity();
                }
            });
            let name = NSString::from_str(name);
            // SAFETY: valid name, nil object, main queue (the block runs on the main thread).
            obs.push(unsafe {
                dnc.addObserverForName_object_queue_usingBlock(Some(&name), None, Some(&queue), &block)
            });
        }
    }

    /// Install the event tap on its own thread (once Accessibility is granted). Its handler only
    /// queues each event to the main queue (FIFO), so a busy main thread delays ZTab's reaction
    /// but never the keyboard: the tap decides at once whether to swallow a key.
    pub(crate) fn try_install_hotkey(&self) {
        if self.hk_handle.get().is_some() || self.hk_installing.get() || !windows::ax_trusted() {
            return;
        }
        self.hk_installing.set(true);
        if let Err(e) = spawn_tap(self.settings.borrow().hotkeys) {
            self.hotkey_installed(Err(e), None);
        }
    }

    /// `live`: when the tap thread had the tap installed (for the launch timeline).
    pub(crate) fn hotkey_installed(&self, res: Result<HotkeyHandle, String>, live: Option<Instant>) {
        self.hk_installing.set(false);
        match res {
            Ok(h) => {
                // The shortcuts may have changed while the tap was being installed.
                h.set_bindings(self.settings.borrow().hotkeys);
                h.set_recording(self.settings_window().is_some_and(|w| w.is_recording()));
                let when = live
                    .map(|t| {
                        format!(
                            " (tap live {} ms after process start, here {:.1} ms later)",
                            since_launch(unix_of(t)),
                            ms_since(t)
                        )
                    })
                    .unwrap_or_default();
                log(&format!(
                    "hotkey installed ({:?}) on the ztab-tap thread: {} / {}{when}",
                    h.location(),
                    h.bindings().all.label(),
                    h.bindings().same_app.label()
                ));
                self.hk_handle.set(Some(h));
                self.refresh_menu();
                self.setup_tap_live();
                self.schedule_timers();
                self.check_usable();
            }
            Err(e) => {
                if !self.install_failed_logged.replace(true) {
                    log(&format!("hotkey install failed: {e}"));
                }
            }
        }
    }

    /// Periodic housekeeping: install the tap and start the model once Accessibility is
    /// granted, re-enable the tap if macOS disabled it, recover from a missed Option release,
    /// and follow secure input.
    pub(crate) fn watchdog(&self) {
        self.try_install_hotkey();
        self.ensure_model(false);
        if let Some(h) = self.hk_handle.get() {
            h.reenable();
            let panics = h.panics();
            if panics != self.hk_panics_seen.replace(panics) {
                log(&format!("event tap: {panics} panic(s) caught so far; each passed its key and closed the session"));
            }
            // The tap closed the session without an event for it (no known path does): end it,
            // but only once every event the tap emitted has been handled here, so a Commit still
            // queued behind a busy main thread is never pre-empted.
            if self.active.get() && !h.is_open() && self.hk_handled.get() == h.emitted() {
                log("watchdog: the tap is closed but a session is active; ending it");
                self.end_session();
            }
        }
        self.check_recording();
        self.check_secure_input();
    }

    /// Secure input (a password field, Terminal's Secure Keyboard Entry) hides every key from
    /// event taps, so ⌥Tab cannot work: say so in the menu and on the status icon.
    fn check_secure_input(&self) {
        let now = sysstate::secure_input();
        let prev = self.secure.borrow().clone();
        if now == prev {
            return;
        }
        match (&prev, &now) {
            (None, Some(s)) => log(&format!(
                "secure input on (frontmost: {:?} pid {:?}); Option+Tab is paused by macOS",
                s.app_name, s.pid
            )),
            (Some(_), None) => log("secure input off"),
            (Some(a), Some(b)) if a.app_name != b.app_name && b.app_name.is_some() => {
                log(&format!("secure input still on (frontmost: {:?} pid {:?})", b.app_name, b.pid))
            }
            _ => {}
        }
        *self.secure.borrow_mut() = now;
        self.refresh_secure_ui();
    }

    pub(crate) fn refresh_secure_ui(&self) {
        let menu = self.menu.borrow();
        let Some(m) = menu.as_ref() else { return };
        let secure = self.secure.borrow();
        match secure.as_ref() {
            Some(s) => {
                let who = s.app_name.as_deref().map(|n| format!(" (frontmost: {n})")).unwrap_or_default();
                m.secure.setTitle(&NSString::from_str(&format!("⚠ Secure input is on{who} — ⌥Tab is paused by macOS")));
                m.secure.setHidden(false);
                m.secure_sep.setHidden(false);
            }
            None => {
                m.secure.setHidden(true);
                m.secure_sep.setHidden(true);
            }
        }
        if let Some(button) = m.item.button(self.mtm) {
            let img =
                if secure.is_some() { m.img_secure.as_ref().or(m.img_normal.as_ref()) } else { m.img_normal.as_ref() };
            if let Some(img) = img {
                button.setImage(Some(img));
            }
            button.setToolTip(Some(&NSString::from_str(if secure.is_some() {
                "ZTab — secure input is on: macOS is not delivering ⌥Tab"
            } else {
                "ZTab — Option+Tab window switcher"
            })));
        }
    }

    pub(crate) fn refresh_menu(&self) {
        let Some((ax_item, sc_item)) = self.menu.borrow().as_ref().map(|m| (m.ax.clone(), m.screen.clone())) else {
            return;
        };
        let ax = windows::ax_trusted();
        // Cached after the first positive answer (the raw preflight costs ~5 ms).
        let sc = thumbs::screen_capture_allowed();
        let hk = self.hk_handle.get().is_some();
        ax_item.setTitle(&NSString::from_str(if ax && hk {
            "✓ Accessibility"
        } else if ax {
            "✓ Accessibility (restart ZTab if ⌥Tab does not work)"
        } else {
            "✗ Accessibility: ⌥Tab is off"
        }));
        sc_item.setTitle(&NSString::from_str(if sc {
            "✓ Screen Recording"
        } else {
            "✗ Screen Recording: no thumbnails"
        }));
        self.check_secure_input();
    }
}
