use std::io::{self, BufRead, Write};
use std::path::Path;

use base64::Engine as _;
use host_core::{
    ChildDetachTimeout, HostError, InputSignalSpec, KeyModifier, MouseButton, NoteExprKind,
    ParamValue, Region, Session,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

#[derive(Debug, Deserialize)]
pub(crate) struct JsonRpcRequest {
    #[allow(dead_code)]
    jsonrpc: Option<String>,
    id: Option<Value>,
    method: String,
    #[serde(default)]
    params: Value,
}

#[derive(Debug, Serialize)]
pub(crate) struct JsonRpcResponse {
    jsonrpc: &'static str,
    id: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    result: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<JsonRpcError>,
}

#[derive(Debug, Serialize)]
struct JsonRpcError {
    code: i32,
    message: String,
}

pub fn run_stdio_server(mut session: Session) -> io::Result<()> {
    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut out = stdout.lock();

    for line_res in stdin.lock().lines() {
        let line = line_res?;
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }

        let req: JsonRpcRequest = match serde_json::from_str(trimmed) {
            Ok(r) => r,
            Err(err) => {
                let resp = JsonRpcResponse {
                    jsonrpc: "2.0",
                    id: Value::Null,
                    result: None,
                    error: Some(JsonRpcError {
                        code: -32700,
                        message: format!("parse error: {err}"),
                    }),
                };
                write_response(&mut out, &resp)?;
                continue;
            }
        };

        if let Some(resp) = handle_request(&mut session, req) {
            write_response(&mut out, &resp)?;
        }
    }

    Ok(())
}

fn write_response<W: Write>(out: &mut W, resp: &JsonRpcResponse) -> io::Result<()> {
    serde_json::to_writer(&mut *out, resp)?;
    out.write_all(b"\n")?;
    out.flush()
}

pub(crate) fn handle_request(
    session: &mut Session,
    req: JsonRpcRequest,
) -> Option<JsonRpcResponse> {
    // Notifications have no `id` and expect no response.
    let id = req.id?;

    let outcome = match req.method.as_str() {
        "initialize" => {
            let client_ver = req
                .params
                .get("protocolVersion")
                .and_then(|v| v.as_str())
                .unwrap_or("2024-11-05");
            Ok(json!({
                "protocolVersion": client_ver,
                "capabilities": {
                    "tools": {
                        "listChanged": false
                    }
                },
                "serverInfo": {
                    "name": "pluginchamber",
                    "version": env!("CARGO_PKG_VERSION")
                }
            }))
        }
        "ping" => Ok(json!({})),
        "tools/list" => Ok(json!({ "tools": tool_definitions() })),
        "tools/call" => {
            let name = req
                .params
                .get("name")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let args = req
                .params
                .get("arguments")
                .cloned()
                .unwrap_or_else(|| json!({}));
            let result = call_tool(session, name, &args);
            Ok(tool_result(result, &session.take_teardown_warnings()))
        }
        other => Err((-32601, format!("method not found: {other}"))),
    };

    Some(match outcome {
        Ok(result) => JsonRpcResponse {
            jsonrpc: "2.0",
            id,
            result: Some(result),
            error: None,
        },
        Err((code, message)) => JsonRpcResponse {
            jsonrpc: "2.0",
            id,
            result: None,
            error: Some(JsonRpcError { code, message }),
        },
    })
}

fn tool_result(result: Result<Vec<Value>, HostError>, warnings: &[ChildDetachTimeout]) -> Value {
    let is_error = result.is_err();
    let mut content = result.unwrap_or_else(|err| {
        vec![json!({
            "type": "text",
            "text": format!("error: {err}")
        })]
    });
    // Keep the original payload first for clients that parse it as JSON.
    for warning in warnings {
        content.push(json!({"type": "text", "text": format!("Warning: {warning}")}));
    }
    let mut response = json!({"content": content, "isError": is_error});
    if !warnings.is_empty() {
        response["structuredContent"] = json!({"child_detach_timeouts": warnings});
    }
    response
}

fn call_tool(session: &mut Session, name: &str, args: &Value) -> Result<Vec<Value>, HostError> {
    let inst = opt_str(args, "instance_id");

    match name {
        "load_plugin" => {
            let path = req_str(args, "path")?;
            let instance_id = opt_str(args, "instance_id").map(String::from);
            let plugin_id = opt_str(args, "plugin_id").map(String::from);
            let info = session.load_plugin(Path::new(path), instance_id, plugin_id)?;
            Ok(text_json(&info))
        }
        "unload_plugin" => {
            let id = session.unload_plugin(inst)?;
            Ok(text_json(&json!({ "unloaded": id })))
        }
        "list_instances" => {
            let list = session.list_instances();
            Ok(text_json(&list))
        }
        "save_state" => {
            let slot = opt_str(args, "slot").map(String::from);
            let (slot, bytes) = session.save_state(inst, slot)?;
            Ok(text_json(&json!({ "slot": slot, "bytes": bytes })))
        }
        "load_state" => {
            let slot = opt_str(args, "slot");
            let bytes = session.load_state(inst, slot)?;
            Ok(text_json(&json!({ "loaded_bytes": bytes })))
        }
        "export_scenario" => {
            let out_path = req_str(args, "out_path")?;
            let name = opt_str(args, "name").map(String::from);
            let steps = session.export_scenario(Path::new(out_path), name)?;
            Ok(text_json(&json!({ "path": out_path, "steps": steps })))
        }
        "list_params" => {
            let filter = opt_str(args, "filter");
            let offset = opt_u64(args, "offset").unwrap_or(0) as usize;
            let limit = opt_u64(args, "limit").unwrap_or(50) as usize;
            let page = session.list_params(inst, filter, offset, limit)?;
            Ok(text_json(&page))
        }
        "get_param" => {
            let param_id = req_str(args, "param_id")?;
            let readout = session.get_param(inst, param_id)?;
            Ok(text_json(&readout))
        }
        "set_param" => {
            let param_id = req_str(args, "param_id")?;
            let pv = match (opt_f64(args, "value"), opt_f64(args, "normalized")) {
                (Some(v), None) => ParamValue::Plain(v),
                (None, Some(n)) => ParamValue::Normalized(n),
                (Some(_), Some(_)) => {
                    return Err(HostError::InvalidArgument(
                        "specify either 'value' (plain) or 'normalized', not both".into(),
                    ));
                }
                (None, None) => {
                    return Err(HostError::InvalidArgument(
                        "set_param requires 'value' (plain) or 'normalized' (0.0..=1.0)".into(),
                    ));
                }
            };
            let readout = session.set_param(inst, param_id, pv)?;
            Ok(text_json(&readout))
        }
        "automate_ramp" => {
            let param_id = req_str(args, "param_id")?;
            let from = req_f64(args, "from")?;
            let to = req_f64(args, "to")?;
            let duration_ms = req_f64(args, "duration_ms")?;
            let normalized = args
                .get("normalized")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let (f, t) = if normalized {
                (ParamValue::Normalized(from), ParamValue::Normalized(to))
            } else {
                (ParamValue::Plain(from), ParamValue::Plain(to))
            };
            session.automate_ramp(inst, param_id, f, t, duration_ms)?;
            Ok(text_json(&json!({
                "queued": true,
                "param_id": param_id,
                "from": from,
                "to": to,
                "normalized": normalized,
                "duration_ms": duration_ms
            })))
        }
        "set_input_signal" => {
            let kind = req_str(args, "kind")?;
            let spec = match kind.to_ascii_lowercase().as_str() {
                "silence" => InputSignalSpec::Silence,
                "sine" => InputSignalSpec::Sine {
                    freq_hz: opt_f64(args, "freq_hz").unwrap_or(440.0),
                    level_db: opt_f64(args, "level_db").unwrap_or(-12.0),
                },
                "noise" => InputSignalSpec::Noise {
                    level_db: opt_f64(args, "level_db").unwrap_or(-12.0),
                    seed: opt_u64(args, "seed").unwrap_or(0x5EED_CAFE_1234_5678),
                },
                "impulse" => InputSignalSpec::Impulse {
                    level_db: opt_f64(args, "level_db").unwrap_or(0.0),
                    period_ms: opt_f64(args, "period_ms"),
                },
                "wav" => InputSignalSpec::Wav {
                    path: req_str(args, "path")?.to_string(),
                    looping: args
                        .get("looping")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false),
                },
                other => {
                    return Err(HostError::InvalidArgument(format!(
                        "unknown input signal kind '{other}'"
                    )));
                }
            };
            session.set_input_signal(inst, spec.clone())?;
            Ok(text_json(&json!({ "configured": spec })))
        }
        "send_note" => {
            let channel = opt_u64(args, "channel").unwrap_or(0) as u8;
            let note = req_u64(args, "note")? as u8;
            let velocity = opt_f64(args, "velocity").unwrap_or(0.8) as f32;
            let duration_ms = opt_f64(args, "duration_ms");
            let note_id = opt_i64(args, "note_id").map(|v| v as i32);
            session.send_note(inst, channel, note, velocity, duration_ms, note_id)?;
            Ok(text_json(
                &json!({ "queued": true, "note": note, "channel": channel }),
            ))
        }
        "send_mpe_note" => {
            let channel = req_u64(args, "channel")? as u8;
            let note = req_u64(args, "note")? as u8;
            let velocity = opt_f64(args, "velocity").unwrap_or(0.8) as f32;
            let bend_st = opt_f64(args, "bend_st").unwrap_or(0.0) as f32;
            let bend_range_st = opt_f64(args, "bend_range_st").unwrap_or(48.0) as f32;
            let slide = opt_f64(args, "slide").unwrap_or(0.0) as f32;
            let pressure = opt_f64(args, "pressure").unwrap_or(0.0) as f32;
            let duration_ms = opt_f64(args, "duration_ms");
            let note_id = opt_i64(args, "note_id").map(|v| v as i32);
            session.send_mpe_note(
                inst,
                channel,
                note,
                velocity,
                bend_st,
                bend_range_st,
                slide,
                pressure,
                duration_ms,
                note_id,
            )?;
            Ok(text_json(&json!({
                "queued": true,
                "channel": channel,
                "note": note,
                "bend_st": bend_st,
                "slide": slide,
                "pressure": pressure
            })))
        }
        "send_note_expression" => {
            let channel = opt_u64(args, "channel").unwrap_or(0) as u8;
            let note = req_u64(args, "note")? as u8;
            let note_id = opt_i64(args, "note_id").map(|v| v as i32);
            let kind_str = req_str(args, "kind")?;
            let kind: NoteExprKind = serde_json::from_value(Value::String(kind_str.to_string()))
                .map_err(|_| {
                    HostError::InvalidArgument(format!("unknown note expression kind '{kind_str}'"))
                })?;
            let value = req_f64(args, "value")?;
            session.send_note_expression(inst, channel, note, note_id, kind, value)?;
            Ok(text_json(
                &json!({ "queued": true, "kind": kind, "value": value }),
            ))
        }
        "advance_audio" => {
            let ms = req_f64(args, "ms")?;
            let tempo_bpm = opt_f64(args, "tempo_bpm");
            let playing = args.get("playing").and_then(|v| v.as_bool());
            let pump_gui = args
                .get("pump_gui")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let stats = if pump_gui {
                let fps = opt_f64(args, "fps");
                let realtime_pacing = args.get("realtime_pacing").and_then(|v| v.as_bool());
                session.step(inst, ms, fps, realtime_pacing, tempo_bpm, playing)?
            } else {
                session.advance_audio(inst, ms, tempo_bpm, playing)?
            };
            Ok(text_json(&stats))
        }
        "step" => {
            let ms = req_f64(args, "ms")?;
            let fps = opt_f64(args, "fps");
            let realtime_pacing = args.get("realtime_pacing").and_then(|v| v.as_bool());
            let tempo_bpm = opt_f64(args, "tempo_bpm");
            let playing = args.get("playing").and_then(|v| v.as_bool());
            let stats = session.step(inst, ms, fps, realtime_pacing, tempo_bpm, playing)?;
            Ok(text_json(&stats))
        }
        "audio_stats" => {
            let stats = session.audio_stats(inst)?;
            Ok(text_json(&stats))
        }
        "dump_wav" => {
            let path = req_str(args, "path")?;
            let info = session.dump_wav(inst, Path::new(path))?;
            Ok(text_json(&info))
        }
        "open_gui" => {
            let scale = opt_f64(args, "scale").unwrap_or(1.0);
            let size = session.open_gui(inst, scale)?;
            Ok(text_json(&size))
        }
        "close_gui" => {
            session.close_gui(inst)?;
            Ok(text_json(&json!({ "closed": true })))
        }
        "resize_gui" => {
            let width = req_u64(args, "width")? as u32;
            let height = req_u64(args, "height")? as u32;
            let size = session.resize_gui(inst, width, height)?;
            Ok(text_json(&size))
        }
        "pump_frames" => {
            let count = req_u64(args, "count")? as u32;
            let ms = opt_u64(args, "ms").unwrap_or(16);
            session.pump_frames(count, ms)?;
            Ok(text_json(
                &json!({ "pumped_frames": count, "frame_ms": ms }),
            ))
        }
        "mouse_move" => {
            let x = req_i64(args, "x")? as i32;
            let y = req_i64(args, "y")? as i32;
            session.mouse_move(inst, x, y)?;
            Ok(text_json(&json!({ "x": x, "y": y })))
        }
        "get_cursor" => {
            let cursor = session.get_cursor(inst)?;
            Ok(text_json(&cursor))
        }
        "mouse_click" => {
            let x = req_i64(args, "x")? as i32;
            let y = req_i64(args, "y")? as i32;
            let button = parse_button(opt_str(args, "button"))?;
            session.mouse_click(inst, x, y, button)?;
            Ok(text_json(
                &json!({ "clicked": true, "x": x, "y": y, "button": button }),
            ))
        }
        "mouse_down" => {
            let x = req_i64(args, "x")? as i32;
            let y = req_i64(args, "y")? as i32;
            let button = parse_button(opt_str(args, "button"))?;
            session.mouse_down(inst, x, y, button)?;
            Ok(text_json(
                &json!({ "pressed": true, "x": x, "y": y, "button": button }),
            ))
        }
        "mouse_up" => {
            let x = req_i64(args, "x")? as i32;
            let y = req_i64(args, "y")? as i32;
            let button = parse_button(opt_str(args, "button"))?;
            session.mouse_up(inst, x, y, button)?;
            Ok(text_json(
                &json!({ "released": true, "x": x, "y": y, "button": button }),
            ))
        }
        "mouse_drag" => {
            let x1 = req_i64(args, "x1")? as i32;
            let y1 = req_i64(args, "y1")? as i32;
            let x2 = req_i64(args, "x2")? as i32;
            let y2 = req_i64(args, "y2")? as i32;
            let steps = opt_u64(args, "steps").unwrap_or(12) as u32;
            let button = parse_button(opt_str(args, "button"))?;
            session.mouse_drag(inst, x1, y1, x2, y2, steps, button)?;
            Ok(text_json(&json!({
                "dragged": true,
                "from": [x1, y1],
                "to": [x2, y2],
                "steps": steps
            })))
        }
        "mouse_scroll" => {
            let x = req_i64(args, "x")? as i32;
            let y = req_i64(args, "y")? as i32;
            let dy = req_i64(args, "dy")? as i32;
            session.mouse_scroll(inst, x, y, dy)?;
            Ok(text_json(
                &json!({ "scrolled": true, "x": x, "y": y, "dy": dy }),
            ))
        }
        "key_press" => {
            let key = req_str(args, "key")?;
            let mods: Vec<KeyModifier> = args
                .get("mods")
                .and_then(|v| v.as_array())
                .map(|arr| {
                    arr.iter()
                        .filter_map(|m| serde_json::from_value::<KeyModifier>(m.clone()).ok())
                        .collect()
                })
                .unwrap_or_default();
            session.key_press(inst, key, &mods)?;
            Ok(text_json(&json!({ "pressed": key, "mods": mods })))
        }
        "screenshot" => {
            let custom_id = opt_str(args, "id").map(String::from);
            let region = parse_region(args.get("region"))?;
            let save_path = opt_str(args, "save_path").map(Path::new);
            let return_image = args
                .get("return_image")
                .and_then(|v| v.as_bool())
                .unwrap_or(true);

            let (info, img) = session.screenshot(inst, custom_id, region, save_path)?;
            let mut content = text_json(&info);
            if return_image {
                let png_bytes = img.to_png_bytes()?;
                let b64 = base64::engine::general_purpose::STANDARD.encode(png_bytes);
                content.push(json!({
                    "type": "image",
                    "data": b64,
                    "mimeType": "image/png"
                }));
            }
            Ok(content)
        }
        "pixel_diff" => {
            let before_id = req_str(args, "before_id")?;
            let after_id = req_str(args, "after_id")?;
            let region = parse_region(args.get("region"))?;
            let threshold = opt_u64(args, "threshold").unwrap_or(0) as u8;
            let diff = session.pixel_diff(before_id, after_id, region, threshold)?;
            Ok(text_json(&diff))
        }
        "ui_dump" => {
            let filter = opt_str(args, "filter");
            let offset = opt_u64(args, "offset").unwrap_or(0) as usize;
            let limit = opt_u64(args, "limit").unwrap_or(200) as usize;
            let page = session.ui_dump(inst, filter, offset, limit)?;
            Ok(text_json(&page))
        }
        "ui_find" => {
            let selector = req_str(args, "selector")?;
            let nodes = session.ui_find(inst, selector)?;
            Ok(text_json(&json!({
                "selector": selector,
                "count": nodes.len(),
                "nodes": nodes,
            })))
        }
        "ui_click" => {
            let selector = req_str(args, "selector")?;
            let button = parse_button(opt_str(args, "button"))?;
            let res = session.ui_click(inst, selector, button)?;
            Ok(text_json(&res))
        }
        "ui_drag" => {
            let from_selector = req_str(args, "from_selector")?;
            let to_selector = req_str(args, "to_selector")?;
            let steps = opt_u64(args, "steps").unwrap_or(12) as u32;
            let button = parse_button(opt_str(args, "button"))?;
            let res = session.ui_drag(inst, from_selector, to_selector, steps, button)?;
            Ok(text_json(&res))
        }
        "ui_lint_layout" => {
            let ignore_roles = match args.get("ignore_roles") {
                None | Some(Value::Null) => None,
                Some(Value::Array(arr)) => {
                    let mut roles = Vec::with_capacity(arr.len());
                    for (idx, item) in arr.iter().enumerate() {
                        let s = item.as_str().ok_or_else(|| {
                            HostError::InvalidArgument(format!(
                                "ignore_roles[{idx}] must be a string"
                            ))
                        })?;
                        roles.push(s.to_string());
                    }
                    Some(roles)
                }
                Some(_) => {
                    return Err(HostError::InvalidArgument(
                        "ignore_roles must be an array of strings".into(),
                    ));
                }
            };
            let report = session.ui_lint_layout(inst, ignore_roles)?;
            Ok(text_json(&report))
        }
        other => Err(HostError::InvalidArgument(format!(
            "unknown tool '{other}'"
        ))),
    }
}

fn text_json<T: Serialize>(val: &T) -> Vec<Value> {
    vec![json!({
        "type": "text",
        "text": serde_json::to_string_pretty(val).unwrap_or_else(|_| "{}".into())
    })]
}

fn opt_str<'a>(args: &'a Value, key: &str) -> Option<&'a str> {
    args.get(key).and_then(|v| v.as_str())
}

fn req_str<'a>(args: &'a Value, key: &str) -> Result<&'a str, HostError> {
    opt_str(args, key)
        .ok_or_else(|| HostError::InvalidArgument(format!("missing string argument '{key}'")))
}

fn opt_f64(args: &Value, key: &str) -> Option<f64> {
    args.get(key).and_then(|v| v.as_f64())
}

fn req_f64(args: &Value, key: &str) -> Result<f64, HostError> {
    opt_f64(args, key)
        .ok_or_else(|| HostError::InvalidArgument(format!("missing number argument '{key}'")))
}

fn opt_u64(args: &Value, key: &str) -> Option<u64> {
    args.get(key).and_then(|v| v.as_u64())
}

fn req_u64(args: &Value, key: &str) -> Result<u64, HostError> {
    opt_u64(args, key)
        .ok_or_else(|| HostError::InvalidArgument(format!("missing integer argument '{key}'")))
}

fn opt_i64(args: &Value, key: &str) -> Option<i64> {
    args.get(key).and_then(|v| v.as_i64())
}

fn req_i64(args: &Value, key: &str) -> Result<i64, HostError> {
    opt_i64(args, key)
        .ok_or_else(|| HostError::InvalidArgument(format!("missing integer argument '{key}'")))
}

fn parse_button(s: Option<&str>) -> Result<MouseButton, HostError> {
    match s.unwrap_or("left").to_ascii_lowercase().as_str() {
        "left" => Ok(MouseButton::Left),
        "middle" => Ok(MouseButton::Middle),
        "right" => Ok(MouseButton::Right),
        other => Err(HostError::InvalidArgument(format!(
            "invalid mouse button '{other}'"
        ))),
    }
}

fn parse_region(val: Option<&Value>) -> Result<Option<Region>, HostError> {
    let Some(v) = val else {
        return Ok(None);
    };
    if v.is_null() {
        return Ok(None);
    }
    serde_json::from_value(v.clone())
        .map(Some)
        .map_err(|e| HostError::InvalidArgument(format!("invalid region: {e}")))
}

fn tool_definitions() -> Value {
    let region_schema = json!({
        "type": "object",
        "properties": {
            "x": { "type": "integer" },
            "y": { "type": "integer" },
            "width": { "type": "integer" },
            "height": { "type": "integer" }
        },
        "required": ["x", "y", "width", "height"]
    });

    json!([
        {
            "name": "load_plugin",
            "description": "Load a compiled .clap or .vst3 plugin into the session.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "path": { "type": "string" },
                    "instance_id": { "type": "string" },
                    "plugin_id": { "type": "string" }
                },
                "required": ["path"]
            }
        },
        {
            "name": "unload_plugin",
            "description": "Close GUI, deactivate, and unload a plugin instance.",
            "inputSchema": {
                "type": "object",
                "properties": { "instance_id": { "type": "string" } }
            }
        },
        {
            "name": "list_instances",
            "description": "List all currently loaded plugin instances.",
            "inputSchema": { "type": "object", "properties": {} }
        },
        {
            "name": "save_state",
            "description": "Save plugin binary state to a named in-memory slot.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "instance_id": { "type": "string" },
                    "slot": { "type": "string" }
                }
            }
        },
        {
            "name": "load_state",
            "description": "Restore plugin binary state from a named slot.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "instance_id": { "type": "string" },
                    "slot": { "type": "string" }
                }
            }
        },
        {
            "name": "export_scenario",
            "description": "Export recorded session actions to a repeatable TOML or JSON scenario file.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "out_path": { "type": "string" },
                    "name": { "type": "string" }
                },
                "required": ["out_path"]
            }
        },
        {
            "name": "list_params",
            "description": "List plugin parameters (paginated; default limit 50), optionally filtered by substring.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "instance_id": { "type": "string" },
                    "filter": { "type": "string" },
                    "offset": { "type": "integer", "default": 0 },
                    "limit": { "type": "integer", "default": 50 }
                }
            }
        },
        {
            "name": "get_param",
            "description": "Read a parameter's plain value, normalized 0..1 value, and formatted display string.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "instance_id": { "type": "string" },
                    "param_id": { "type": "string" }
                },
                "required": ["param_id"]
            }
        },
        {
            "name": "set_param",
            "description": "Set a plugin parameter by plain `value` or `normalized` (0.0..=1.0) and queue a host automation event.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "instance_id": { "type": "string" },
                    "param_id": { "type": "string" },
                    "value": { "type": "number" },
                    "normalized": { "type": "number" }
                },
                "required": ["param_id"]
            }
        },
        {
            "name": "automate_ramp",
            "description": "Queue a smooth sample-accurate DAW parameter automation ramp (plain or normalized).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "instance_id": { "type": "string" },
                    "param_id": { "type": "string" },
                    "from": { "type": "number" },
                    "to": { "type": "number" },
                    "normalized": { "type": "boolean" },
                    "duration_ms": { "type": "number" }
                },
                "required": ["param_id", "from", "to", "duration_ms"]
            }
        },
        {
            "name": "set_input_signal",
            "description": "Configure deterministic audio input signal for FX plugins (silence, sine, noise, impulse, wav).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "instance_id": { "type": "string" },
                    "kind": { "type": "string", "enum": ["silence", "sine", "noise", "impulse", "wav"] },
                    "freq_hz": { "type": "number" },
                    "level_db": { "type": "number" },
                    "seed": { "type": "integer" },
                    "period_ms": { "type": "number" },
                    "path": { "type": "string" },
                    "looping": { "type": "boolean" }
                },
                "required": ["kind"]
            }
        },
        {
            "name": "send_note",
            "description": "Queue a MIDI/CLAP/VST3 note-on (and optional note-off after duration_ms).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "instance_id": { "type": "string" },
                    "channel": { "type": "integer" },
                    "note": { "type": "integer" },
                    "velocity": { "type": "number" },
                    "duration_ms": { "type": "number" },
                    "note_id": { "type": "integer" }
                },
                "required": ["note"]
            }
        },
        {
            "name": "send_mpe_note",
            "description": "Queue an MPE member-channel note with pitch bend (semitones), CC74 slide, and channel pressure.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "instance_id": { "type": "string" },
                    "channel": { "type": "integer" },
                    "note": { "type": "integer" },
                    "velocity": { "type": "number" },
                    "bend_st": { "type": "number" },
                    "bend_range_st": { "type": "number" },
                    "slide": { "type": "number" },
                    "pressure": { "type": "number" },
                    "duration_ms": { "type": "number" },
                    "note_id": { "type": "integer" }
                },
                "required": ["channel", "note"]
            }
        },
        {
            "name": "send_note_expression",
            "description": "Queue a per-note expression event (volume, pan, tuning, vibrato, expression, brightness, pressure) for CLAP or VST3.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "instance_id": { "type": "string" },
                    "channel": { "type": "integer" },
                    "note": { "type": "integer" },
                    "note_id": { "type": "integer" },
                    "kind": { "type": "string" },
                    "value": { "type": "number" }
                },
                "required": ["note", "kind", "value"]
            }
        },
        {
            "name": "advance_audio",
            "description": "Process deterministic offline audio for `ms` milliseconds and return PCM stats (set `pump_gui: true` to interleave GUI frames).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "instance_id": { "type": "string" },
                    "ms": { "type": "number" },
                    "tempo_bpm": { "type": "number" },
                    "playing": { "type": "boolean" },
                    "pump_gui": { "type": "boolean" },
                    "fps": { "type": "number" },
                    "realtime_pacing": { "type": "boolean" }
                },
                "required": ["ms"]
            }
        },
        {
            "name": "step",
            "description": "Interleave ~16.6ms audio processing slices with GUI event/timer pumps and optional real-time pacing so 60 Hz plugin renderers (e.g. baseview/vizia) stay synchronized.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "instance_id": { "type": "string" },
                    "ms": { "type": "number" },
                    "fps": { "type": "number", "default": 60.0 },
                    "realtime_pacing": { "type": "boolean", "default": true },
                    "tempo_bpm": { "type": "number" },
                    "playing": { "type": "boolean" }
                },
                "required": ["ms"]
            }
        },
        {
            "name": "audio_stats",
            "description": "Return PCM statistics (RMS, peak, DC offset, NaN/Inf, fundamental Hz, spectral centroid) for captured audio.",
            "inputSchema": {
                "type": "object",
                "properties": { "instance_id": { "type": "string" } }
            }
        },
        {
            "name": "dump_wav",
            "description": "Write captured audio buffer to a 32-bit float WAV file.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "instance_id": { "type": "string" },
                    "path": { "type": "string" }
                },
                "required": ["path"]
            }
        },
        {
            "name": "open_gui",
            "description": "Create an X11 parent window and open the plugin's embedded GUI editor.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "instance_id": { "type": "string" },
                    "scale": { "type": "number" }
                }
            }
        },
        {
            "name": "close_gui",
            "description": "Close and destroy the plugin's embedded GUI editor.",
            "inputSchema": {
                "type": "object",
                "properties": { "instance_id": { "type": "string" } }
            }
        },
        {
            "name": "resize_gui",
            "description": "Resize the plugin's GUI editor and X11 parent window.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "instance_id": { "type": "string" },
                    "width": { "type": "integer" },
                    "height": { "type": "integer" }
                },
                "required": ["width", "height"]
            }
        },
        {
            "name": "pump_frames",
            "description": "Pump the X11 display and calloop FD/timer event loop for `count` frames.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "count": { "type": "integer" },
                    "ms": { "type": "integer" }
                },
                "required": ["count"]
            }
        },
        {
            "name": "mouse_move",
            "description": "Move synthetic pointer to window-local (x, y) via XTest.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "instance_id": { "type": "string" },
                    "x": { "type": "integer" },
                    "y": { "type": "integer" }
                },
                "required": ["x", "y"]
            }
        },
        {
            "name": "get_cursor",
            "description": "Query the active X11 cursor name, serial, hotspot, position, and ARGB pixel hash via XFixes.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "instance_id": { "type": "string" }
                }
            }
        },
        {
            "name": "mouse_click",
            "description": "Click at window-local (x, y) via XTest.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "instance_id": { "type": "string" },
                    "x": { "type": "integer" },
                    "y": { "type": "integer" },
                    "button": { "type": "string", "enum": ["left", "middle", "right"] }
                },
                "required": ["x", "y"]
            }
        },
        {
            "name": "mouse_down",
            "description": "Focus window, hover at (x, y), and press a mouse button down via XTest (for multi-frame gestures).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "instance_id": { "type": "string" },
                    "x": { "type": "integer" },
                    "y": { "type": "integer" },
                    "button": { "type": "string", "enum": ["left", "middle", "right"] }
                },
                "required": ["x", "y"]
            }
        },
        {
            "name": "mouse_up",
            "description": "Move to (x, y) and release a mouse button via XTest (completing a multi-frame mouse_down gesture).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "instance_id": { "type": "string" },
                    "x": { "type": "integer" },
                    "y": { "type": "integer" },
                    "button": { "type": "string", "enum": ["left", "middle", "right"] }
                },
                "required": ["x", "y"]
            }
        },
        {
            "name": "mouse_drag",
            "description": "Smoothly drag pointer from (x1, y1) to (x2, y2) via XTest.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "instance_id": { "type": "string" },
                    "x1": { "type": "integer" },
                    "y1": { "type": "integer" },
                    "x2": { "type": "integer" },
                    "y2": { "type": "integer" },
                    "steps": { "type": "integer" },
                    "button": { "type": "string", "enum": ["left", "middle", "right"] }
                },
                "required": ["x1", "y1", "x2", "y2"]
            }
        },
        {
            "name": "mouse_scroll",
            "description": "Send vertical scroll wheel ticks (positive=up, negative=down) at (x, y).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "instance_id": { "type": "string" },
                    "x": { "type": "integer" },
                    "y": { "type": "integer" },
                    "dy": { "type": "integer" }
                },
                "required": ["x", "y", "dy"]
            }
        },
        {
            "name": "key_press",
            "description": "Send a synthetic key press with optional modifiers via XTest.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "instance_id": { "type": "string" },
                    "key": { "type": "string" },
                    "mods": {
                        "type": "array",
                        "items": { "type": "string", "enum": ["shift", "ctrl", "alt", "super"] }
                    }
                },
                "required": ["key"]
            }
        },
        {
            "name": "screenshot",
            "description": "Capture the plugin X11 window (or sub-region) as PNG and return it as an MCP image block.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "instance_id": { "type": "string" },
                    "id": { "type": "string" },
                    "region": region_schema,
                    "return_image": { "type": "boolean" },
                    "save_path": { "type": "string" }
                }
            }
        },
        {
            "name": "pixel_diff",
            "description": "Compute pixel difference metrics between two captured screenshots.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "before_id": { "type": "string" },
                    "after_id": { "type": "string" },
                    "region": region_schema,
                    "threshold": { "type": "integer" }
                },
                "required": ["before_id", "after_id"]
            }
        },
        {
            "name": "ui_dump",
            "description": "Fetch a paginated Tier 1 semantic UI widget tree from an instrumented plugin editor (default limit 200).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "instance_id": { "type": "string" },
                    "filter": { "type": "string" },
                    "offset": { "type": "integer", "default": 0 },
                    "limit": { "type": "integer", "default": 200 }
                }
            }
        },
        {
            "name": "ui_find",
            "description": "Find all Tier 1 UI nodes matching a selector (id:, param:, role:, text:, compound &, optional [N]).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "instance_id": { "type": "string" },
                    "selector": { "type": "string" }
                },
                "required": ["selector"]
            }
        },
        {
            "name": "ui_click",
            "description": "Resolve a unique Tier 1 UI node by selector and click its physical center via XTest.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "instance_id": { "type": "string" },
                    "selector": { "type": "string" },
                    "button": { "type": "string", "enum": ["left", "middle", "right"] }
                },
                "required": ["selector"]
            }
        },
        {
            "name": "ui_drag",
            "description": "Resolve two unique Tier 1 UI nodes by selector and drag from source center to target center via XTest.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "instance_id": { "type": "string" },
                    "from_selector": { "type": "string" },
                    "to_selector": { "type": "string" },
                    "steps": { "type": "integer", "default": 12 },
                    "button": { "type": "string", "enum": ["left", "middle", "right"] }
                },
                "required": ["from_selector", "to_selector"]
            }
        },
        {
            "name": "ui_lint_layout",
            "description": "Run zero-token Tier 1 structural layout lint checks (viewport overflow, host size mismatch, zero-size controls, text clipping, sibling overlaps).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "instance_id": { "type": "string" },
                    "ignore_roles": {
                        "type": "array",
                        "items": { "type": "string" }
                    }
                }
            }
        }
    ])
}

#[cfg(test)]
mod tests {
    use super::*;
    use backend_clap::ClapPluginLoader;

    #[test]
    fn teardown_warnings_reach_text_and_structured_clients() {
        let warnings = [ChildDetachTimeout {
            instance_id: "editor".into(),
            timeout_ms: 500,
            remaining_children: 1,
        }];
        let success = text_json(&json!({"closed": true}));
        let ok = tool_result(Ok(success.clone()), &warnings);
        assert_eq!(ok["isError"], false);
        assert_eq!(ok["content"][0], success[0]);
        let failed = tool_result(Err(HostError::GuiError("close failed".into())), &warnings);
        assert_eq!(failed["isError"], true);
        assert!(
            failed["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("close failed")
        );
        for response in [ok, failed] {
            assert_eq!(
                response["structuredContent"]["child_detach_timeouts"],
                json!(warnings)
            );
            assert_eq!(response["content"][1]["type"], "text");
            assert!(
                response["content"][1]["text"]
                    .as_str()
                    .unwrap()
                    .contains("editor child detachment timed out after 500 ms")
            );
        }
    }

    #[test]
    fn test_mcp_initialize_and_tools_list() {
        let mut session = Session::new(Box::new(ClapPluginLoader), None);
        let init_req = JsonRpcRequest {
            jsonrpc: Some("2.0".into()),
            id: Some(json!(1)),
            method: "initialize".into(),
            params: json!({ "protocolVersion": "2024-11-05" }),
        };
        let resp = handle_request(&mut session, init_req).expect("response");
        assert!(resp.error.is_none());
        let res = resp.result.unwrap();
        assert_eq!(res["serverInfo"]["name"], "pluginchamber");

        let list_req = JsonRpcRequest {
            jsonrpc: Some("2.0".into()),
            id: Some(json!(2)),
            method: "tools/list".into(),
            params: json!({}),
        };
        let list_resp = handle_request(&mut session, list_req).expect("list response");
        let tools = list_resp.result.unwrap()["tools"].as_array().unwrap().len();
        assert!(tools >= 30, "expected >=30 MCP tools, got {tools}");
    }
}
