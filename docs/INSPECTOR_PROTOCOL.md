# `pluginchamber` Tier 1 UI Inspector Protocol (v1)

The **Tier 1 UI Inspector** is an optional, framework-agnostic wire protocol that lets instrumented debug/test builds of any CLAP or VST3 plugin expose their live widget tree to `pluginchamber` — enabling Playwright-grade semantic selectors (`ui_click`, `ui_drag`, `ui_find`) and zero-token structural layout linting (`ui_lint_layout`).

> **License Split:** `crates/inspector-protocol` (`pluginchamber-inspector-protocol`) is dual-licensed **`MIT OR Apache-2.0`** and depends only on `serde` + `serde_json`. C++/JUCE or other non-Rust plugins can speak the NDJSON protocol directly with zero Rust dependencies.

---

## 1. Transport & Multi-Instance Discovery

1. On startup (`pluginchamber mcp` / `pluginchamber run`), the host binds **one** session Unix domain listener socket (e.g., `/tmp/pc-insp-<pid>-<seq>.sock`) and exports its path in the environment variable:
   ```text
   PLUGINCHAMBER_INSPECTOR_SOCK=/tmp/pc-insp-12345-1.sock
   ```
2. When an instrumented plugin opens an embedded editor inside an X11 parent window (`CLAP gui.set_parent` or `VST3 IPlugView::attached`), it checks `PLUGINCHAMBER_INSPECTOR_SOCK`. If set, the editor connects as a **client** (`UnixStream::connect` / `connect(AF_UNIX)`) and immediately sends a `Hello` handshake containing the host-provided X11 `parent_window_id`.
3. Because the host owns the listener socket and keys connections by `parent_window_id`, multiple simultaneous plugin windows (and `close_gui` → `open_gui` cycles) inside the same process never collide.
4. Release builds compile inspector code out (e.g., behind `#[cfg(feature = "ui-inspector")]`), so production binaries carry zero overhead.

---

## 2. Wire Format (NDJSON, Pull-on-Demand)

All messages are UTF-8 newline-delimited JSON (`\n`-terminated, max 16 MiB per line). The protocol is **pull-on-demand**: the plugin stays completely idle until the host sends `dump_tree`.

### Plugin → Host: `hello` (sent once on connect)
```json
{"op":"hello","protocol_version":1,"parent_window_id":10485764,"plugin_id":"org.example.my-synth"}
```

### Host → Plugin: `dump_tree`
```json
{"op":"dump_tree","request_id":1}
```

### Plugin → Host: `tree_snapshot`
```json
{
  "op": "tree_snapshot",
  "request_id": 1,
  "snapshot": {
    "protocol_version": 1,
    "plugin_id": "org.example.my-synth",
    "parent_window_id": 10485764,
    "scale_factor": 1.5,
    "window_size_physical": [600, 450],
    "window_size_logical": [400.0, 300.0],
    "nodes": [
      {
        "id": "osc1_en",
        "parent_id": "osc1_panel",
        "role": "button",
        "param_id": "osc1_en",
        "text": "OSC 1",
        "bounds_physical": {"x": 24.0, "y": 24.0, "width": 90.0, "height": 30.0},
        "bounds_logical": {"x": 16.0, "y": 16.0, "width": 60.0, "height": 20.0},
        "text_bounds_physical": {"x": 30.0, "y": 28.0, "width": 60.0, "height": 18.0},
        "visible": true,
        "enabled": true,
        "opacity": 1.0,
        "lint_ignore": false,
        "z_index": 0
      }
    ]
  }
}
```

### Plugin → Host: `error`
```json
{"op":"error","request_id":1,"message":"editor not yet laid out"}
```

### Coordinate Contract
- **`bounds_physical`** is in **physical X11 window-local pixels** (`0..window_size_physical`). `ui_click` and `ui_drag` click the physical center directly via `XTest`, so semantic actions work identically at 100%, 150%, and 200% scale.
- **`bounds_logical`**, **`window_size_logical`**, and **`scale_factor`** provide HiDPI diagnostics and assertions.

---

## 3. Selector Grammar (`ui_find`, `ui_click`, `ui_drag`, `assert_ui_node`)

Syntax: `<term>(&<term>)*([<index>])?`

| Term | Matches | Example |
|---|---|---|
| `id:<value>` or `#<value>` | Exact `UiNode.id` (supports colons inside ID) | `id:mod_src:modseq1`, `#toggle_btn` |
| `param:<value>` | Exact `UiNode.param_id` | `param:f1_cutoff` |
| `role:<value>` | Case-insensitive exact `UiNode.role` | `role:knob`, `role:button` |
| `text:<value>` | Case-insensitive substring of `UiNode.text` | `text:INIT` |
| `<bare>` | Exact `UiNode.id` shorthand | `mod_src:modseq1` |
| `[N]` suffix | 0-based index among matches | `role:knob&text:DRIVE[1]` |

- `ui_find` returns all matching nodes.
- `ui_click`, `ui_drag`, and `assert_ui_node` require a **unique** match (failing with the list of matched node IDs if ambiguous unless `[N]` is specified).

---

## 4. Automated Layout Lint Rules (`ui_lint_layout` / `assert_ui_lint_clean`)

1. **`host_window_size_mismatch`** (Error): `snapshot.window_size_physical` differs from the host X11 parent window geometry by `> 2px`.
2. **`zero_size_interactive`** (Error): Visible interactive role (`knob`, `button`, `slider`, `dropdown`, `toggle`, `checkbox`, `input`, `tab`) with empty physical bounds.
3. **`out_of_viewport`** (Error): Visible non-ignored widget extends outside `[0..window_w, 0..window_h]` by `> 1px`.
4. **`text_clipped`** (Warning): Optional `text_bounds_physical` exceeds the node's own `bounds_physical` by `> 1px`.
5. **`sibling_overlap`** (Error): Visible non-ignored leaf/interactive/label siblings sharing the same `parent_id` and `z_index` overlap by `> 4 px²`.

Intentional floating layers opt out cleanly via `role: "overlay" | "popover" | "tooltip" | "backdrop"`, `lint_ignore: true`, or distinct `z_index`.

---

## 5. Reference Implementation

See [crates/test-clap-synth/src/lib.rs](../crates/test-clap-synth/src/lib.rs) for a minimal Rust plugin-side client (`InspectorClient`) using `pluginchamber-inspector-protocol`.
