# `pluginchamber` MCP Tool Reference

Run the MCP server over stdio:

```bash
# Inside Docker on macOS / Linux
./scripts/chamber.sh mcp

# Over SSH on NixOS
ssh nixos-pc "nix develop ~/Projects/pluginchamber -c pluginchamber mcp"

# Locally under Xvfb
xvfb-run -a pluginchamber mcp
```

## Tools

### Lifecycle & State
- `load_plugin(path, instance_id?, plugin_id?)` — Load a `.clap` or `.vst3` plugin and activate audio.
- `unload_plugin(instance_id?)` — Close GUI, deactivate, and unload an instance.
- `list_instances()` — List all loaded plugin instances.
- `save_state(instance_id?, slot?)` — Save plugin binary state into a named memory slot.
- `load_state(instance_id?, slot?)` — Restore plugin binary state from a slot.
- `export_scenario(out_path, name?)` — Export recorded session actions to a repeatable TOML or JSON scenario.

### Parameters & Automation
- `list_params(instance_id?, filter?, offset?, limit?)` — Paginated parameter listing (default `limit: 50`), returning `{ params, total_count, offset, limit, truncated }`.
- `get_param(instance_id?, param_id)` — Read `plain`, `normalized` (`0.0..=1.0`), and plugin-formatted display string.
- `set_param(instance_id?, param_id, value? | normalized?)` — Flush parameter value (plain or normalized) and queue a host automation event.
- `automate_ramp(instance_id?, param_id, from, to, duration_ms, normalized?)` — Queue a smooth sample-accurate parameter automation ramp (plain or normalized).

### MIDI, MPE & Audio
- `set_input_signal(instance_id?, kind, freq_hz?, level_db?, seed?, period_ms?, path?, looping?)` — Configure deterministic audio input (`silence`, `sine`, `noise`, `impulse`, `wav`) for testing FX plugins.
- `send_note(instance_id?, channel?, note, velocity?, duration_ms?, note_id?)` — Queue note-on (and optional note-off).
- `send_mpe_note(instance_id?, channel, note, velocity?, bend_st?, bend_range_st?, slide?, pressure?, duration_ms?, note_id?)` — Queue MPE pitch bend, CC74 slide, channel pressure, and note-on on a member channel.
- `send_note_expression(instance_id?, channel?, note, note_id?, kind, value)` — Queue a per-note expression event (CLAP or VST3).
- `advance_audio(instance_id?, ms, tempo_bpm?, playing?, pump_gui?, fps?, realtime_pacing?)` — Deterministically process `ms` of audio (optionally interleaved with GUI pumps via `pump_gui: true`).
- `step(instance_id?, ms, fps?, realtime_pacing?, tempo_bpm?, playing?)` — Interleave ~16.6ms audio slices with GUI event/timer pumps and optional real-time pacing for 60 Hz plugin renderers (`baseview`/`vizia`).
- `audio_stats(instance_id?)` — Return RMS/peak dB, DC offset, NaN/Inf counts, fundamental Hz, and spectral centroid.
- `dump_wav(instance_id?, path)` — Export captured audio to a 32-bit float WAV file.

### GUI & Input (X11 / XTest)
- `open_gui(instance_id?, scale?)` — Create a virtual X11 parent window and open the embedded editor.
- `close_gui(instance_id?)` — Hide and destroy the plugin editor and parent window.
- `resize_gui(instance_id?, width, height)` — Resize both plugin editor and X11 parent window.
- `pump_frames(count, ms?)` — Pump X11 events, POSIX FDs, and plugin timers for `count` frames.
- `mouse_move(instance_id?, x, y)` — Move virtual cursor to window-local coordinates.
- `mouse_click(instance_id?, x, y, button?)` — Click at window-local coordinates.
- `mouse_drag(instance_id?, x1, y1, x2, y2, steps?, button?)` — Smooth interpolated drag with frame pumps.
- `mouse_scroll(instance_id?, x, y, dy)` — Vertical scroll wheel ticks at window-local coordinates.
- `key_press(instance_id?, key, mods?)` — Synthetic key press with optional modifiers (`shift`, `ctrl`, `alt`, `super`).

#### Editor teardown

`close_gui` and `unload_plugin` wait up to 500 ms for embedded children to detach. Some editors keep a child until the parent is destroyed. In that case the host destroys the parent, logs a warning to stderr and adds `structuredContent.child_detach_timeouts` to the MCP tool result. Each timeout also appears in a separate text block after the original tool output, including on failed calls. The same field can appear on a tool that processes a plugin-initiated close. Each entry identifies the affected instance.

```json
{"structuredContent":{"child_detach_timeouts":[{"instance_id":"inst_1","timeout_ms":500,"remaining_children":1}]}}
```

A timeout alone leaves `isError` false. Backend close and X11 query or destruction failures return `isError: true`. Scenario steps retain timeout warnings alongside any error in their detail. Check stderr separately for render-thread panics or X errors on the plugin’s own connection.

### Visual Verification
- `screenshot(instance_id?, id?, region?, return_image?, save_path?)` — Capture window/region as PNG, store under `screenshot_id`, optionally save to disk, and return an MCP `image` content block.
- `pixel_diff(before_id, after_id, region?, threshold?)` — Compute changed pixel count, ratio, mean/max channel delta, and changed bounding box.

### Tier 1 UI Inspector (Opt-in Instrumented Plugins)
- `ui_dump(instance_id?, filter?, offset?, limit?)` — Paginated live widget tree snapshot (default `limit: 200`), returning `{ plugin_id, parent_window_id, scale_factor, window_size_physical, window_size_logical, nodes, total_count, offset, limit, truncated }`.
- `ui_find(instance_id?, selector)` — Return all `UiNode`s matching a selector (`id:`, `param:`, `role:`, `text:`, compound `&`, optional `[N]`).
- `ui_click(instance_id?, selector, button?)` — Resolve a unique node by selector and click its physical center via `XTest`.
- `ui_drag(instance_id?, from_selector, to_selector, steps?, button?)` — Resolve two unique nodes and drag from source physical center to target physical center via `XTest`.
- `ui_lint_layout(instance_id?, ignore_roles?)` — Run zero-token layout lints (`host_window_size_mismatch`, `zero_size_interactive`, `out_of_viewport`, `text_clipped`, `sibling_overlap`).
