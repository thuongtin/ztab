# Changelog

This fork of [dimazigel/ztab](https://github.com/dimazigel/ztab) (MIT) starts from the upstream
release v0.2.5. Versions below are this fork's own; the upstream tags are not reused.

## 0.3.0

The first release of the fork. Compared with upstream v0.2.5:

### Distribution (#6)

- Own bundle id and launchd label, `com.thuongtin.ztab`. The app, its login agent
  (`~/Library/LaunchAgents/com.thuongtin.ztab.plist`), lock, socket and settings folder
  (`~/Library/Application Support/com.thuongtin.ztab`) are separate from the upstream ZTab
  (`dev.ztab.app`). macOS asks for Accessibility and Screen Recording once more, for the new id.
- Takeover from the upstream ZTab at launch: its settings file is copied (not moved, and without
  the `screen_recording_requested` line), an upstream login agent that starts this very binary is
  replaced by this fork's agent (written first, the old one deleted after), and a running upstream
  ZTab is asked to quit. `ztab --set-login` and `install.sh` take over first as well.
- The first launch asks about start at login in the Set up window (**Start ZTab when I log in**,
  ticked by default) instead of turning it on by itself. An unanswered question is asked again on
  the next launch. `install.sh` no longer turns start at login on unless given `--login`.
- `scripts/release.sh`: a Developer ID signed app with the hardened runtime, notarized and
  stapled, in a signed, notarized and stapled disk image (`dist/ZTab-<version>.dmg`). It signs
  only with the one Developer ID Application identity of the given team. The installer package
  channel is gone: the disk image (or `install.sh`) is the only way to install.

### Multi-display panel (#5)

- With many windows, thumbnails shrink to 80 pt at most and the panel scrolls one row at a time
  (wheel and trackpad too) instead of shrinking tiles until they are unreadable. The selection is
  always scrolled into view.
- The panel is at most 1600 pt wide and 85% of the screen high, so it no longer spans a very wide
  display.
- New settings: *Show the switcher on* (the screen with the pointer, or the one with the active
  window) and *Switcher appearance* (always dark, or follow the system).
- Changing the appearance now redraws the panel in the layer-tree mode the app really runs in.

### Input safety (#2)

- A panic inside the event tap callback can no longer unwind into CoreGraphics: the key passes
  through, the switcher closes, and the panic is counted and logged.
- A key held down before ⌥Tab gets its keyUp: only keyUps whose keyDown was swallowed are
  swallowed, so no key is left "stuck" in the app in front.
- A window closed while the switcher is open keeps its tile, dimmed in place (no layout shift);
  Tab skips it and choosing it switches nowhere.

### AX robustness (#3)

- The private HIServices functions are looked up at run time, so a macOS without one of them
  loses only the feature that needs it (with a log line) instead of failing to start.
- Accessibility calls that talk to another app have a messaging timeout, with a 1 s global
  timeout for every other element (the system default is 6 s).
- Fixes: a byte-bounded LRU for the thumbnail cache (256 MB), a stable order for windows reported
  before the window list, a kqueue descriptor leak, pid reuse when stopping an old ZTab, and stale
  MRU history of windows that no longer exist.

### Code health (#1, #4, #7, #8)

- CI on GitHub Actions (`cargo fmt --check`, `cargo clippy -D warnings`, `cargo test`), rustfmt
  configuration and a clean clippy run (#1).
- A shared library crate for the app and its test binaries, no `dead_code` allowances, and the
  4600-line `main.rs` split into modules, with no change in behaviour (#4).
- Property-based tests for window selection and panel layout, and performance numbers measured
  against upstream v0.2.5 in `docs/DEVELOPMENT.md`: showing the panel stays under 1 ms at the
  median (#7).
- A flaky kqueue test now checks the queue itself instead of a descriptor number that another
  test may reuse (#8).
