# `pluginchamber`

A headless-capable virtual GUI & DSP test chamber for **CLAP** (Phase 1) and **VST3** (Phase 2) audio plugins.

`pluginchamber` lets AI coding agents (via **MCP over stdio**) and CI pipelines (via TOML/JSON scenarios) load real compiled plugins inside an isolated virtual X11 display (`Xvfb` + Mesa `llvmpipe`), drive `open_parented` editors with synthetic XTest pointer/keyboard input, inject deterministic MIDI/MPE/Per-Note-Expression and sample-accurate DAW parameter automation, inspect DSP output stats, and capture PNG screenshots + region pixel diffs — without touching the developer's desktop cursor or requiring audio/MIDI hardware.

## Workspace Layout

- `crates/host-core`: Format-agnostic `PluginBackend` trait, event loop registrar abstraction, deterministic audio/MIDI/MPE/automation engine, DSP analysis (`rms_db`, `peak_db`, `dc_offset`, NaN/Inf detection, FFT fundamental pitch & spectral centroid), WAV export, multi-instance session coordinator, and scenario runner.
- `crates/x11-driver`: Pure-Rust `x11rb` X11 parent window host, unified `calloop` FD/timer event loop, `XTest` pointer/drag/scroll/keyboard input injection, `GetImage` PNG capture, and region pixel-diff engine.
- `crates/backend-clap`: Phase 1 CLAP host backend (`clack-host` + `clack-extensions`: audio ports, note ports, params, state, gui, posix-fd, timer, log).
- `crates/pluginchamber`: CLI & MCP stdio server (`pluginchamber mcp`, `pluginchamber run <scenario.toml>`, `pluginchamber inspect <plugin.clap>`).
- `docker/`: Ubuntu 22.04 container with `Xvfb` (`3840x2160`) + Mesa `llvmpipe` (with sRGB GLX FBConfigs required by `baseview`/`nih-plug`) + Rust toolchain.
- `flake.nix`: Matching NixOS dev shell.

## Quick Start

### Local Build & Unit Tests
```bash
cargo test --workspace
```

### Docker (macOS Apple Silicon / Linux)
```bash
./scripts/chamber.sh build
./scripts/chamber.sh test
```

### MCP over stdio (Docker)
```bash
./scripts/chamber.sh mcp
```

### Scenario Runner
```bash
pluginchamber run scenarios/smoke.toml
```

## License

`pluginchamber` is licensed under **GPL-3.0-or-later** (see [LICENSE](LICENSE)).
