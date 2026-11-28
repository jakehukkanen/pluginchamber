# `pluginchamber` Architecture

`pluginchamber` is a headless-capable virtual GUI and DSP test chamber for CLAP (Phase 1) and VST3 (Phase 2) audio plugins.

## Crate Boundaries

- **`crates/host-core`**: Format-agnostic core abstractions and engines:
  - `PluginBackend` trait covering lifecycle, parameters, state, deterministic audio processing, embedded X11 GUI lifecycle, and main-thread loop dispatch (`poll_main_thread`, `on_timer`, `on_fd`).
  - `DisplayDriver` trait abstracting virtual X11 window management, unified FD/timer event pumping, synthetic pointer/keyboard input, and RGBA framebuffer capture.
  - `AudioEngine` driving sample-accurate event scheduling (NoteOn/NoteOff, MPE member channels with pitch bend/CC74/pressure, per-note expressions, parameter automation ramps), DSP statistics (`rms_db`, `peak_db`, `dc_offset`, NaN/Inf detection, FFT fundamental frequency and spectral centroid), and 32-bit float WAV export.
  - `Session` multi-instance coordinator supporting simultaneous plugin windows (e.g., testing shared scale sync across standalone FX windows) and live action recording for `export_scenario`.
  - `Scenario` TOML/JSON schema and runner with audio, parameter, window-size, non-blank, and pixel-diff assertions.

- **`crates/x11-driver`**: Pure-Rust X11 display host and unified `calloop` event loop:
  - Uses `x11rb::rust_connection::RustConnection` (no `libX11` C linkage required) with the `XTEST` extension for synthetic mouse motion, clicks, drags, wheel scroll, and keyboard input.
  - Tiles multiple simultaneous parent windows across the virtual root screen so sibling windows never occlude one another during `GetImage` capture or `XTest` targeting.
  - Runs a single `calloop` event loop hosting plugin-registered POSIX file descriptors (non-owning borrowed FDs for CLAP `posix_fd_support` and future VST3 `Steinberg::Linux::IRunLoop`) and periodic timers (CLAP `timer_support` and future VST3 `IRunLoop`).

- **`crates/backend-clap`**: Phase 1 CLAP host backend built on `clack-host` + `clack-extensions`:
  - Implements `HostLog`, `HostParams`, `HostState`, `HostGui`, `HostTimer`, and `HostPosixFd`.
  - Translates `HostEvent`s into CLAP core note, MIDI, per-note expression, parameter value, and transport events.
  - Bridges `request_callback`, `request_flush`, `request_resize`, `closed`, timer registration, and POSIX FD registration into `LoopCommand`s consumed by `Session` + `X11Driver`.

- **`crates/pluginchamber`**: Binary CLI and MCP stdio server:
  - `pluginchamber mcp`: JSON-RPC 2.0 MCP server over `stdio` (all logs redirected to `stderr`), returning screenshots directly as MCP base64 PNG image blocks.
  - `pluginchamber run <scenario.toml>`: CI scenario runner with human or `--json` output.
  - `pluginchamber inspect <plugin.clap>`: Quick descriptor & parameter inspector.
