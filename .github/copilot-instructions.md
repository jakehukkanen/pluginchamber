# Instructions for GitHub Copilot & Review Agents Working on `pluginchamber`

Read `AGENTS.md` and `docs/ARCHITECTURE.md` before reviewing or modifying code in this repository.
`pluginchamber` prioritizes **deterministic host/DSP/GUI testing, strict FFI/COM/threading safety, clean MCP ergonomics, and zero plugin-specific coupling**.

Flag any violation of Sections 1–4 below as **Blocking**.

---

## 1. MCP `stdout` Transport Safety (`crates/pluginchamber/`, all library crates, `docker/entrypoint.sh`)

- **`stdout` is exclusively MCP JSON-RPC 2.0:** Reject any `println!`, `print!`, or `dbg!` in `crates/host-core`, `crates/x11-driver`, `crates/backend-*`, `crates/pluginchamber/src/mcp.rs`, or `docker/entrypoint.sh`. All logs and diagnostics must go to `stderr` (`tracing_subscriber` with `std::io::stderr`).
- **No panics in MCP handlers:** Bad tool arguments, missing instance/screenshot IDs, unsupported extensions, or plugin errors must return structured JSON-RPC errors or MCP tool results with `isError: true`, never panic or terminate the stdio loop.
- **Bounded & format-agnostic MCP responses:** Keep `list_params` paginated (`limit: 50` default, returning `total_count`, `offset`, `limit`, `truncated`) and support both `ParamValue::Plain(f64)` and `ParamValue::Normalized(f64)` on writes/ramps with `{ param_id, plain, normalized, formatted }` on reads.

## 2. Threading & Unsafe FFI/COM Invariants (`crates/backend-*`, `crates/x11-driver/`)

- **Main-thread ownership (`!Send`):** `PluginBackend` and `DisplayDriver` stay `!Send` on the session/main thread where CLAP main-thread handles, VST3 `IPlugView`/`IEditController`, and `calloop::EventLoop` belong.
- **Dedicated parked audio worker (zero alloc in `process()`):** `process_block` must dispatch synchronously to a dedicated parked audio worker thread (`audio_thread != main_thread`) with pre-allocated audio/event buffers so zero heap allocations occur inside `plugin.process()`.
- **Unified `calloop` FD/timer loop:** Both CLAP (`posix_fd` + `timer`) and VST3 (`Steinberg::Linux::IRunLoop`) share `x11-driver`'s `calloop` loop via `LoopCommand` / `DispatchedLoopEvent`. Never close plugin-owned POSIX FDs on unregister or drop.
- **Unsafe & COM discipline:** Every `unsafe` block (CLAP FFI, VST3 COM `AddRef`/`Release`/vtable calls, raw X11 handles, borrowed FDs) must include a concise `// SAFETY:` comment and guarantee leak-free teardown on error paths and `Drop`.

## 3. X11 / `XTest` & Stepping Hygiene (`crates/x11-driver/`, `crates/host-core/src/session.rs`)

- **Virtual display & window geometry:** Primary bare-Xvfb parent windows start at `(0, 0)` with non-overlapping tiling for sibling windows; `Xvfb` uses `3840x2160x24 -ac +extension GLX +extension XTEST +render -noreset` + `LIBGL_ALWAYS_SOFTWARE=1`.
- **Focus & input cleanup guard:** Raise and call `SetInputFocus` (with sync roundtrip) before `key_press`. Invoke `release_all_inputs()` (releasing mouse buttons `1..=5` and modifiers) on gesture errors, `close_gui`, `unload_plugin`, and `X11Driver::drop`.
- **Stepping & `load_state` hygiene:** `step()` must interleave audio slices with real wall-clock GUI event/timer pumps so 60 Hz renderers (`baseview`/`vizia`) drain ringbuffers; `load_state` must proactively refresh parameters without waiting for a host `rescan` callback.

## 4. General-Purpose Scope, Licensing & Code Quality

- **Zero plugin-specific coupling:** Reject hardcoded J-SYN (or any third-party plugin) paths, parameter names, or UI coordinates inside `crates/*`.
- **Licensing & clean-room VST3:** Host/driver/backend/CLI crates are `GPL-3.0-or-later`; Phase 3 `inspector-protocol` is `MIT OR Apache-2.0`. Never vendor proprietary Steinberg VST3 SDK files.
- **No secrets or local paths:** Reject `.env` files, credentials, `/Users/...` or `/home/...` local paths, or committed `.clap`/`.vst3`/`.png`/`.wav` binaries.
- **Invariant-checking tests:** New host/audio/X11/MCP behavior should include unit tests or scenario assertions checking exact invariants (frequency/dB bounds, pixel diff counts/bboxes, pagination/error handling).

## 5. Known Intentional Idioms (Do Not Flag as Bugs)

- `BorrowedRawFd` (`BorrowedFd::borrow_raw`) in `crates/x11-driver/src/lib.rs` intentionally does **not** close plugin-owned POSIX FDs when dropped (CLAP `posix_fd_support` and VST3 `IRunLoop` keep FD ownership in the plugin).
- Treating embedded `gui_ext.show()` errors as non-fatal in `crates/backend-clap/src/lib.rs` (`nih-plug` maps its embedded child window inside `set_parent()` and returns `false` from `gui.show()`).
- Pinning `docker/Dockerfile` and `.github/workflows/ci.yml` to `ubuntu:22.04` (Ubuntu 24.04's Mesa 25.2.8 exposes zero `GLX_FRAMEBUFFER_SRGB_CAPABLE_ARB=1` FBConfigs under `Xvfb`, which panics `baseview`'s `srgb: true` default).
- Keeping `PluginBackend` and `DisplayDriver` intentionally `!Send` while running `process_block` synchronously on a dedicated parked audio worker thread (`ClapAudioWorker`).
