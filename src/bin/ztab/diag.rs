//! Verification aids run from the command line: window and model dumps, snapshots, the label check
//! and the panel bench.

use super::*;

/// `ztab --dump-windows <file>`: write the one-shot window list (verification aid; blocking).
pub(crate) fn dump_windows(path: &str) {
    let list = windows::list_windows();
    let mut out = format!(
        "ax_trusted={} screen_recording={} count={}\n",
        windows::ax_trusted(),
        windows::screen_recording_granted(),
        list.len()
    );
    for w in &list {
        out += &format!(
            "wid={} pid={} app={:?} bundle={:?} title={:?} z={} min={} space={} hidden={} bounds={:?}\n",
            w.wid,
            w.pid,
            w.app_name,
            w.bundle_id,
            w.title,
            w.z_index,
            w.minimized,
            w.on_current_space,
            w.hidden_app,
            w.bounds
        );
    }
    let _ = std::fs::write(path, out);
}

/// Run `f` on the main queue once the model is ready (or after `timeout`).
pub(crate) fn when_model_ready(started: Instant, timeout: Duration, f: fn(&Rc<State>, bool)) {
    let Some(st) = state() else { return };
    let ready = st.model().is_some_and(|m| m.ready());
    if ready || started.elapsed() > timeout {
        f(&st, ready);
        return;
    }
    after_on_main(Duration::from_millis(25), move || when_model_ready(started, timeout, f));
}

pub(crate) static DIAG_PATH: OnceLock<String> = OnceLock::new();

/// `ztab --dump-model <file>`: start the window model, wait until it is ready, write its
/// snapshot (verification aid).
pub(crate) fn dump_model(st: &Rc<State>, ready: bool) {
    let m = st.model().expect("model started");
    let s = m.snapshot();
    let mut out = format!(
        "ready={ready} ax_trusted={} count={} current={:?} active_pid={:?}\nmru={:?}\nstats: {}\n",
        windows::ax_trusted(),
        s.windows.len(),
        s.current,
        s.active_pid,
        s.mru,
        m.stats()
    );
    for (i, w) in s.windows.iter().enumerate() {
        out += &format!(
            "[{i}] wid={} pid={} app={:?} title={:?} z={} min={} space={} hidden={} ax={} bounds={:?}\n",
            w.wid,
            w.pid,
            w.app_name,
            w.title,
            w.z_index,
            w.minimized,
            w.on_current_space,
            w.hidden_app,
            w.has_ax(),
            w.bounds
        );
    }
    let _ = std::fs::write(DIAG_PATH.get().map(String::as_str).unwrap_or("/dev/stdout"), out);
    exit_now(0);
}

/// `ztab --snapshot <png>`: open the switcher with the real windows, wait for thumbnails,
/// render it to a PNG, exit (verification aid).
pub(crate) fn snapshot_png(st: &Rc<State>, _ready: bool) {
    let path = DIAG_PATH.get().cloned().unwrap_or_else(|| "ztab-snapshot.png".into());
    if !st.open(false, false, None) {
        let _ = std::fs::write(&path, b"");
        exit_now(2);
    }
    st.show_now();
    after_on_main(Duration::from_millis(1500), move || {
        let st = state().unwrap();
        let ok = st.switcher.snapshot_png(&path);
        log(&format!("snapshot {path}: {ok}"));
        exit_now(if ok { 0 } else { 1 });
    });
}

/// One measured show of `--panel-bench`.
struct BenchShow {
    variant: usize,
    screen: usize,
    first_on_screen: bool,
    gap_before_ms: u64,
    show_ms: f64,
    busy_ms: Option<f64>,
    longest_ms: Option<f64>,
}

/// How the real switcher panel is shown (see `make_state`).
pub(crate) const PANEL_MODE: BenchVariant =
    BenchVariant { layers: true, keep: true, per_display: false, rgba8: true, nofill: false };

/// A way of showing the panel that `--panel-bench` compares.
#[derive(Clone, Copy, Debug)]
pub(crate) struct BenchVariant {
    pub(crate) layers: bool,
    pub(crate) keep: bool,
    per_display: bool,
    pub(crate) rgba8: bool,
    nofill: bool,
}

impl BenchVariant {
    pub(crate) fn parse(s: &str) -> Option<BenchVariant> {
        let mut v = BenchVariant { layers: false, keep: false, per_display: false, rgba8: false, nofill: false };
        for part in s.split('+') {
            match part {
                "v0" | "draw" => {}
                "tree" | "layers" => v.layers = true,
                "keep" => v.keep = true,
                "perdisplay" => v.per_display = true,
                "rgba8" => v.rgba8 = true,
                "nofill" => v.nofill = true,
                _ => return None,
            }
        }
        Some(v)
    }
    pub(crate) fn name(&self) -> String {
        let mut parts = vec![if self.layers { "tree" } else { "draw" }];
        for (on, n) in
            [(self.keep, "keep"), (self.per_display, "perdisplay"), (self.rgba8, "rgba8"), (self.nofill, "nofill")]
        {
            if on {
                parts.push(n);
            }
        }
        parts.join("+")
    }
}

/// `ztab --label-check <out>`: diagnostics (posts no input; the panel stays transparent, as in
/// the launch warm-up). Renders two tile labels with this process in the light appearance, then
/// switches this process (only) to the dark one and renders them again, and writes the text
/// colour of each pass: tile labels must follow the panel's appearance (light text when dark).
pub(crate) fn label_check(phase: u32, mut lines: Vec<String>) {
    let Some(st) = state() else { return };
    let app = NSApplication::sharedApplication(st.mtm);
    let name = |dark: bool| {
        // SAFETY: AppKit-provided appearance name statics.
        unsafe { if dark { objc2_app_kit::NSAppearanceNameDarkAqua } else { objc2_app_kit::NSAppearanceNameAqua } }
    };
    let own = std::process::id() as i32;
    let reps = st.icons.get_cg_all(own);
    let tiles = || -> Vec<Tile> {
        (0..2)
            .map(|i| Tile {
                app_name: "Check".into(),
                title: format!("Label colour check {i} WWWW, a long title that must be truncated at the end"),
                aspect: 1.6,
                icon_cg: reps.first().cloned(),
                icon_reps: reps.clone(),
                ..Default::default()
            })
            .collect()
    };
    let next = move |phase: u32, lines: Vec<String>, ms: u64| {
        let lines = Mutex::new(lines);
        after_on_main(Duration::from_millis(ms), move || label_check(phase, lines.into_inner().unwrap_or_default()));
    };
    match phase {
        // This process's icon first (for the label's small icon), at most 1 s.
        p @ 50..=70 => {
            if st.icons.get_cg_all(own).is_empty() && p < 70 {
                next(p + 1, lines, 50);
            } else {
                next(0, lines, 0);
            }
        }
        // Light, then dark: set the app's appearance and show (transparently) once it applied.
        0 | 2 => {
            let dark = phase == 2;
            st.switcher.end_warm_up();
            app.setAppearance(objc2_app_kit::NSAppearance::appearanceNamed(name(dark)).as_deref());
            next(phase + 1, lines, 300);
        }
        1 | 3 => {
            st.switcher.warm_up(tiles());
            next(if phase == 1 { 100 } else { 200 }, lines, 0);
        }
        // Wait (up to 2 s) for the label to land, then read its text colour.
        p if p >= 100 => {
            let base = if p >= 200 { 3 } else { 1 };
            let tries = p % 100;
            let (img, dark_pal) = st.switcher.label_image(0);
            match img {
                None if tries < 40 => next(p + 1, lines, 50),
                _ => {
                    let lum = img.as_deref().and_then(text_luminance);
                    let path = DIAG_PATH.get().cloned().unwrap_or_default();
                    if let Some(i) = img.as_deref() {
                        ui::write_png(i, &format!("{path}.{}.png", if base == 1 { "light" } else { "dark" }));
                    }
                    let effective = app.effectiveAppearance().name().to_string();
                    lines.push(format!(
                        "pass={} app_appearance={effective} palette_dark={dark_pal} label_rendered={} text_luminance={}",
                        if base == 1 { "light" } else { "dark" },
                        img.is_some(),
                        lum.map(|l| format!("{l:.2}")).unwrap_or_else(|| "none".into())
                    ));
                    if base == 1 {
                        next(2, lines, 100);
                    } else {
                        st.switcher.end_warm_up();
                        let lum_of = |pass: &str| {
                            lines
                                .iter()
                                .find(|l| l.contains(&format!("pass={pass} ")))
                                .and_then(|l| l.rsplit("text_luminance=").next()?.parse::<f64>().ok())
                        };
                        let ok =
                            matches!((lum_of("light"), lum_of("dark")), (Some(a), Some(b)) if a < 0.35 && b > 0.65);
                        lines.push(format!("RESULT {}", if ok { "PASS" } else { "FAIL" }));
                        let path = DIAG_PATH.get().cloned().unwrap_or_else(|| "/dev/stdout".into());
                        let _ = std::fs::write(&path, lines.join("\n") + "\n");
                        exit_now(0);
                    }
                }
            }
        }
        _ => {}
    }
}

/// Mean brightness (0 dark – 1 light) of the most opaque pixels of `img`: its text.
fn text_luminance(img: &objc2_core_graphics::CGImage) -> Option<f64> {
    use objc2_core_foundation::{CGPoint, CGRect, CGSize};
    use objc2_core_graphics::{CGBitmapContextCreate, CGColorSpace, CGContext, CGImage, CGImageAlphaInfo};
    let (w, h) = (CGImage::width(Some(img)), CGImage::height(Some(img)));
    // SAFETY: CoreGraphics-provided constant.
    let cs = CGColorSpace::with_name(Some(unsafe { objc2_core_graphics::kCGColorSpaceSRGB }))?;
    let mut buf = vec![0u8; w * h * 4];
    let info = CGImageAlphaInfo::PremultipliedLast.0;
    // SAFETY: `buf` is w*h*4 bytes, rows of w*4 bytes, and outlives the context.
    let ctx = unsafe { CGBitmapContextCreate(buf.as_mut_ptr().cast(), w, h, 8, w * 4, Some(&cs), info)? };
    CGContext::draw_image(Some(&ctx), CGRect::new(CGPoint::new(0.0, 0.0), CGSize::new(w as f64, h as f64)), Some(img));
    drop(ctx);
    // The text only: right of the small icon (18 pt + 5 pt gap, at most 2x).
    let text_px: Vec<&[u8]> =
        buf.as_chunks::<4>().0.iter().enumerate().filter(|(i, _)| i % w >= 50).map(|(_, p)| &p[..]).collect();
    // The most opaque pixels are the text's cores (its colour may be translucent itself).
    let max_a = text_px.iter().map(|p| p[3]).max().unwrap_or(0);
    let (mut sum, mut n) = (0.0, 0usize);
    for px in text_px {
        let a = f64::from(px[3]);
        if max_a > 0 && a >= 0.8 * f64::from(max_a) {
            sum += (f64::from(px[0]) + f64::from(px[1]) + f64::from(px[2])) / 3.0 / a;
            n += 1;
        }
    }
    (n > 0).then(|| sum / n as f64)
}

struct Bench {
    out: String,
    screens: Vec<Retained<objc2_app_kit::NSScreen>>,
    variants: Vec<BenchVariant>,
    /// Per variant: one panel per screen (per-display variants) or one for all.
    panels: Vec<Vec<Rc<Switcher>>>,
    tiles: Vec<Tile>,
    /// (variant, screen, wait before the show in ms).
    plan: Vec<(usize, usize, u64)>,
    hold_ms: u64,
    shows: Vec<Rc<RefCell<BenchShow>>>,
    header: String,
}

/// `ztab --panel-bench <out> [--bench-variants v0,layers,keep,layers+keep,layers+keep+perdisplay]
/// [--bench-rounds n] [--bench-gap-ms ms] [--bench-hold-ms ms] [--bench-long-gap-s s]
/// [--bench-no-thumbs] [--bench-no-warmup] [--bench-snapshot png]`: diagnostics (runs beside a
/// running ZTab, posts no input). Compares ways of showing the switcher (`draw`: thumbnails drawn
/// in `drawRect:`; `layers`: thumbnail layers; `keep`: panel kept ordered in between sessions;
/// `perdisplay`: one panel per display), interleaved in one process so they see the same system
/// load: per round, per display, each variant shows the panel with every window (held `hold_ms`,
/// `gap_ms` between shows; then once more per variant after `long_gap_s`). Writes, per show, how
/// long ordering it in took and how long the main thread stayed busy afterwards (Core
/// Animation's commit and the first draw).
pub(crate) fn panel_bench(st: &Rc<State>, _ready: bool) {
    let args: Vec<String> = std::env::args().collect();
    let num = |name: &str, d: u64| arg_value(&args, name).and_then(|v| v.parse().ok()).unwrap_or(d);
    let (rounds, gap_ms, hold_ms, long_gap_s) = (
        num("--bench-rounds", 3),
        num("--bench-gap-ms", 700),
        num("--bench-hold-ms", 300),
        num("--bench-long-gap-s", 0),
    );
    let variants: Vec<BenchVariant> = arg_value(&args, "--bench-variants")
        .unwrap_or_else(|| "v0,layers,keep,layers+keep,layers+keep+perdisplay".into())
        .split(',')
        .filter_map(BenchVariant::parse)
        .collect();
    let no_thumbs = args.iter().any(|a| a == "--bench-no-thumbs");
    let no_warmup = args.iter().any(|a| a == "--bench-no-warmup");
    start_stall_detector(st, None, STALL_SUMMARY_S, STALL_THRESHOLD_MS);
    let Some(m) = st.model() else { exit_now(2) };
    // Capture every window now (the real app has thumbnails from focus changes and refreshes).
    let wids: Vec<u32> = m.snapshot().windows.iter().filter(|w| !w.minimized && !w.hidden_app).map(|w| w.wid).collect();
    if !no_thumbs {
        st.thumbs.capture(wids, THUMB_MAX_W, THUMB_MAX_H, 0, |_, _, _| {});
    }
    after_on_main(Duration::from_secs(5), move || {
        let st = state().unwrap();
        let snap = st.model().unwrap().snapshot();
        let mut group = 0usize;
        let mut tiles = Vec::new();
        for (i, w) in snap.windows.iter().enumerate() {
            if i > 0 && snap.windows[i - 1].pid != w.pid {
                group += 1;
            }
            let mut t = st.make_tile(w, group, false);
            if no_thumbs {
                (t.thumbnail, t.thumb_cg) = (None, None);
            }
            tiles.push(t);
        }
        let screens: Vec<Retained<objc2_app_kit::NSScreen>> = objc2_app_kit::NSScreen::screens(st.mtm).iter().collect();
        let panels: Vec<Vec<Rc<Switcher>>> = variants
            .iter()
            .map(|v| {
                (0..if v.per_display { screens.len() } else { 1 })
                    .map(|_| {
                        let p = Switcher::new(st.mtm, Box::new(|_| {}), Box::new(|_| {}));
                        p.set_layer_tree(v.layers);
                        p.set_keep_ordered_in(v.keep);
                        p.set_backing_8bit(v.rgba8);
                        p.set_skip_fills(v.nofill);
                        Rc::new(p)
                    })
                    .collect()
            })
            .collect();
        let mut plan: Vec<(usize, usize, u64)> = Vec::new();
        for r in 0..rounds as usize {
            for k in 0..screens.len() {
                for j in 0..variants.len() {
                    // Rotate the order each round so no variant always goes first.
                    plan.push(((j + r) % variants.len(), k, gap_ms));
                }
            }
        }
        if long_gap_s > 0 {
            for j in 0..variants.len() {
                plan.push((j, 0, if j == 0 { long_gap_s * 1000 } else { gap_ms }));
            }
        }
        let header = format!(
            "panel bench: {} tiles ({} with thumbnails), {} screens {:?}, variants {:?}, warmup={} rounds={rounds} gap_ms={gap_ms} \
             hold_ms={hold_ms} long_gap_s={long_gap_s} load={}",
            tiles.len(),
            tiles.iter().filter(|t| t.thumbnail.is_some()).count(),
            screens.len(),
            screens.iter().map(|s| (s.frame().origin.x, s.backingScaleFactor())).collect::<Vec<_>>(),
            variants.iter().map(BenchVariant::name).collect::<Vec<_>>(),
            !no_warmup,
            load_average()
        );
        log(&header);
        if !no_warmup {
            // Like the real launch: warm up once (on each display's own panel when per display).
            for (v, ps) in variants.iter().zip(panels.iter()) {
                if v.per_display {
                    for (p, s) in ps.iter().zip(screens.iter()) {
                        p.warm_up_on(tiles.clone(), Some(s));
                    }
                } else {
                    ps[0].warm_up(tiles.clone());
                }
            }
        }
        let bench = Rc::new(RefCell::new(Bench {
            out: DIAG_PATH.get().cloned().unwrap_or_else(|| "/dev/stdout".into()),
            screens,
            variants,
            panels,
            tiles,
            plan,
            hold_ms,
            shows: Vec::new(),
            header,
        }));
        let b2 = bench.clone();
        after_on_main_local(Duration::from_millis(300), move || {
            for ps in &b2.borrow().panels {
                for p in ps {
                    p.end_warm_up();
                }
            }
            bench_step(b2.clone(), 0);
        });
    });
}

/// The 1-minute load average (a busy machine makes every window-server request slower).
fn load_average() -> String {
    let mut l = [0f64; 3];
    // SAFETY: valid buffer of 3 doubles.
    let n = unsafe { libc::getloadavg(l.as_mut_ptr(), 3) };
    if n >= 1 { format!("{:.1}", l[0]) } else { "?".into() }
}

fn bench_step(bench: Rc<RefCell<Bench>>, i: usize) {
    let Some(&(variant, screen, wait)) = bench.borrow().plan.get(i) else {
        // Let the last show's measurement land, then (with `--bench-snapshot <png>`) capture the
        // panel as the window server shows it (one tile marked minimized), then write the results.
        let png = arg_value(&std::env::args().collect::<Vec<_>>(), "--bench-snapshot");
        after_on_main_local(Duration::from_millis(500), move || match png {
            Some(png) => bench_snapshot(bench, png),
            None => bench_finish(&bench),
        });
        return;
    };
    let b2 = bench.clone();
    after_on_main_local(Duration::from_millis(wait), move || {
        let (panel, scr, tiles, hold) = {
            let b = b2.borrow();
            let ps = &b.panels[variant];
            let panel = ps[if ps.len() > 1 { screen } else { 0 }].clone();
            (panel, b.screens[screen].clone(), b.tiles.clone(), b.hold_ms)
        };
        let first = !b2.borrow().shows.iter().any(|s| {
            let s = s.borrow();
            s.screen == screen && s.variant == variant
        });
        let t = Instant::now();
        panel.show_on(tiles, 0, Some(&scr));
        let show = Rc::new(RefCell::new(BenchShow {
            variant,
            screen,
            first_on_screen: first,
            gap_before_ms: wait,
            show_ms: ms_since(t),
            busy_ms: None,
            longest_ms: None,
        }));
        let s2 = show.clone();
        sysstate::when_main_idle(t, move |busy, longest| {
            let mut s = s2.borrow_mut();
            s.busy_ms = Some(busy);
            s.longest_ms = Some(longest);
        });
        b2.borrow_mut().shows.push(show);
        let b3 = b2.clone();
        after_on_main_local(Duration::from_millis(hold), move || {
            panel.hide();
            bench_step(b3, i + 1);
        });
    });
}

fn bench_snapshot(bench: Rc<RefCell<Bench>>, png: String) {
    let (panel, scr, mut tiles) = {
        let b = bench.borrow();
        (b.panels[0][0].clone(), b.screens[0].clone(), b.tiles.clone())
    };
    if let Some(t) = tiles.iter_mut().find(|t| t.thumbnail.is_some()) {
        t.minimized = true;
    }
    panel.show_on(tiles, 0, Some(&scr));
    after_on_main_local(Duration::from_millis(600), move || {
        let st = state().unwrap();
        let f = panel.panel().frame();
        let wid = panel.panel().windowNumber() as u32;
        // Blocking (up to 1.5 s): acceptable here, the measurements are done.
        let ok = st.thumbs.capture_sync(wid, f.size.width, f.size.height).is_some_and(|img| {
            // SAFETY: null proposed rect, no context or hints.
            let cg = unsafe { img.CGImageForProposedRect_context_hints(std::ptr::null_mut(), None, None) };
            cg.and_then(|cg| {
                let rep =
                    objc2_app_kit::NSBitmapImageRep::initWithCGImage(objc2_app_kit::NSBitmapImageRep::alloc(), &cg);
                // SAFETY: empty properties dictionary.
                unsafe {
                    rep.representationUsingType_properties(
                        objc2_app_kit::NSBitmapImageFileType::PNG,
                        &objc2_foundation::NSDictionary::new(),
                    )
                }
            })
            .is_some_and(|d| d.writeToFile_atomically(&NSString::from_str(&png), true))
        });
        log(&format!("panel bench snapshot {png}: {ok}"));
        panel.hide();
        bench_finish(&bench);
    });
}

fn bench_finish(bench: &Rc<RefCell<Bench>>) {
    let b = bench.borrow();
    let mut out = format!("{} load_at_end={}\n", b.header, load_average());
    let n = b.variants.len();
    let (mut first, mut repeat): (Vec<Vec<f64>>, Vec<Vec<f64>>) = (vec![Vec::new(); n], vec![Vec::new(); n]);
    for (i, s) in b.shows.iter().enumerate() {
        let s = s.borrow();
        let x = b.screens[s.screen].frame().origin.x;
        out += &format!(
            "show {i} {} screen={} (x={x}) first_on_screen={} gap_before_ms={} show_ms={:.2} busy_ms={} longest_unit_ms={}\n",
            b.variants[s.variant].name(),
            s.screen,
            s.first_on_screen,
            s.gap_before_ms,
            s.show_ms,
            s.busy_ms.map(|v| format!("{v:.1}")).unwrap_or("?".into()),
            s.longest_ms.map(|v| format!("{v:.1}")).unwrap_or("?".into())
        );
        if let Some(v) = s.busy_ms {
            if s.first_on_screen { first[s.variant].push(v) } else { repeat[s.variant].push(v) }
        }
    }
    let med = |v: &mut Vec<f64>| {
        v.sort_by(f64::total_cmp);
        if v.is_empty() {
            "n=0".to_string()
        } else {
            format!(
                "n={} median={:.1} p90={:.1} max={:.1}",
                v.len(),
                v[v.len() / 2],
                v[((v.len() - 1) as f64 * 0.9).round() as usize],
                v[v.len() - 1]
            )
        }
    };
    for j in 0..n {
        out += &format!(
            "variant {}: busy_ms first show on a screen: {}; repeat shows: {} [{}]\n",
            b.variants[j].name(),
            med(&mut first[j]),
            med(&mut repeat[j]),
            b.panels[j][0].layer_info()
        );
    }
    let _ = std::fs::write(&b.out, out);
    log("panel bench done");
    exit_now(0);
}

/// `after_on_main` for closures that are not `Send` (main thread only).
fn after_on_main_local(delay: Duration, f: impl FnOnce() + 'static) {
    let cell = std::cell::RefCell::new(Some(f));
    let block = RcBlock::new(move |_t: NonNull<NSTimer>| {
        if let Some(f) = cell.borrow_mut().take() {
            f();
        }
    });
    // SAFETY: the block lives as long as the timer retains it; one-shot timer on the main run loop.
    let _ = unsafe { NSTimer::scheduledTimerWithTimeInterval_repeats_block(delay.as_secs_f64(), false, &block) };
}
