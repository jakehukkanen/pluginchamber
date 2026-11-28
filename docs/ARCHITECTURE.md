# `pluginchamber` Architecture

`pluginchamber` is a headless-capable virtual GUI and DSP test chamber for **CLAP** and **VST3** audio plugins.

## Crate Boundaries

- **`crates/inspector-protocol`** (`MIT OR Apache-2.0`): Tiny, UI-framework-agnostic Tier 1 inspector wire protocol (`UiNode`, `UiTreeSnapshot`, NDJSON `HostMessage`/`PluginMessage`), semantic selector parser/matcher (`id:`, `param:`, `role:`, `text:`, `&`, `[N]`), and automated layout linter (`lint_snapshot`). See [INSPECTOR_PROTOCOL.md](INSPECTOR_PROTOCOL.md).

- **`crates/host-core`**: Format-agnostic core abstractions and engines:
  - `PluginBackend` trait covering lifecycle, parameters (plain & normalized with backend-aware non-linear curve conversion), state, deterministic audio processing, embedded X11 GUI lifecycle, and main-thread loop dispatch (`poll_main_thread`, `on_timer`, `on_fd`).
  - `DisplayDriver` trait abstracting virtual X11 window management, unified FD/timer event pumping, synthetic pointer/keyboard input, and RGBA framebuffer capture.
  - `InspectorServer` hosting a single per-session Unix domain socket (`PLUGINCHAMBER_INSPECTOR_SOCK`) that multiplexes multi-instance Tier 1 clients by X11 `parent_window_id` with pull-on-demand `DumpTree` requests.
  - `AudioEngine` driving sample-accurate event scheduling (NoteOn/NoteOff, MPE member channels with pitch bend/CC74/pressure, per-note expressions, parameter automation ramps), deterministic FX input signals, DSP statistics (`rms_db`, `peak_db`, `dc_offset`, NaN/Inf detection, FFT fundamental frequency and spectral centroid), and 32-bit float WAV export.
  - `Session` multi-instance coordinator supporting simultaneous plugin windows, Tier 1 `ui_*` inspection/actions, and live action recording for `export_scenario`.
  - `Scenario` TOML/JSON schema and runner with audio, parameter, window-size, non-blank, pixel-diff, and Tier 1 UI/lint assertions.

- **`crates/x11-driver`**: Pure-Rust X11 display host and unified `calloop` event loop:
  - Uses `x11rb::rust_connection::RustConnection` (no `libX11` C linkage required) with the `XTEST` extension for synthetic mouse motion, clicks, drags, wheel scroll, and keyboard input.
  - Tiles multiple simultaneous parent windows across the virtual root screen so sibling windows never occlude one another during `GetImage` capture or `XTest` targeting.
  - Runs a single `calloop` event loop hosting plugin-registered POSIX file descriptors (non-owning borrowed FDs for CLAP `posix_fd_support` and VST3 `Steinberg::Linux::IRunLoop`) and periodic timers (CLAP `timer_support` and VST3 `IRunLoop`).

- **`crates/backend-clap`**: CLAP host backend built on `clack-host` + `clack-extensions`:
  - Implements `HostLog`, `HostParams`, `HostState`, `HostGui`, `HostTimer`, and `HostPosixFd`.
  - Runs `process_block` synchronously on a dedicated parked audio worker thread with pre-allocated buffers.
  - Translates `HostEvent`s into CLAP core note, MIDI, per-note expression, parameter value, and transport events.
  - Bridges `request_callback`, `request_flush`, `request_resize`, `closed`, timer registration, and POSIX FD registration into `LoopCommand`s consumed by `Session` + `X11Driver`.

- **`crates/backend-vst3`**: VST3 COM host backend built on clean-room Rust COM bindings (`vst3` crate, zero vendored Steinberg SDK files):
  - Supports both single-component (`IComponent` + `IEditController`) and split-component (`getControllerClassId` + `IConnectionPoint`) VST3 plugins, Linux/macOS bundle layout resolution, `IUnitInfo` parameter module paths, and `IMidiMapping` for MPE Pitch Bend / CC74 Slide / Channel Pressure.
  - Runs `IAudioProcessor::process()` synchronously on a dedicated parked audio worker thread with pre-allocated COM `IParameterChanges` and `IEventList` containers for zero heap allocations inside `process()`.
  - Hosts embedded X11 editors via `IPlugView` (`kPlatformTypeX11EmbedWindowID`), `IPlugViewContentScaleSupport`, and a COM `HostPlugFrame` implementing both `IPlugFrame` and `Steinberg::Linux::IRunLoop` wired directly into `x11-driver`'s unified `calloop` loop.

- **`crates/pluginchamber`**: Binary CLI and MCP stdio server:
  - Routes `.clap` and `.vst3` paths transparently through `CompositePluginLoader`.
  - `pluginchamber mcp`: JSON-RPC 2.0 MCP server over `stdio` (all logs redirected to `stderr`), returning screenshots directly as MCP base64 PNG image blocks.
  - `pluginchamber run <scenario.toml>`: CI scenario runner with human or `--json` output.
  - `pluginchamber inspect <plugin.clap|plugin.vst3>`: Quick descriptor & parameter inspector.
