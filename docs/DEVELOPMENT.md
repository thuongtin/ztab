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
  it). That is not a test failure: re-run the job (`gh run rerun <id>`).
