//! Deterministic CPU-only replay. No app, AX, event tap, window server or screen capture.
//! cargo run --release --example switcher_cpu
use std::collections::HashMap;
use std::hint::black_box;
use std::time::Instant;
use ztab::{
    model::order_mru,
    ui::{compute_layout, panel_limits},
    windows::WinInfo,
};

fn usage() -> (i64, i64) {
    // SAFETY: getrusage initializes the struct on success. Darwin reports peak RSS in bytes.
    unsafe {
        let mut u = std::mem::MaybeUninit::uninit();
        assert_eq!(libc::getrusage(libc::RUSAGE_SELF, u.as_mut_ptr()), 0);
        let u = u.assume_init();
        let us = |t: libc::timeval| t.tv_sec * 1_000_000 + i64::from(t.tv_usec);
        (us(u.ru_utime) + us(u.ru_stime), u.ru_maxrss)
    }
}

fn measure<T>(n: usize, name: &str, count: usize, mut f: impl FnMut(usize) -> T) {
    for i in 0..100 {
        black_box(f(i));
    }
    let mut ns = Vec::with_capacity(count);
    let (before, _) = usage();
    let start = Instant::now();
    for i in 0..count {
        let t = Instant::now();
        black_box(f(i));
        ns.push(t.elapsed().as_nanos());
    }
    let elapsed = start.elapsed().as_secs_f64();
    let (after, rss) = usage();
    ns.sort_unstable();
    let cpu = (after - before) as f64;
    println!(
        "{n},{name},{count},{},{},{:.3},{:.2},{rss}",
        ns[count / 2],
        ns[count * 95 / 100],
        cpu / count as f64,
        cpu / elapsed / 10000.
    );
}

fn main() {
    println!("windows,phase,count,p50_ns,p95_ns,cpu_us_per_op,cpu_pct,peak_rss_bytes");
    for n in [12usize, 48, 160] {
        let wins: Vec<_> = (0..n)
            .map(|i| WinInfo {
                wid: i as u32 + 1,
                pid: (i % (n / 4)) as i32 + 1,
                app_name: format!("App {}", i % (n / 4)),
                title: format!("Document {i}"),
                bundle_id: None,
                bounds: (0., 0., 800. + (i % 7) as f64 * 130., 800.),
                minimized: i % 7 == 3,
                on_current_space: true,
                hidden_app: false,
                z_index: i,
                ax: None,
            })
            .collect();
        let used: HashMap<_, _> = wins.iter().map(|w| (w.wid, u64::from(w.wid * 37 % 173))).collect();
        let minimized = HashMap::new();
        let order = || order_mru(wins.clone(), Some(0), &used, &minimized);
        let items: Vec<_> = order().0.iter().map(|w| (w.bounds.2 / w.bounds.3, w.pid as usize)).collect();
        let (w, h) = panel_limits(1440., 900.);
        let layout = || compute_layout(black_box(&items), w, h);
        let full = layout();
        let reps = 960_000 / n;
        measure(n, "order_with_clone", reps, |_| order());
        measure(n, "layout", reps, |_| layout());
        measure(n, "viewport", reps, |i| full.scrolled(i % (full.max_first_row() + 1)));
    }
}
