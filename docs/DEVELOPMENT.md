# Development notes (fork)

## Checks

Every pull request runs `.github/workflows/ci.yml` on a macOS runner:

```sh
cargo fmt --all --check
cargo clippy --all-targets -- -D warnings
cargo test --all-targets
```

Run the same three commands locally before pushing. `rustfmt.toml` sets `max_width = 120`, close
to the line length the original code was written with.

## Never run the real app on a working Mac for testing

ZTab installs a HID-level keyboard event tap that swallows Option+Tab and every key pressed while
the switcher is open. Run GUI and end-to-end tests (`e2e*`, `bench_*`, `spike_*` binaries) in a
disposable macOS VM, not on the machine you are typing on.

## Performance

For a CPU-only comparison on a working Mac, run
`cargo run --locked --release --example switcher_cpu`. This example uses synthetic windows,
without starting ZTab, installing a tap or posting input. It measures MRU ordering (including
cloning the fixture), layout and viewport projection separately for 12, 48 and 160 windows.
Compare the same example on both revisions with separate target directories. Alternate builds
and compare medians across runs. The loop saturates one core: compare CPU time per operation,
not utilization. Peak RSS is cumulative for the process, including the timing samples. These
numbers do not include AppKit, thumbnail capture, idle background work or key-to-panel latency.

Measure in the VM with the bench binaries against a running build, idle for a few seconds first:

```sh
bench_switcher holds.txt holds 30     # hold Option+Tab until the panel shows, release
bench_switcher cycles.txt cycles 100  # hold, Tab through the tiles, release
bench_churn churn.txt <scratch-dir> 5 20  # open and close windows between switches
footprint <pid> | grep phys_footprint; ps -M -p <pid> | wc -l
```

`open_to_show_ms` includes the show delay (about 120 ms by default), so the cost of showing the
panel is `show_ms`. Read `main thread stall` lines in `~/Library/Logs/ztab.log` after each run.

Measured on 2026-12-09 in a macOS 27.2 VM (4 CPUs, 8 GB), medians with the max in brackets:

| build | holds `show_ms` | cycles `show_ms` | `open_to_show_ms` | phys_footprint (peak) | threads |
|---|---|---|---|---|---|
| upstream v0.2.5 | 0.7 (1.6) | 0.7 (6.5) | 122.9 | 25 MB (32 MB) | 20 |
| multi-display panel (#5) | 0.7 (1.3) | 0.7 (1.2) | 123.1 | 27 MB (31 MB) | 20 |
| with distribution (#6) | 0.6 (5.4) | 1.1 (7.6) | 123.7 | 28 MB (35 MB) | 20 |

`bench_churn` passed every round on all three. The window model runs one observer thread per app
(512 KB stack); each costs about 40 KB of phys_footprint, so 40 apps cost about 1.6 MB. That is
not worth merging the threads: a thread per app keeps one hung app from stalling the others.

## Lessons learned

Recurring problems and the fix that was confirmed for them go here.

- `sysstate::tests::run_loop_mode_catches_each_stall_and_sleeps_while_idle` measures real
  wall-clock stalls. On a GitHub-hosted macOS runner it failed with a 93 ms "stall" while the run
  loop was idle (the VM was preempted), not because of a bug. CI runs it as a non-gating step;
  run `cargo test --lib run_loop_mode` locally on an idle machine before changing
  `sysstate.rs`.
- The `agent-desktop` macOS sandbox (2.7, guest agent 1.4) cannot run ZTab or its test binaries.
  `sandbox exec` runs only `agent-desktop` in the guest (no shell). `launch` takes an app name or
  bundle ID, so an app on the share is not found until LaunchServices registers it. The share
  (`sandboxes/<name>/vm/share/`) is mounted read-only in the guest, so no log, PNG or bench
  report can be written there. A headless guest also refuses app activation, even with
  `--headed`. Arguments passed to an app that is already running are not delivered (a `.command`
  passed to a running Terminal did nothing). Source: agent-browser.dev/desktop/sandboxes/macos.
  To run the GUI suites, a person has to open the VM once with
  `agent-desktop sandbox start <name> --window`, grant Screen Recording to `agent-desktop-guest`,
  and turn on Remote Login (SSH), or use another disposable Mac.
- GitHub-hosted `macos-15` (arm64) jobs can stay queued and then fail with "The job was not
  acquired by Runner of type hosted even after multiple attempts" (a capacity notice comes with
  it). That is not a test failure: re-run the job (`gh run rerun <id>`). On 2026-12-09 it
  happened three times in a row on one PR within an hour while another PR's job got a runner, and
  githubstatus.com showed Actions as operational: keep re-running, it is capacity, not the label.
- Tests run in parallel threads of one process, so a file descriptor number is reused as soon as
  one test closes it. A test that checks "closed" with `fcntl(fd, F_GETFD) == -1` fails at random
  when another test opens a file in between. Check the object
  instead: `sysstate`'s kqueue test registers its own `EVFILT_USER` event and expects triggering it
  to fail after the drop.
- In scripts with `set -o pipefail`, never test a command's output with `cmd | grep -q …`:
  `grep -q` exits at the first match, the writer gets SIGPIPE and the whole pipeline fails, so
  the test reads "not found". `release.sh` stopped with "no hardened runtime" on an app whose
  signature had `flags=0x10000(runtime)`. Read the output into a variable first (`SIG=$(cmd)`)
  and match it with `case` or `[[ … == *…* ]]`.
