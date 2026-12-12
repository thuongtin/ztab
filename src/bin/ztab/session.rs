//! One switcher session: the model, opening and showing the panel, thumbnails, selection and commit.

use super::*;

/// The model already indexed the complete list. Only same-app filtering changes indices.
fn session_windows(
    snap: Snapshot,
    same_app: bool,
    active_pid: Option<i32>,
) -> (Vec<WinInfo>, Option<usize>, Vec<usize>) {
    if !same_app {
        return (snap.windows, snap.current, snap.mru);
    }
    let mut map: Vec<Option<usize>> = vec![None; snap.windows.len()];
    let mut out = Vec::with_capacity(snap.windows.len());
    for (i, w) in snap.windows.into_iter().enumerate() {
        if Some(w.pid) == active_pid {
            map[i] = Some(out.len());
            out.push(w);
        }
    }
    let current = snap.current.and_then(|c| map[c]);
    let mru = snap.mru.iter().filter_map(|&i| map[i]).collect();
    (out, current, mru)
}

/// Center of a window's CG bounds (x, y, w, h): the point whose display shows the panel when it
/// follows the active window.
fn window_center(b: (f64, f64, f64, f64)) -> (f64, f64) {
    (b.0 + b.2 / 2.0, b.1 + b.3 / 2.0)
}

/// Which window a session preselects, stepping through the switcher's own order (windows grouped
/// by app: the current app's windows first, most recent first with its minimized ones last, then
/// the other apps by their first window, i.e. their most recent open window; see
/// `model::order_mru`). Without Shift: the window
/// after the current one, so ⌥Tab goes through the current app's other windows before it reaches
/// the next app; with Shift: the one before it (wrapping to the last). With no current window
/// (desktop focus, or ⌥` in an app whose focused window is not listed): the first (Shift: the
/// last).
fn initial_selection(current: Option<usize>, n: usize, reverse: bool) -> Option<usize> {
    if n == 0 {
        return None;
    }
    Some(match (current, reverse) {
        (Some(c), false) => (c + 1) % n,
        (Some(c), true) => (c + n - 1) % n,
        (None, false) => 0,
        (None, true) => n - 1,
    })
}

/// Tab / Shift+Tab: the tile `delta` steps from `cur` among `n` (wrapping), skipping tiles
/// whose window was closed. When every other tile is closed, the selection stays.
fn step_index(cur: usize, delta: isize, n: usize, closed: impl Fn(usize) -> bool) -> usize {
    if n == 0 {
        return cur;
    }
    let mut i = cur;
    for _ in 0..n {
        i = (i as isize + delta).rem_euclid(n as isize) as usize;
        if !closed(i) {
            return i;
        }
    }
    cur
}

impl State {
    pub(crate) fn model(&self) -> Option<Rc<WindowModel>> {
        self.model.borrow().clone()
    }

    /// Close the tap's session `session` (unless the tap has opened a newer one meanwhile).
    pub(crate) fn close_tap(&self, session: u64) {
        if let Some(h) = self.hk_handle.get() {
            h.close_session(session);
        }
    }

    /// Start the window model (once). Needs Accessibility to see anything but the CG list.
    pub(crate) fn ensure_model(&self, force: bool) {
        if self.model.borrow().is_some() || !(force || windows::ax_trusted()) {
            return;
        }
        self.adopt_model(WindowModel::start(self.mtm));
    }

    /// Take over a started window model (main() starts it before AppKit when it can).
    pub(crate) fn adopt_model(&self, m: Rc<WindowModel>) {
        if self.model.borrow().is_some() {
            return;
        }
        m.set_event_sink(Box::new(|e| {
            if let Some(st) = state() {
                st.on_model_event(e);
            }
        }));
        m.set_paused(self.paused.get().is_some(), false);
        *self.model.borrow_mut() = Some(m);
        self.model_started_at.set(Some(Instant::now()));
        log("window model started");
        // ZTab's windows already open (the Set up window, when Accessibility was granted while it
        // was open) are listed from now on.
        self.update_own_windows();
        self.schedule_timers();
        self.poll_model_ready(Instant::now());
    }

    /// Log once when the model has scanned every app, then prefetch every app icon.
    fn poll_model_ready(&self, started: Instant) {
        let Some(m) = self.model() else { return };
        self.check_usable();
        if m.ready() {
            self.model_ready_logged.set(true);
            let snap = m.snapshot();
            let pids: Vec<i32> = snap.windows.iter().map(|w| w.pid).collect();
            self.icons.prefetch(pids);
            log(&format!(
                "model ready after {:.0} ms ({} ms after process start): {} windows; {}",
                ms_since(started),
                since_launch(now_secs()),
                snap.windows.len(),
                m.stats()
            ));
            return;
        }
        if started.elapsed() > Duration::from_secs(30) {
            log(&format!("model not ready after 30 s: {}", m.stats()));
            self.model_ready_logged.set(true);
            return;
        }
        // Fine-grained during start-up (a cheap check under one lock), so the icons prefetch and
        // the log line are not held back by the poll.
        let every = if started.elapsed() < Duration::from_secs(2) { 5 } else { 50 };
        after_on_main(Duration::from_millis(every), move || {
            if let Some(st) = state() {
                st.poll_model_ready(started);
            }
        });
    }

    /// Log once when ⌥Tab first works: the tap is installed, the main thread runs, and the window
    /// model has a window list (with only some apps scanned so far, the switcher already lists
    /// every window from it).
    pub(crate) fn check_usable(&self) {
        if self.usable_logged.get()
            || self.hk_handle.get().is_none()
            || !self.model().is_some_and(|m| m.has_window_list())
        {
            return;
        }
        self.usable_logged.set(true);
        log(&format!(
            "first ⌥Tab usable {} ms after process start (tap live, main thread running, window list ready)",
            since_launch(now_secs())
        ));
    }

    /// Start a switcher session. Returns false if there is nothing to show. `tap_ms`: how long the
    /// Open waited between the event tap and this call, for the log.
    pub(crate) fn open(&self, reverse: bool, same_app: bool, tap_ms: Option<f64>) -> bool {
        let t0 = Instant::now();
        let Some(model) = self.model() else {
            log("open: window model not running (Accessibility not granted?)");
            return false;
        };
        let gen_ = self.generation.get() + 1;
        self.generation.set(gen_);

        let snap = model.snapshot();
        let t_list = ms_since(t0);
        let anchor = match self.settings.borrow().panel_screen {
            PanelScreen::Pointer => None,
            PanelScreen::ActiveWindow => snap.current.map(|c| window_center(snap.windows[c].bounds)),
        };
        let active_pid = snap.active_pid.or_else(|| snap.current.map(|c| snap.windows[c].pid));
        let (list, current, mru) = session_windows(snap, same_app, active_pid);
        let Some(sel) = initial_selection(current, list.len(), reverse) else {
            log(&format!("open: no windows (same_app={same_app} active_pid={active_pid:?})"));
            return false;
        };

        let mut group = 0usize;
        let mut tiles = Vec::with_capacity(list.len());
        let mut missing = HashSet::new();
        for (i, w) in list.iter().enumerate() {
            if i > 0 && list[i - 1].pid != w.pid {
                group += 1;
            }
            let tile = self.make_tile(w, group, false);
            if tile.icon.is_none() {
                missing.insert(i);
            }
            tiles.push(tile);
        }

        // No capture here: a quick tap (the common case) never shows the panel, and its switch
        // must not compete with captures. `show_now` captures what is stale. The tile labels are
        // rendered off the main thread during the show delay (only those not cached).
        let t_labels = Instant::now();
        let screen = self.switcher.screen_for(anchor);
        let labels = self.switcher.prefetch_labels(&tiles, screen.as_deref());
        let labels_ms = ms_since(t_labels);
        let mru_wids: Vec<String> = mru.iter().map(|&i| list[i].wid.to_string()).collect();
        let order_wids: Vec<String> = list.iter().map(|w| w.wid.to_string()).collect();
        let tap = tap_ms.map(|ms| format!(" tap_to_main_ms={ms:.1}")).unwrap_or_default();
        let delay = self.settings.borrow().show_delay_ms;
        log(&format!(
            "open: {} windows, current={current:?} selected={sel} wid={} (reverse={reverse}, same_app={same_app}) \
             active_pid={active_pid:?} mru={} order={} delay_ms={delay} list_ms={t_list:.2} labels_queued={labels} \
             labels_ms={labels_ms:.2} total_ms={:.2}{tap}",
            list.len(),
            list[sel].wid,
            mru_wids.join(","),
            order_wids.join(","),
            ms_since(t0)
        ));
        *self.wins.borrow_mut() = list;
        *self.pending_tiles.borrow_mut() = Some(tiles);
        self.panel_anchor.set(anchor);
        *self.icon_missing.borrow_mut() = missing;
        self.closed.borrow_mut().clear();
        self.selected.set(sel);
        self.active.set(true);
        self.schedule_timers();
        self.opened_at.set(Some(t0));
        self.open_tap_ms.set(tap_ms);
        self.session_landed.borrow_mut().clear();
        self.mru_order.replace(mru);

        // Show after the delay (Settings: 0-300 ms, default 120) so a quick Option+Tab just
        // flips windows; 0 shows it at once.
        if delay == 0 {
            self.show_now();
        } else {
            after_on_main_exact(Duration::from_millis(delay), move || {
                if let Some(st) = state()
                    && st.generation.get() == gen_
                {
                    st.show_now();
                }
            });
        }
        true
    }

    /// Launch: draw the panel once, invisibly, with the current windows (before the stall
    /// detector starts), so the first ⌥Tab does not pay the one-time setup (measured 80 ms of
    /// main-thread time on the first show otherwise).
    pub(crate) fn warm_up_panel(&self) {
        let Some(m) = self.model() else { return };
        if self.active.get() {
            return;
        }
        let t = Instant::now();
        let snap = m.snapshot();
        // Windows without a thumbnail yet get a placeholder bitmap, so the image path is warmed.
        let mut group = 0usize;
        let mut tiles: Vec<Tile> = Vec::with_capacity(snap.windows.len());
        for (i, w) in snap.windows.iter().enumerate() {
            if i > 0 && snap.windows[i - 1].pid != w.pid {
                group += 1;
            }
            tiles.push(self.make_tile(w, group, true));
        }
        let n = tiles.len();
        self.switcher.warm_up(tiles);
        log(&format!(
            "panel warm-up: {n} tiles, {:.1} ms (draw {:.1} ms; {})",
            ms_since(t),
            self.switcher.take_max_draw_ms(),
            self.switcher.layer_info()
        ));
        after_on_main(Duration::from_millis(200), || {
            if let Some(st) = state() {
                st.switcher.end_warm_up();
            }
        });
    }

    pub(crate) fn show_now(&self) {
        if !self.active.get() {
            return;
        }
        let Some(tiles) = self.pending_tiles.borrow_mut().take() else { return };
        let has_thumb: Vec<bool> = tiles.iter().map(|t| t.thumbnail.is_some()).collect();
        let t_show = Instant::now();
        let screen = self.switcher.screen_for(self.panel_anchor.get());
        self.switcher.show_on(tiles, self.selected.get(), screen.as_deref());
        let show_ms = ms_since(t_show);
        self.capture_for_panel();
        // Panel frame in CG (top-left origin) coordinates, for diagnostics / e2e tests.
        let f = self.switcher.panel().frame();
        let primary_h =
            objc2_app_kit::NSScreen::screens(self.mtm).firstObject().map(|s| s.frame().size.height).unwrap_or(0.0);
        let (px, py) = (f.origin.x, primary_h - f.origin.y - f.size.height);
        let centers: Vec<String> = {
            let wins = self.wins.borrow();
            self.switcher
                .layout()
                .tiles
                .iter()
                .zip(wins.iter())
                .zip(has_thumb.iter())
                // Tiles scrolled out of view have an empty rect: no point on screen to report.
                .filter(|((r, _), _)| r.w > 0.0)
                .map(|((r, w), t)| format!("{}:{:.0},{:.0}:{}", w.wid, px + r.cx(), py + r.cy(), u8::from(*t)))
                .collect()
        };
        let after = self.opened_at.get().map(ms_since).unwrap_or(0.0);
        log(&format!(
            "panel shown: cg_frame={} {} {} {} open_to_show_ms={after:.1} show_ms={show_ms:.1} ({}) thumbs={}/{} tiles={}",
            px,
            py,
            f.size.width,
            f.size.height,
            self.switcher.last_show_breakdown(),
            has_thumb.iter().filter(|t| **t).count(),
            has_thumb.len(),
            centers.join(";")
        ));
        // How long the main thread stays busy after ordering the panel in (the rest of this unit
        // of work, Core Animation's commit with the panel's first draw, anything queued behind),
        // whatever the stall threshold: the panel is on screen at the end of it.
        let (opened, tap_ms, delay) =
            (self.opened_at.get(), self.open_tap_ms.get(), self.settings.borrow().show_delay_ms);
        sysstate::when_main_idle(t_show, move |busy, longest| {
            let key = opened.map(|t| ms_since(t) + tap_ms.unwrap_or(0.0));
            let key = key
                .map(|k| format!(" key_to_settled_ms={k:.1} (after the {delay} ms delay: {:.1})", k - delay as f64))
                .unwrap_or_default();
            log(&format!(
                "panel settled: main thread busy {busy:.1} ms after ordering it in (longest unit {longest:.1} ms){key}"
            ));
        });
    }

    /// The panel is visible: capture, in the background, the windows whose thumbnail is missing
    /// or older than `SHOW_CAPTURE_MAX_AGE`: the selected one first, then in MRU order. Minimized
    /// windows and windows of hidden apps are skipped (they cannot be captured; their image is
    /// the one taken when they lost focus); windows that failed recently back off.
    fn capture_for_panel(&self) {
        let gen_ = self.generation.get();
        let wins = self.wins.borrow();
        let sel = self.selected.get();
        let order = self.mru_order.borrow();
        let wids: Vec<u32> = std::iter::once(sel)
            .chain(order.iter().copied().filter(|&i| i != sel))
            .filter_map(|i| wins.get(i))
            .filter(|w| !w.minimized && !w.hidden_app)
            .map(|w| w.wid)
            .collect();
        self.thumbs.capture_stale(wids, Some(SHOW_CAPTURE_MAX_AGE), THUMB_MAX_W, THUMB_MAX_H, gen_, |g, wid, img| {
            if let Some(st) = state() {
                st.on_thumbnail(g, wid, img);
            }
        });
    }

    fn on_thumbnail(&self, generation: u64, wid: u32, img: Retained<NSImage>) {
        if generation != self.generation.get() || !self.active.get() {
            return;
        }
        self.note_landed(wid);
        self.put_thumbnail(wid, img);
    }

    fn note_landed(&self, wid: u32) {
        let at = self.opened_at.get().map(ms_since).unwrap_or(0.0);
        self.session_landed.borrow_mut().push((wid, at));
    }

    /// A background capture (`refresh_stale` / `capture_one`) landed in the cache.
    pub(crate) fn on_thumb_update(&self, wid: u32) {
        if !self.active.get() {
            return;
        }
        self.note_landed(wid);
        if let Some(img) = self.thumbs.cached(wid) {
            self.put_thumbnail(wid, img);
        }
    }

    fn put_thumbnail(&self, wid: u32, img: Retained<NSImage>) {
        let Some(idx) = self.wins.borrow().iter().position(|w| w.wid == wid) else { return };
        // The bitmap behind it (the cache already holds this capture, or a newer one).
        let (img, cg) = match self.thumbs.cached_pair(wid) {
            Some((ns, cg)) => (ns, Some(cg)),
            None => (img, None),
        };
        if let Some(tiles) = self.pending_tiles.borrow_mut().as_mut() {
            if let Some(t) = tiles.get_mut(idx) {
                t.thumbnail = Some(img);
                t.thumb_cg = cg;
            }
            return;
        }
        self.switcher.set_thumbnail(idx, img, cg);
    }

    /// The tile of window `w` (app group `group`) with what is cached for it right now: icon,
    /// thumbnail (`placeholder`: a grey one when there is none, for the launch warm-up).
    pub(crate) fn make_tile(&self, w: &WinInfo, group: usize, placeholder: bool) -> Tile {
        let (thumbnail, thumb_cg) = match self.thumbs.cached_pair(w.wid) {
            Some((ns, cg)) => (Some(ns), Some(cg)),
            None if placeholder => (thumbs::placeholder_image(THUMB_MAX_W, THUMB_MAX_H * 0.6), None),
            None => (None, None),
        };
        let (_, _, bw, bh) = w.bounds;
        Tile {
            app_name: w.app_name.clone(),
            title: w.title.clone(),
            icon: self.icons.get(w.pid),
            icon_cg: self.icons.get_cg(w.pid),
            icon_reps: self.icons.get_cg_all(w.pid),
            thumbnail,
            thumb_cg,
            aspect: if bh > 0.0 { bw / bh } else { 1.6 },
            minimized: w.minimized,
            closed: false,
            group,
        }
    }

    /// Icons finished loading off the main thread: fill in the tiles that had none.
    pub(crate) fn on_icons_ready(&self) {
        if !self.active.get() {
            return;
        }
        let missing: Vec<usize> = self.icon_missing.borrow().iter().copied().collect();
        for idx in missing {
            let Some(pid) = self.wins.borrow().get(idx).map(|w| w.pid) else { continue };
            let Some(icon) = self.icons.get(pid) else { continue };
            let icon_cg = self.icons.get_cg(pid);
            let icon_reps = self.icons.get_cg_all(pid);
            self.icon_missing.borrow_mut().remove(&idx);
            if let Some(tiles) = self.pending_tiles.borrow_mut().as_mut() {
                if let Some(t) = tiles.get_mut(idx) {
                    t.icon = Some(icon);
                    t.icon_cg = icon_cg;
                    t.icon_reps = icon_reps;
                }
                continue;
            }
            self.switcher.set_icon(idx, icon, icon_cg, icon_reps);
        }
    }

    fn select(&self, idx: usize) {
        self.selected.set(idx);
        if self.switcher.is_visible() {
            self.switcher.set_selected(idx);
        }
    }

    pub(crate) fn step(&self, delta: isize) {
        let n = self.wins.borrow().len();
        if n == 0 {
            return;
        }
        // Repeated Tab presses reveal the panel right away.
        self.show_now();
        let next = step_index(self.selected.get(), delta, n, |i| self.closed.borrow().contains(&i));
        self.select(next);
    }

    fn vertical(&self, down: bool) {
        self.show_now();
        if self.switcher.is_visible() {
            let idx = if down { self.switcher.index_below() } else { self.switcher.index_above() };
            self.select(idx);
        }
    }

    pub(crate) fn end_session(&self) {
        self.active.set(false);
        self.schedule_timers();
        let ended = self.generation.get();
        self.generation.set(ended + 1);
        // Captures the session queued but did not start are dropped (in-flight ones finish).
        self.thumbs.cancel_generation(ended);
        self.pending_tiles.borrow_mut().take();
        self.icon_missing.borrow_mut().clear();
        self.closed.borrow_mut().clear();
        // A panel still in its launch warm-up (transparent) is ordered out by `end_warm_up`.
        if self.switcher.is_visible() {
            let t = Instant::now();
            self.switcher.hide();
            // Captures that landed while it was up (each made off the main thread, by
            // ScreenCaptureKit from the window server: a busy or stopped app is captured too).
            let landed: Vec<String> =
                self.session_landed.borrow_mut().drain(..).map(|(w, ms)| format!("{w}@{ms:.0}")).collect();
            let c = self.thumbs.stats();
            let (layer_sets, holding) = self.switcher.tree_stats();
            let (rendered, cached, cached_kb, pending) = self.switcher.label_stats();
            log(&format!(
                "panel hidden (hide {:.1} ms, slowest draw {:.1} ms) tile_layers={layer_sets} holding_images={holding} \
                 labels: rendered={rendered} cached={cached} ({cached_kb} KB) pending={pending} thumbs_landed=[{}] captures: \
                 started={} ok={} failed={} reclaimed={} in_flight={} queued={} peak_in_flight={} on_main_thread={}",
                ms_since(t),
                self.switcher.take_max_draw_ms(),
                landed.join(","),
                c.started,
                c.ok,
                c.failed,
                c.reclaimed,
                c.in_flight,
                c.queued,
                c.peak_in_flight,
                c.on_main
            ));
            // Keep mode: once the switch is under way, bring the transparent panel to the front of
            // its level again (a window of that level ordered in since would cover the next show).
            after_on_main(Duration::from_millis(50), || {
                if let Some(st) = state()
                    && !st.active.get()
                    && let Some(ms) = st.switcher.refront_if_kept()
                {
                    log(&format!("panel re-fronted (kept ordered in) in {ms:.2} ms"));
                }
            });
        }
    }

    /// `tap_ms`: how long the Commit waited between the event tap and this call (main-thread
    /// latency), for the log; `None` for a mouse click.
    pub(crate) fn commit(&self, tap_ms: Option<f64>) {
        if !self.active.get() {
            return;
        }
        let idx = self.selected.get();
        if self.closed.borrow().contains(&idx) {
            // Its window is gone: switching to it would fail and record a dead window as the
            // current one. Close the switcher without switching.
            let wid = self.wins.borrow().get(idx).map(|w| w.wid);
            log(&format!("commit: the selected window was closed (wid={wid:?}); nothing to switch to"));
            self.end_session();
            return;
        }
        let w = self.wins.borrow().get(idx).cloned();
        if let Some(w) = &w {
            // The switch goes first: nothing below is needed for it, and hiding the panel is a
            // synchronous WindowServer request. Focusing talks to WindowServer and then to the
            // target app over AX (which can block for the AX timeout), so the Focuser does it on
            // its own threads; a newer commit replaces an older one that has not landed yet.
            self.focuser.focus(w.clone());
            if let Some(m) = self.model() {
                m.note_focused(w.wid);
            }
        }
        self.end_session();
        if let Some(w) = w {
            let tap = tap_ms.map(|ms| format!(" tap_to_main_ms={ms:.1}")).unwrap_or_default();
            log(&format!("commit: wid={} app={} title={:?}{tap}", w.wid, w.app_name, w.title));
        }
    }

    fn cancel(&self) {
        if self.active.get() {
            log("cancel");
        }
        self.end_session();
    }

    /// A tap event, on the main thread. `session`: the tap session it belongs to; `tap_ms`: how
    /// long it waited between the tap and this call.
    pub(crate) fn on_hotkey(&self, ev: HotkeyEvent, session: u64, tap_ms: f64) {
        if matches!(ev, HotkeyEvent::Open { .. } | HotkeyEvent::OpenSameApp { .. }) {
            // The user is here: resume background work now, not at the next activity read.
            self.note_user_active();
        }
        match ev {
            HotkeyEvent::Open { reverse } | HotkeyEvent::OpenSameApp { reverse } => {
                self.tap_session.set(session);
                let same_app = matches!(ev, HotkeyEvent::OpenSameApp { .. });
                if !self.open(reverse, same_app, Some(tap_ms)) {
                    self.close_tap(session);
                }
            }
            HotkeyEvent::Next => self.step(1),
            HotkeyEvent::Prev => self.step(-1),
            HotkeyEvent::Down => self.vertical(true),
            HotkeyEvent::Up => self.vertical(false),
            HotkeyEvent::Commit => self.commit(Some(tap_ms)),
            HotkeyEvent::Cancel => self.cancel(),
        }
    }

    pub(crate) fn on_click(&self, idx: usize) {
        if !self.active.get() || self.closed.borrow().contains(&idx) {
            // A closed window's tile does nothing: the switcher stays up for another pick.
            return;
        }
        self.selected.set(idx);
        self.commit(None);
        // The tap only closes itself on Option release / Return / Esc.
        self.close_tap(self.tap_session.get());
    }

    pub(crate) fn on_hover(&self, idx: usize) {
        // A closed window's tile never takes the selection (committing it would switch nowhere).
        if self.active.get() && !self.closed.borrow().contains(&idx) {
            self.select(idx);
        }
    }

    /// Window `wid` was destroyed: if the open switcher shows it, fade its tile in place.
    fn mark_closed(&self, wid: u32) {
        if !self.active.get() {
            return;
        }
        let Some(idx) = self.wins.borrow().iter().position(|w| w.wid == wid) else { return };
        if !self.closed.borrow_mut().insert(idx) {
            return;
        }
        log(&format!("model: wid={wid} closed while the switcher is up (tile {idx})"));
        if let Some(tiles) = self.pending_tiles.borrow_mut().as_mut() {
            if let Some(t) = tiles.get_mut(idx) {
                t.closed = true;
            }
            return;
        }
        self.switcher.set_closed(idx);
    }

    fn on_model_event(&self, e: ModelEvent) {
        match e {
            ModelEvent::FocusLeft { wid } => {
                // Still on screen: the moment to get a real image before it is covered or
                // minimized.
                self.thumbs.capture_one(wid);
                log(&format!("model: focus left wid={wid} (capturing)"));
            }
            ModelEvent::Focused { wid } => {
                log(&format!("model: focused wid={wid}"));
                after_on_main(FOCUSED_CAPTURE_AFTER, move || {
                    if let Some(st) = state() {
                        st.thumbs.refresh_stale(&[wid], FOCUSED_CAPTURE_MAX_AGE, 1);
                    }
                });
            }
            ModelEvent::Minimized { wid } => log(&format!("model: minimized wid={wid}")),
            ModelEvent::Destroyed { wid } => {
                self.thumbs.forget(wid);
                self.mark_closed(wid);
            }
            ModelEvent::AppLaunched { pid } => self.icons.prefetch([pid]),
            ModelEvent::AppTerminated { pid } => self.icons.forget(pid),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn win(wid: u32, pid: i32) -> WinInfo {
        WinInfo {
            wid,
            pid,
            app_name: String::new(),
            bundle_id: None,
            title: String::new(),
            bounds: (0.0, 0.0, 100.0, 100.0),
            minimized: false,
            on_current_space: true,
            hidden_app: false,
            z_index: 0,
            ax: None,
        }
    }

    #[test]
    fn the_active_window_anchor_is_its_center() {
        assert_eq!(window_center((0.0, 0.0, 100.0, 50.0)), (50.0, 25.0));
        // A window on a display left of and above the primary one (negative CG coordinates).
        assert_eq!(window_center((-1920.0, -400.0, 800.0, 600.0)), (-1520.0, -100.0));
    }

    #[test]
    fn selection_rules() {
        // Next window in the switcher's order (current app's windows first), wrapping.
        assert_eq!(initial_selection(Some(0), 3, false), Some(1));
        assert_eq!(initial_selection(Some(2), 3, false), Some(0));
        assert_eq!(initial_selection(None, 3, false), Some(0));
        // Single window: stays on it.
        assert_eq!(initial_selection(Some(0), 1, false), Some(0));
        assert_eq!(initial_selection(Some(0), 1, true), Some(0));
        // Shift: the one before (the last one from the first).
        assert_eq!(initial_selection(Some(0), 3, true), Some(2));
        assert_eq!(initial_selection(Some(2), 3, true), Some(1));
        assert_eq!(initial_selection(None, 3, true), Some(2));
        assert_eq!(initial_selection(None, 0, false), None);
        assert_eq!(initial_selection(None, 0, true), None);
    }

    #[test]
    fn quick_tap_goes_through_the_current_apps_windows_before_the_next_app() {
        // Model order: app 2 (current 21, then 22), then app 1 (10, 11). MRU: 21, 10, 22, 11.
        let snap = Snapshot {
            windows: vec![win(21, 2), win(22, 2), win(10, 1), win(11, 1)],
            current: Some(0),
            mru: vec![0, 2, 1, 3],
            active_pid: Some(2),
        };
        let original = (snap.windows.as_ptr(), snap.mru.as_ptr());
        let (w, cur, mru) = session_windows(snap, false, Some(2));
        assert_eq!((w.as_ptr(), mru.as_ptr()), original);
        assert_eq!(mru, [0, 2, 1, 3]);
        let sel = initial_selection(cur, w.len(), false).unwrap();
        assert_eq!(w[sel].wid, 22, "the app's other window, not the more recently used window of app 1");
        // From the app's last window the next step is the next app.
        assert_eq!(w[initial_selection(Some(1), w.len(), false).unwrap()].wid, 10);
    }

    /// A snapshot ordered the way the model orders it (`model::order_mru`); `used`: (wid, seq),
    /// higher = more recent.
    fn ordered(wins: Vec<WinInfo>, current: Option<u32>, used: &[(u32, u64)], active_pid: Option<i32>) -> Snapshot {
        let cur = current.map(|c| wins.iter().position(|w| w.wid == c).unwrap());
        let used: std::collections::HashMap<u32, u64> = used.iter().copied().collect();
        let (windows, current, mru) = model::order_mru(wins, cur, &used, &std::collections::HashMap::new());
        Snapshot { windows, current, mru, active_pid }
    }

    /// The window a quick tap (Shift: `reverse`) switches to, over all windows or only the active
    /// app's (⌥`).
    fn quick_tap(snap: Snapshot, same_app: bool, reverse: bool) -> Option<u32> {
        let active = snap.active_pid;
        let (w, cur, _) = session_windows(snap, same_app, active);
        initial_selection(cur, w.len(), reverse).map(|i| w[i].wid)
    }

    #[test]
    fn stepping_skips_closed_tiles_and_wraps() {
        let closed = |set: &'static [usize]| move |i: usize| set.contains(&i);
        assert_eq!(step_index(0, 1, 4, closed(&[])), 1);
        assert_eq!(step_index(0, 1, 4, closed(&[1, 2])), 3);
        assert_eq!(step_index(3, 1, 4, closed(&[0])), 1, "wraps past a closed first tile");
        assert_eq!(step_index(1, -1, 4, closed(&[0, 3])), 2, "Shift+Tab wraps backwards");
        assert_eq!(step_index(2, 1, 4, closed(&[0, 1, 3])), 2, "nothing else open: stays");
        assert_eq!(step_index(2, 1, 4, closed(&[0, 1, 2, 3])), 2, "everything closed: stays");
        assert_eq!(step_index(0, 1, 1, closed(&[])), 0);
        assert_eq!(step_index(0, 1, 0, closed(&[])), 0);
    }

    fn minimized(mut w: WinInfo) -> WinInfo {
        w.minimized = true;
        w
    }

    #[test]
    fn quick_tap_prefers_the_current_apps_windows_over_more_recent_apps() {
        // A1 current; B1 (another app) used after A2.
        let wins = || vec![win(1, 10), win(2, 10), win(5, 20)];
        let used = [(5, 9), (2, 8)];
        assert_eq!(quick_tap(ordered(wins(), Some(1), &used, Some(10)), false, false), Some(2));
        // From A2 the toggle goes back to A1 (A1 is now the app's most recent other window).
        assert_eq!(quick_tap(ordered(wins(), Some(2), &[(5, 8), (1, 9)], Some(10)), false, false), Some(1));
        // An app with one window: the next app's most recent window.
        assert_eq!(quick_tap(ordered(wins(), Some(5), &[(1, 9), (2, 8)], Some(20)), false, false), Some(1));
        // The order: all of A's windows, then B: stepping on from A's last window reaches B.
        let s = ordered(wins(), Some(1), &used, Some(10));
        assert_eq!(s.windows.iter().map(|w| w.wid).collect::<Vec<_>>(), vec![1, 2, 5]);
        assert_eq!(initial_selection(Some(1), 3, false).map(|i| s.windows[i].wid), Some(5));
        // Shift: the last window of the list (the least recently used app's last window).
        assert_eq!(
            quick_tap(
                ordered(
                    vec![win(1, 10), win(2, 10), win(5, 20), win(6, 20)],
                    Some(1),
                    &[(5, 9), (2, 8), (6, 7)],
                    Some(10)
                ),
                false,
                true
            ),
            Some(6)
        );
    }

    #[test]
    fn quick_tap_reaches_the_apps_minimized_windows_after_its_open_ones() {
        // A1 current, A2 minimized (used most recently), A3 open, B1 another app.
        let used = [(2, 9), (5, 8), (3, 7)];
        let s = ordered(vec![win(1, 10), minimized(win(2, 10)), win(3, 10), win(5, 20)], Some(1), &used, Some(10));
        assert_eq!(s.windows.iter().map(|w| w.wid).collect::<Vec<_>>(), vec![1, 3, 2, 5]);
        assert_eq!(quick_tap(s, false, false), Some(3), "the app's open window first");
        // Only a minimized other window: it is still the app's next window, before the next app.
        let s = ordered(vec![win(1, 10), minimized(win(2, 10)), win(5, 20)], Some(1), &[(5, 9), (2, 8)], Some(10));
        assert_eq!(quick_tap(s, false, false), Some(2));
        // From a single-window app: the next app is the one whose open window was used most
        // recently (C1), not B, whose most recent window B1 is minimized and whose open B2 is old.
        let s = ordered(
            vec![win(1, 10), minimized(win(21, 20)), win(31, 30), win(22, 20)],
            Some(1),
            &[(21, 9), (31, 8), (22, 7)],
            Some(10),
        );
        assert_eq!(quick_tap(s, false, false), Some(31));
    }

    #[test]
    fn quick_tap_without_a_current_window_or_from_a_single_window_app() {
        // Desktop focus (no current window): the most recent window, its app's group first.
        let wins = || vec![win(1, 10), win(2, 10), win(5, 20)];
        let s = ordered(wins(), None, &[(5, 9), (1, 8), (2, 7)], Some(30));
        assert_eq!(s.windows.iter().map(|w| w.wid).collect::<Vec<_>>(), vec![5, 1, 2]);
        assert_eq!(quick_tap(s, false, false), Some(5));
        // ⌥` with the active app's focused window not listed: the app's most recent window.
        assert_eq!(quick_tap(ordered(wins(), None, &[(5, 9), (2, 8), (1, 7)], Some(10)), true, false), Some(2));
        // ⌥` from A1: the app's other window, never another app's.
        assert_eq!(quick_tap(ordered(wins(), Some(1), &[(5, 9), (2, 8)], Some(10)), true, false), Some(2));
        // ZTab's own Settings window (its app's only window) current: the next app's most recent
        // window.
        let own = std::process::id() as i32;
        let s = ordered(vec![win(99, own), win(1, 10), win(2, 10)], Some(99), &[(2, 9), (1, 8)], Some(own));
        assert_eq!(quick_tap(s, false, false), Some(2));
    }

    #[test]
    fn same_app_filter_reindexes() {
        let snap = Snapshot {
            windows: vec![win(10, 1), win(11, 1), win(20, 2), win(21, 2), win(22, 2)],
            current: Some(3),
            mru: vec![3, 0, 4, 1, 2],
            active_pid: Some(2),
        };
        let (w, cur, mru) = session_windows(snap, true, Some(2));
        assert_eq!(w.iter().map(|w| w.wid).collect::<Vec<_>>(), vec![20, 21, 22]);
        assert_eq!(cur, Some(1));
        assert_eq!(mru, vec![1, 2, 0]);
        assert_eq!(initial_selection(cur, w.len(), false), Some(2));
        // Filter that drops the current window.
        let snap =
            Snapshot { windows: vec![win(10, 1), win(20, 2)], current: Some(0), mru: vec![0, 1], active_pid: Some(2) };
        let (w, cur, mru) = session_windows(snap, true, Some(2));
        assert_eq!((w.len(), cur, mru), (1, None, vec![0]));
    }

    mod selection_props {
        use super::*;
        use proptest::prelude::*;

        /// Windows of up to four apps, some minimized, with the current one (if any) and a use
        /// order over some of them, run through the model's ordering.
        fn snapshots() -> impl Strategy<Value = (Snapshot, Option<i32>)> {
            prop::collection::vec((1i32..5, any::<bool>(), prop::option::of(0u64..50)), 0..12)
                .prop_flat_map(|spec| {
                    let n = spec.len();
                    (Just(spec), prop::option::of(0..n.max(1)), 1i32..5)
                })
                .prop_map(|(spec, current, other_pid)| {
                    let current = current.filter(|&c| c < spec.len());
                    let wins: Vec<WinInfo> = spec
                        .iter()
                        .enumerate()
                        .map(|(i, &(pid, min, _))| {
                            let mut w = win(i as u32 + 1, pid);
                            w.minimized = min;
                            w.z_index = i;
                            w
                        })
                        .collect();
                    let used: Vec<(u32, u64)> =
                        spec.iter().enumerate().filter_map(|(i, &(_, _, u))| u.map(|u| (i as u32 + 1, u))).collect();
                    // The active app: the current window's, else some app (maybe with no window).
                    let active = current.map(|c| spec[c].0).or(Some(other_pid));
                    let snap = ordered(wins, current.map(|c| c as u32 + 1), &used, active);
                    (snap, current.map(|c| spec[c].0))
                })
        }

        proptest! {
            #[test]
            fn initial_selection_is_a_valid_other_window(c in prop::option::of(0usize..30), n in 0usize..30, rev in any::<bool>()) {
                let c = c.filter(|&c| c < n);
                match initial_selection(c, n, rev) {
                    None => prop_assert_eq!(n, 0),
                    Some(s) => {
                        prop_assert!(s < n);
                        if let Some(c) = c {
                            prop_assert!(n == 1 || s != c, "a quick tap with other windows switches");
                            // Shift from the window a tap selects comes back to the current one.
                            prop_assert_eq!(initial_selection(Some(s), n, !rev), Some(c));
                        }
                    }
                }
            }

            /// Tab / Shift+Tab land on the nearest open tile in their direction (or stay), and
            /// one step each way comes back to an open start.
            #[test]
            fn stepping_lands_on_the_nearest_open_tile(
                n in 1usize..24, cur in 0usize..24, mask in any::<u32>(), delta in prop_oneof![Just(-1isize), Just(1)],
            ) {
                let cur = cur % n;
                let closed = |i: usize| mask & (1 << i) != 0;
                let j = step_index(cur, delta, n, closed);
                prop_assert!(j < n);
                let between = |from: usize, to: usize, d: isize| {
                    let mut v = vec![];
                    let mut i = from;
                    loop {
                        i = (i as isize + d).rem_euclid(n as isize) as usize;
                        if i == to { break v; }
                        v.push(i);
                    }
                };
                if j == cur {
                    prop_assert!((0..n).filter(|&i| i != cur).all(closed), "stays only when every other tile is closed");
                } else {
                    prop_assert!(!closed(j));
                    prop_assert!(between(cur, j, delta).into_iter().all(closed), "skipped an open tile");
                }
                if !closed(cur) {
                    prop_assert_eq!(step_index(j, -delta, n, closed), cur);
                }
            }

            /// Through the model's order: a quick tap from a window of an app with other windows
            /// stays in that app; Shift leaves it when another app has windows; ⌥` never leaves
            /// the active app; no window is lost or listed twice.
            #[test]
            fn quick_tap_over_the_model_order((snap, cur_pid) in snapshots(), rev in any::<bool>()) {
                let n = snap.windows.len();
                let mut wids: Vec<u32> = snap.windows.iter().map(|w| w.wid).collect();
                wids.sort_unstable();
                prop_assert_eq!(wids, (1..=n as u32).collect::<Vec<_>>());
                let pid_of = |wid: u32, s: &Snapshot| s.windows.iter().find(|w| w.wid == wid).map(|w| w.pid);
                let current_wid = snap.current.map(|c| snap.windows[c].wid);
                let app_windows = cur_pid.map_or(0, |p| snap.windows.iter().filter(|w| w.pid == p).count());
                let other_apps = cur_pid.is_some_and(|p| snap.windows.iter().any(|w| w.pid != p));
                let active = snap.active_pid;

                let picked = quick_tap(snap.clone(), false, rev);
                prop_assert_eq!(picked.is_none(), n == 0);
                if let (Some(p), Some(cw)) = (picked, current_wid) {
                    prop_assert!(n == 1 || p != cw);
                    if !rev && app_windows > 1 {
                        prop_assert_eq!(pid_of(p, &snap), cur_pid, "left the app before its other windows");
                    }
                    if rev && other_apps {
                        prop_assert!(pid_of(p, &snap) != cur_pid, "Shift stayed in the app");
                    }
                }
                if let Some(p) = quick_tap(snap.clone(), true, rev) {
                    prop_assert_eq!(pid_of(p, &snap), active);
                }
            }
        }
    }
}
