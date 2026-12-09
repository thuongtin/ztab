//! Applying settings and the Settings window: the login item, its first-launch note and ZTab's own windows.

use super::*;

impl State {
    /// Make `s` the settings in effect: the shortcuts go to the tap (one atomic store), the show
    /// delay applies from the next Open, and the file is written on the settings thread.
    pub(crate) fn apply_settings(&self, s: Settings, why: &str) {
        let before = *self.settings.borrow();
        *self.settings.borrow_mut() = s;
        if before.hotkeys != s.hotkeys
            && let Some(h) = self.hk_handle.get()
        {
            h.set_bindings(s.hotkeys);
        }
        if before.panel_look != s.panel_look {
            self.switcher.set_dark(s.panel_look.forced_dark());
        }
        if before != s {
            log(&format!("settings: {why}: {}", s.describe()));
            self.writer.save(&self.paths, s, |p, _, r| match r {
                Ok(()) => log(&format!("settings: saved {}", p.settings_file.display())),
                Err(e) => log(&format!("settings: could not save {}: {e}", p.settings_file.display())),
            });
        }
    }

    pub(crate) fn settings_window(&self) -> Option<Rc<SettingsWindow>> {
        self.settings_win.borrow().clone()
    }

    /// The Settings window, built (hidden, without a WindowServer window yet) if it does not
    /// exist. Launch builds it during the warm-up, before the stall detector starts, so the first
    /// "Settings…" does not pay the ~35 ms of creating its controls.
    pub(crate) fn build_settings_window(&self, when: &str) -> Rc<SettingsWindow> {
        if let Some(w) = self.settings_window() {
            return w;
        }
        let t = Instant::now();
        let w = Rc::new(SettingsWindow::new(
            self.mtm,
            Rc::new(|e| {
                if let Some(st) = state() {
                    st.on_settings_event(e);
                }
            }),
        ));
        log(&format!("settings window built {when} in {:.1} ms", ms_since(t)));
        *self.settings_win.borrow_mut() = Some(w.clone());
        w
    }

    /// Menu "Settings…": build the window the first time, show the current values, bring it to
    /// the front (activate, then make it key).
    pub(crate) fn show_settings(&self) {
        // A health status, if any, is set again by its caller after this.
        self.status_shown.set(false);
        let win = self.build_settings_window("on first open");
        win.set_values(&self.settings.borrow());
        let (msg, kind) = self.login_note.borrow().settings();
        win.set_message(&msg, kind);
        win.set_login(self.login_state.borrow().as_ref().map(|s| s.checked()));
        self.refresh_login_state();
        let t = Instant::now();
        self.set_own_closed(OwnWin::Settings, false);
        win.show(self.mtm);
        self.icons.prefetch([std::process::id() as i32]);
        self.update_own_windows();
        log(&format!("settings window shown ({:.1} ms) wid={}", ms_since(t), win.window().windowNumber()));
        // An accessory app may be refused activation; then front the window like a switch does
        // (WindowServer request, then makeKeyAndOrderFront on this thread).
        after_on_main(Duration::from_millis(300), || {
            let Some(st) = state() else { return };
            let Some(win) = st.settings_window() else { return };
            let active = NSApplication::sharedApplication(st.mtm).isActive();
            let key = win.window().isKeyWindow();
            log(&format!("settings window: app active={active} key={key}"));
            if win.window().isVisible()
                && !(active && key)
                && let Some(w) = st.win_info_of(win.window(), settings_window::WINDOW_TITLE)
            {
                log("settings window: not frontmost after activate; fronting it through the focuser");
                st.focuser.focus(w);
            }
        });
    }

    /// Whether one of ZTab's windows was closed and not shown since (see `own_closed`).
    pub(crate) fn own_closed(&self, which: OwnWin) -> bool {
        self.own_closed.get()[which as usize]
    }

    pub(crate) fn set_own_closed(&self, which: OwnWin, closed: bool) {
        let mut v = self.own_closed.get();
        v[which as usize] = closed;
        self.own_closed.set(v);
    }

    /// ZTab's open windows (the Settings window, the Set up window) as switcher entries, each
    /// with whether it is the key window. A window closed since it was last shown is left out
    /// (`windowWillClose:` comes while it is still visible).
    fn own_win_infos(&self) -> Vec<(WinInfo, bool)> {
        let mut v = Vec::new();
        if !self.own_closed(OwnWin::Settings)
            && let Some(w) = self.settings_window().filter(|w| w.is_visible())
            && let Some(i) = self.win_info_of(w.window(), settings_window::WINDOW_TITLE)
        {
            v.push((i, w.window().isKeyWindow()));
        }
        if !self.own_closed(OwnWin::Setup)
            && let Some(w) = self.setup_window().filter(|w| w.is_visible())
            && let Some(i) = self.win_info_of(w.window(), setup_window::WINDOW_TITLE)
        {
            v.push((i, w.window().isKeyWindow()));
        }
        v
    }

    /// One of ZTab's own windows as a window to front (no Accessibility needed: the focuser
    /// fronts it through WindowServer and orders it in through `raise_own_window`).
    pub(crate) fn win_info_of(&self, w: &objc2_app_kit::NSWindow, title: &str) -> Option<WinInfo> {
        if w.windowNumber() <= 0 {
            return None;
        }
        let f = w.frame();
        let primary_h =
            objc2_app_kit::NSScreen::screens(self.mtm).firstObject().map(|s| s.frame().size.height).unwrap_or(0.0);
        Some(WinInfo {
            wid: w.windowNumber() as u32,
            pid: std::process::id() as i32,
            app_name: "ZTab".into(),
            bundle_id: Some(settings::AGENT_LABEL.into()),
            title: title.into(),
            bounds: (f.origin.x, primary_h - f.origin.y - f.size.height, f.size.width, f.size.height),
            minimized: w.isMiniaturized(),
            on_current_space: !w.isMiniaturized(),
            hidden_app: false,
            z_index: 0,
            ax: None,
        })
    }

    /// Tell the model about ZTab's own windows (shown / moved / minimized / key / closing), so
    /// the switcher lists them like any other window. The key one is read from AppKit, not taken
    /// from the event, so the two windows' key changes can arrive in any order.
    pub(crate) fn update_own_windows(&self) {
        let Some(m) = self.model() else { return };
        let infos = self.own_win_infos();
        let key = infos.iter().find(|(_, k)| *k).map(|(w, _)| w.wid);
        m.set_own_windows(
            infos
                .into_iter()
                .map(|(w, _)| OwnWindow {
                    wid: w.wid,
                    app_name: w.app_name,
                    title: w.title,
                    bounds: w.bounds,
                    minimized: w.minimized,
                })
                .collect(),
            key,
        );
    }

    /// Read the login agent's state on the settings thread, then show it: the box is ticked only
    /// when the agent starts this binary; an agent that starts another copy (the app was moved, a
    /// dev build) or a missing program is shown unticked, with a warning, and ticking the box
    /// points it at this binary.
    fn refresh_login_state(&self) {
        let paths = self.paths.clone();
        let program = settings::current_program();
        self.writer.run(move || {
            let ls = paths.login_state(&program);
            DispatchQueue::main().exec_async(move || {
                let Some(st) = state() else { return };
                if let Some(w) = st.settings_window() {
                    w.set_login(Some(ls.checked()));
                    // A health status shown meanwhile already says what the login item does.
                    if let Some(msg) = login_warning(&ls).filter(|_| !st.status_shown.get()) {
                        w.set_message(&msg, MsgKind::Warning);
                    }
                }
                if st.login_state.borrow().as_ref() != Some(&ls) && matches!(ls, settings::LoginState::Elsewhere { .. })
                {
                    log(&format!("settings: start at login is {}", ls.describe()));
                }
                *st.login_state.borrow_mut() = Some(ls);
            });
        });
    }

    /// The checkbox: write or delete the agent file on the settings thread, then show the state
    /// read back from the file.
    fn set_login(&self, on: bool) {
        if let Some(w) = self.settings_window() {
            w.set_login(None);
        }
        // The user chose: the first-launch note is over, and ZTab never decides by itself again
        // (recorded as a line edit on the settings thread, after any save queued before; the
        // in-memory copy takes it now, so every later save keeps it).
        if self.login_note.replace(LoginNote::None) != LoginNote::None {
            self.show_login_note();
        }
        // This answers the first launch's question too: the Set up window stops asking.
        if self.login_ask.replace(false) {
            if let Some(w) = self.setup_window() {
                w.set_login_question(false);
            }
            log("login item: answered in Settings: the Set up window no longer asks");
        }
        let s = *self.settings.borrow();
        let record = !s.login_item_offered || s.login_item_retry;
        if record {
            *self.settings.borrow_mut() = Record::Settled.apply(&s);
            log(&format!("settings: start at login chosen in Settings: recording {}", Record::Settled.describe()));
        }
        let paths = self.paths.clone();
        let program = settings::current_program();
        self.writer.run(move || {
            let r = paths.set_login_file(on, &program).map_err(|e| e.to_string());
            if record && let Err(e) = paths.record(Record::Settled) {
                log(&format!("settings: could not record the choice: {e}"));
            }
            let now = paths.login_state(&program);
            log(&format!(
                "settings: start at login {} -> {} ({}{}){}",
                if on { "on" } else { "off" },
                now.describe(),
                paths.agent_plist.display(),
                if paths.isolated { ", isolated" } else { "" },
                r.as_ref().err().map(|e| format!(" error: {e}")).unwrap_or_default()
            ));
            DispatchQueue::main().exec_async(move || {
                let Some(st) = state() else { return };
                if let Some(w) = st.settings_window() {
                    w.set_login(Some(now.checked()));
                    match (&r, login_warning(&now)) {
                        (Err(e), _) => w.set_message(&format!("Could not change the login item: {e}"), MsgKind::Error),
                        (Ok(()), Some(msg)) => w.set_message(&msg, MsgKind::Warning),
                        (Ok(()), None) if now.checked() => {
                            w.set_message("ZTab will start when you log in.", MsgKind::Info)
                        }
                        (Ok(()), None) => w.set_message("ZTab will not start at login.", MsgKind::Info),
                    }
                }
                *st.login_state.borrow_mut() = Some(now);
            });
        });
    }

    /// The first-launch rule at launch (see `settings::first_launch`): the evidence and the
    /// decision are a few `stat`s on the main thread (measured and logged; `prior` was taken
    /// before the log and the instance lock existed); the record is written on the settings
    /// thread, and the in-memory settings take it from that result. Returns whether this launch
    /// asks (`FirstLaunch::Ask`): then the Set up window opens with "Start ZTab when I log in"
    /// (ticked by default), and closing it answers (`answer_login`). ZTab never turns the login
    /// item on without that answer.
    pub(crate) fn first_launch_login(&self, prior: settings::PriorRun) -> bool {
        let (d, program, ms) = decide_first_launch(&self.paths, &self.settings.borrow(), prior);
        let iso = if self.paths.isolated { " [isolated]" } else { "" };
        let again = if self.settings.borrow().login_item_retry {
            " (again: the last launch's question is still open)"
        } else {
            ""
        };
        match &d {
            FirstLaunch::Settled => {
                log(&format!(
                    "login item: settled before (login_item_offered = true){iso}: not changed (checked in {ms:.2} ms)"
                ));
                return false;
            }
            FirstLaunch::NotInstalled(why) => {
                log(&format!("login item: not asked about: this copy is {why} ({program}; checked in {ms:.2} ms)"));
                return false;
            }
            FirstLaunch::RanBefore(signs) => log(&format!(
                "login item: ZTab ran before for this user{iso} (found {}): left as it is, recording that (checked in {ms:.2} ms)",
                signs.join(", ")
            )),
            FirstLaunch::Ask => log(&format!(
                "login item: first launch for this user{iso}: asking in the Set up window{again} (checked in {ms:.2} ms)"
            )),
        }
        let ask = d == FirstLaunch::Ask;
        self.login_ask.set(ask);
        let paths = self.paths.clone();
        self.writer.run(move || {
            let a = paths.apply_first_launch(&d);
            log(&format!(
                "login item: {}{}",
                a.done.join("; "),
                if a.errors.is_empty() { String::new() } else { format!("; error: {}", a.errors.join("; ")) },
            ));
            DispatchQueue::main().exec_async(move || {
                let Some(st) = state() else { return };
                let Some(r) = a.record else { return };
                let cur = *st.settings.borrow();
                // Answered meanwhile (the window closed, or the Settings box): that record is
                // newer than this one, and was written after it.
                if !(r == Record::Retry && cur.login_item_offered) {
                    *st.settings.borrow_mut() = r.apply(&cur);
                }
            });
        });
        ask
    }

    /// The first launch's question answered (`why`: the Set up window closed): ticked writes the
    /// login agent for this binary, unticked leaves start at login off; either records the
    /// question as settled (on the settings thread; the in-memory copy takes it now, so every
    /// later save keeps it). When the agent cannot be written the question stays open (the next
    /// launch asks again) and the windows say so. Nothing when no question is open.
    pub(crate) fn answer_login(&self, why: &str) {
        if !self.login_ask.replace(false) {
            return;
        }
        let Some(win) = self.setup_window() else { return };
        let Some(on) = win.login_choice() else { return };
        win.set_login_question(false);
        log(&format!(
            "login item: answered in the Set up window ({why}): Start ZTab when I log in {}",
            if on { "ticked" } else { "unticked" }
        ));
        let s = *self.settings.borrow();
        *self.settings.borrow_mut() = Record::Settled.apply(&s);
        let paths = self.paths.clone();
        let program = settings::current_program();
        self.writer.run(move || {
            let a = paths.apply_login_answer(on, &program);
            let now = paths.login_state(&program);
            log(&format!(
                "login item: {}{}; start at login is {} ({}){}",
                a.done.join("; "),
                if a.errors.is_empty() { String::new() } else { format!("; error: {}", a.errors.join("; ")) },
                now.describe(),
                paths.agent_plist.display(),
                match &a.login {
                    LoginApplied::TurnedOn if now.checked() =>
                        "; ZTab will start when the user logs in (Settings… can turn that off)",
                    LoginApplied::Failed(_) => "; not turned on: the next launch asks again",
                    _ => "",
                }
            ));
            DispatchQueue::main().exec_async(move || {
                let Some(st) = state() else { return };
                if a.record == Some(Record::Retry) {
                    let cur = *st.settings.borrow();
                    *st.settings.borrow_mut() = Settings { login_item_offered: false, login_item_retry: true, ..cur };
                    // A save queued meanwhile (the Set up window saves as it closes) carried the
                    // optimistic settled record and ran after the retry was recorded: record it
                    // again, after any such save (later saves take the repaired copy above).
                    let paths = st.paths.clone();
                    st.writer.run(move || match paths.record(Record::Retry) {
                        Ok(true) => log("login item: the retry record was overwritten by a save: recorded again"),
                        Ok(false) => {}
                        Err(e) => log(&format!("login item: could not record the retry again: {e}")),
                    });
                }
                if let Some(w) = st.settings_window() {
                    w.set_login(Some(now.checked()));
                }
                *st.login_state.borrow_mut() = Some(now);
                if let LoginApplied::Failed(e) = a.login {
                    *st.login_note.borrow_mut() = LoginNote::Failed(e);
                    st.show_login_note();
                }
            });
        });
    }

    /// The first launch's answer could not be carried out (`login_note`), in the windows that
    /// are built: the Set up window's login line, the Settings window's message (when it is
    /// open). Cleared when the user changes the box.
    pub(crate) fn show_login_note(&self) {
        let note = self.login_note.borrow().clone();
        if let Some(w) = self.setup_window() {
            let (text, kind) = note.setup();
            w.set_login_note(text, kind);
            if w.is_visible() {
                log(&format!(
                    "login item: the Set up window's start-at-login line {}",
                    if text.is_empty() { "cleared" } else { "shown" }
                ));
            }
        }
        if note != LoginNote::None
            && let Some(w) = self.settings_window()
            && w.is_visible()
        {
            let (msg, kind) = note.settings();
            w.set_message(&msg, kind);
        }
    }

    /// The tap lets every key through while a recorder captures (and only then).
    fn set_tap_recording(&self, on: bool) {
        if let Some(h) = self.hk_handle.get()
            && h.is_recording() != on
        {
            h.set_recording(on);
            log(&format!(
                "settings: shortcut recorder {}",
                if on { "capturing (tap passes every key)" } else { "stopped (tap active)" }
            ));
        }
    }

    fn on_recorded(&self, which: Which, code: u16, mods: Mods) {
        let Some(win) = self.settings_window() else { return };
        let cur = *self.settings.borrow();
        let other = match which {
            Which::All => cur.hotkeys.same_app,
            Which::SameApp => cur.hotkeys.all,
        };
        let checked =
            Binding::from_recorded(code, mods).and_then(|b| hotkey::validate(which, b, other).map(|w| (b, w)));
        match checked {
            Err(msg) => {
                // Keep capturing: the user tries another combination (or presses Esc).
                log(&format!("settings: recorder refused keycode {code:#04x} {mods:?}: {msg}"));
                win.set_message(&msg, MsgKind::Error);
            }
            Ok((b, warning)) => {
                log(&format!("settings: recorder captured {} for {}", b.label(), which.describe()));
                let mut s = cur;
                match which {
                    Which::All => s.hotkeys.all = b,
                    Which::SameApp => s.hotkeys.same_app = b,
                }
                // The new shortcut is in the tap before the recorder stops and the tap resumes.
                self.apply_settings(s, &format!("recorded {} for {}", b.label(), which.describe()));
                win.set_values(&s);
                win.stop_recording();
                match warning {
                    Some(w) => win.set_message(&w, MsgKind::Warning),
                    None => win.set_message(
                        &format!("{} is now the shortcut for {}.", b.label(), which.describe()),
                        MsgKind::Info,
                    ),
                }
            }
        }
    }

    fn on_settings_event(&self, e: SettingsEvent) {
        let Some(win) = self.settings_window() else { return };
        match e {
            SettingsEvent::Delay(ms) => {
                win.set_delay_label(ms);
                let s = Settings { show_delay_ms: ms, ..*self.settings.borrow() };
                self.apply_settings(s, "show delay");
            }
            SettingsEvent::Screen(p) => {
                let s = Settings { panel_screen: p, ..*self.settings.borrow() };
                self.apply_settings(s, "switcher display");
            }
            SettingsEvent::Look(l) => {
                let s = Settings { panel_look: l, ..*self.settings.borrow() };
                self.apply_settings(s, "switcher appearance");
            }
            SettingsEvent::Login(on) => self.set_login(on),
            SettingsEvent::Recorded(which, code, mods) => self.on_recorded(which, code, mods),
            SettingsEvent::Recording(_, _) => {
                win.set_message(
                    if win.is_recording() { "Press the new shortcut (Esc cancels)." } else { "" },
                    MsgKind::Info,
                );
                self.set_tap_recording(win.is_recording());
            }
            SettingsEvent::Restore => {
                win.stop_recording();
                let s = self.settings.borrow().restored();
                self.apply_settings(s, "restore defaults");
                win.set_values(&s);
                win.set_message(
                    &format!(
                        "Defaults restored: {} ms, {} and {}.",
                        s.show_delay_ms,
                        s.hotkeys.all.label(),
                        s.hotkeys.same_app.label()
                    ),
                    MsgKind::Info,
                );
            }
            SettingsEvent::Key(key) => {
                if !key {
                    win.stop_recording();
                }
                self.update_own_windows();
            }
            SettingsEvent::Miniaturized(min) => {
                self.update_own_windows();
                if min {
                    // Like closing it: ZTab would stay active with no window to type into. (The
                    // window has no minimize button; this covers a minimize from elsewhere.)
                    self.focus_away(OwnWin::Settings, "minimized");
                }
            }
            SettingsEvent::Moved => self.update_own_windows(),
            SettingsEvent::Closing => {
                win.stop_recording();
                self.status_shown.set(false);
                let wid = win.window().windowNumber();
                self.set_own_closed(OwnWin::Settings, true);
                self.update_own_windows();
                if wid > 0 {
                    self.thumbs.forget(wid as u32);
                }
                self.focus_away(OwnWin::Settings, "closed");
            }
        }
    }

    /// One of ZTab's windows is closing or was minimized (`why`) while ZTab is the active app: an
    /// accessory app with no other window would keep the keyboard focus. When ZTab's other window
    /// is open it gets the focus; otherwise switch to the most recently used open window on the
    /// current Space (as closing a window does in any app), or, without the window model (no
    /// Accessibility yet), activate the app that was in front before the Set up window opened.
    pub(crate) fn focus_away(&self, which: OwnWin, why: &str) {
        if !NSApplication::sharedApplication(self.mtm).isActive() {
            return;
        }
        let name = which.name();
        match which {
            OwnWin::Settings => {
                if let Some(w) = self.setup_window().filter(|w| w.is_visible()) {
                    log(&format!("{name} {why}: the Set up window gets the focus"));
                    w.show(self.mtm);
                    return;
                }
            }
            OwnWin::Setup => {
                if let Some(w) = self.settings_window().filter(|w| w.is_visible() && !w.window().isMiniaturized()) {
                    log(&format!("{name} {why}: the Settings window gets the focus"));
                    w.show(self.mtm);
                    return;
                }
            }
        }
        let Some(m) = self.model() else {
            let prev = self.setup.borrow().prev_front;
            let app = prev.and_then(objc2_app_kit::NSRunningApplication::runningApplicationWithProcessIdentifier);
            match app {
                Some(a) => {
                    let ok = a.activateWithOptions(objc2_app_kit::NSApplicationActivationOptions::empty());
                    log(&format!(
                        "{name} {why}: no window model; activating the app in front before (pid {}): {ok}",
                        a.processIdentifier()
                    ));
                }
                None => log(&format!("{name} {why}: no window model and no app to give the focus to")),
            }
            return;
        };
        let snap = m.snapshot();
        let own = std::process::id() as i32;
        let target = snap
            .mru
            .iter()
            .map(|&i| &snap.windows[i])
            .find(|w| w.pid != own && !w.minimized && !w.hidden_app && w.on_current_space);
        match target {
            Some(w) => {
                log(&format!("{name} {why}: focusing the most recent window wid={} app={}", w.wid, w.app_name));
                self.focuser.focus(w.clone());
                m.note_focused(w.wid);
            }
            None => log(&format!("{name} {why}: no window to focus")),
        }
    }

    /// Watchdog: a recorder must never leave the tap passing keys once it is not capturing in
    /// the key window any more.
    pub(crate) fn check_recording(&self) {
        let Some(h) = self.hk_handle.get() else { return };
        if !h.is_recording() {
            return;
        }
        let win = self.settings_window();
        let capturing = win.as_ref().is_some_and(|w| w.is_recording() && w.window().isKeyWindow());
        if !capturing {
            if let Some(w) = win {
                w.stop_recording();
            }
            h.set_recording(false);
            log("watchdog: no recorder is capturing in the key window; the tap is active again");
        }
    }
}
