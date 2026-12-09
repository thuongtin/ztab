//! Logging: a logger thread writes the log; callers only stamp the time and queue the line.

use super::*;

/// When the log reaches this size it is moved to `ztab.log.1` (replacing the previous one).
const LOG_MAX_BYTES: u64 = 1024 * 1024;

enum LogMsg {
    Line(f64, String),
    Flush(mpsc::SyncSender<()>),
}

pub(crate) fn log_path() -> String {
    std::env::var("HOME").unwrap_or_default() + "/Library/Logs/ztab.log"
}

pub(crate) fn now_secs() -> f64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0)
}

fn write_log_line(ts: f64, msg: &str) {
    let path = log_path();
    if std::fs::metadata(&path).map(|m| m.len() >= LOG_MAX_BYTES).unwrap_or(false) {
        let _ = std::fs::rename(&path, format!("{path}.1"));
    }
    // One write(2) per line on an O_APPEND file: a second ZTab process (a reopen request, a
    // takeover) logs at the same time, and `writeln!` on an unbuffered File issues one write
    // per formatted piece, which interleaved the two processes' lines.
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
        let line = format!("[{ts:.3}] {msg}\n");
        let _ = f.write_all(line.as_bytes());
    }
}

fn logger() -> &'static mpsc::Sender<LogMsg> {
    static TX: OnceLock<mpsc::Sender<LogMsg>> = OnceLock::new();
    TX.get_or_init(|| {
        let (tx, rx) = mpsc::channel::<LogMsg>();
        let spawned = std::thread::Builder::new().name("ztab-log".into()).spawn(move || {
            while let Ok(m) = rx.recv() {
                match m {
                    LogMsg::Line(ts, s) => write_log_line(ts, &s),
                    LogMsg::Flush(done) => {
                        let _ = done.send(());
                    }
                }
            }
        });
        if spawned.is_err() {
            write_log_line(now_secs(), "logger thread failed to start; logging synchronously");
        }
        tx
    })
}

/// Queue one log line (any thread). The timestamp is taken here, at the call.
pub(crate) fn log(msg: &str) {
    let ts = now_secs();
    if logger().send(LogMsg::Line(ts, msg.to_string())).is_err() {
        write_log_line(ts, msg);
    }
    if std::env::var_os("ZTAB_STDERR").is_some() {
        eprintln!("{msg}");
    }
}

/// Wait (at most `timeout`) until every queued line is written. Call before exiting.
pub(crate) fn log_flush(timeout: Duration) {
    let (tx, rx) = mpsc::sync_channel(1);
    if logger().send(LogMsg::Flush(tx)).is_ok() {
        let _ = rx.recv_timeout(timeout);
    }
}

pub(crate) fn ms_since(t: Instant) -> f64 {
    t.elapsed().as_secs_f64() * 1000.0
}

/// When this process started (unix seconds, from the kernel), for the launch timeline.
fn process_start_secs() -> Option<f64> {
    static START: OnceLock<Option<f64>> = OnceLock::new();
    *START.get_or_init(|| {
        // SAFETY: proc_bsdinfo is plain old data; proc_pidinfo fills at most `size` bytes of it.
        let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
        let size = std::mem::size_of::<libc::proc_bsdinfo>() as i32;
        let n = unsafe {
            libc::proc_pidinfo(std::process::id() as i32, libc::PROC_PIDTBSDINFO, 0, (&raw mut info).cast(), size)
        };
        (n == size).then(|| info.pbi_start_tvsec as f64 + info.pbi_start_tvusec as f64 / 1e6)
    })
}

/// Milliseconds since this process started ("?" when unknown), for launch log lines.
pub(crate) fn since_launch(at_unix: f64) -> String {
    process_start_secs().map(|s| format!("{:.0}", (at_unix - s) * 1000.0)).unwrap_or_else(|| "?".into())
}

/// Unix time of an `Instant` taken earlier (for the launch timeline).
pub(crate) fn unix_of(t: Instant) -> f64 {
    now_secs() - t.elapsed().as_secs_f64()
}

pub(crate) fn after_on_main(delay: Duration, f: impl FnOnce() + Send + 'static) {
    let when = DispatchTime::try_from(delay).unwrap_or(DispatchTime::NOW);
    let _ = DispatchQueue::main().after(when, f);
}

/// Main thread: run `f` on the main thread after `delay`, on time. `after_on_main` goes through
/// GCD, which lets a timer fire up to a tenth of its delay late to coalesce wake-ups (3–7 ms for
/// the 120 ms show delay); this is a main run-loop timer with no tolerance, in the common modes
/// (like the main queue).
pub(crate) fn after_on_main_exact(delay: Duration, f: impl FnOnce() + 'static) {
    let cell = RefCell::new(Some(f));
    let block = RcBlock::new(move |_t: *mut CFRunLoopTimer| {
        if let Some(f) = cell.borrow_mut().take() {
            f();
        }
    });
    let Some(rl) = CFRunLoop::main() else { return };
    // SAFETY: default allocator, a valid block (the timer copies it), a one-shot timer.
    let timer = unsafe {
        CFRunLoopTimer::with_handler(None, CFAbsoluteTimeGetCurrent() + delay.as_secs_f64(), 0.0, 0, 0, Some(&block))
    };
    let Some(timer) = timer else { return };
    // SAFETY: zero tolerance is valid; kCFRunLoopCommonModes is a valid static.
    unsafe {
        timer.set_tolerance(0.0);
        rl.add_timer(Some(&timer), kCFRunLoopCommonModes);
    }
}
