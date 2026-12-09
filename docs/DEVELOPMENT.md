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
