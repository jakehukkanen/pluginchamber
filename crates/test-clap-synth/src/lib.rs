//! Minimal self-contained CLAP synthesizer with X11 GUI and timer support
//! used to end-to-end test `pluginchamber` (audio, MIDI/MPE, automation,
//! state, X11 embedded GUI, XTest mouse input, timers, resize, screenshots).

use std::ffi::{CStr, c_char, c_void};
use std::io::{ErrorKind, Read, Write};
use std::os::unix::net::UnixStream;
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};

use clap_sys::entry::clap_plugin_entry;
use clap_sys::events::*;
use clap_sys::ext::audio_ports::*;
use clap_sys::ext::gui::*;
use clap_sys::ext::params::*;
use clap_sys::ext::state::*;
use clap_sys::ext::timer_support::*;
use clap_sys::factory::plugin_factory::{CLAP_PLUGIN_FACTORY_ID, clap_plugin_factory};
use clap_sys::host::clap_host;
use clap_sys::plugin::{clap_plugin, clap_plugin_descriptor};
use clap_sys::process::{CLAP_PROCESS_CONTINUE, clap_process, clap_process_status};
use clap_sys::stream::{clap_istream, clap_ostream};
use clap_sys::version::CLAP_VERSION;
use pluginchamber_inspector_protocol::{
    HostMessage, INSPECTOR_SOCK_ENV, PROTOCOL_VERSION, PluginMessage, Rect, UiNode, UiTreeSnapshot,
    decode_ndjson, encode_ndjson,
};
use x11rb::COPY_DEPTH_FROM_PARENT;
use x11rb::connection::Connection;
use x11rb::protocol::Event;
use x11rb::protocol::xproto::{
    ChangeGCAux, ConfigureWindowAux, ConnectionExt as _, CreateGCAux, CreateWindowAux, EventMask,
    Rectangle, Window, WindowClass,
};
use x11rb::rust_connection::RustConnection;

const PARAM_GAIN: u32 = 1;
const PARAM_DIMMED: u32 = 2;

#[repr(transparent)]
struct SyncFeatures([*const c_char; 3]);
unsafe impl Sync for SyncFeatures {}

static FEATURES: SyncFeatures =
    SyncFeatures([c"instrument".as_ptr(), c"synthesizer".as_ptr(), ptr::null()]);

static DESCRIPTOR: clap_plugin_descriptor = clap_plugin_descriptor {
    clap_version: CLAP_VERSION,
    id: c"org.pluginchamber.test-synth".as_ptr(),
    name: c"PluginChamber Test Synth".as_ptr(),
    vendor: c"pluginchamber".as_ptr(),
    url: c"https://github.com/jakehukkanen/pluginchamber".as_ptr(),
    manual_url: c"".as_ptr(),
    support_url: c"".as_ptr(),
    version: c"0.1.0".as_ptr(),
    description: c"Deterministic CLAP test synth with X11 GUI".as_ptr(),
    features: FEATURES.0.as_ptr(),
};

struct InspectorClient {
    stream: UnixStream,
    buf: Vec<u8>,
}

impl InspectorClient {
    fn connect_if_configured(parent_window_id: u32) -> Option<Self> {
        let sock_path = std::env::var(INSPECTOR_SOCK_ENV).ok()?;
        let mut stream = UnixStream::connect(sock_path).ok()?;
        let _ = stream.set_write_timeout(Some(std::time::Duration::from_secs(1)));
        let hello = encode_ndjson(&PluginMessage::Hello {
            protocol_version: PROTOCOL_VERSION,
            parent_window_id,
            plugin_id: "org.pluginchamber.test-synth".into(),
        })
        .ok()?;
        stream.write_all(hello.as_bytes()).ok()?;
        stream.flush().ok()?;
        stream.set_nonblocking(true).ok()?;
        Some(Self {
            stream,
            buf: Vec::with_capacity(1024),
        })
    }

    fn poll_requests(&mut self) -> Vec<u64> {
        let mut out = Vec::new();
        let mut tmp = [0u8; 1024];
        loop {
            match self.stream.read(&mut tmp) {
                Ok(0) => break,
                Ok(n) => self.buf.extend_from_slice(&tmp[..n]),
                Err(e) if e.kind() == ErrorKind::WouldBlock => break,
                Err(_) => break,
            }
        }
        while let Some(pos) = self.buf.iter().position(|&b| b == b'\n') {
            let line_bytes: Vec<u8> = self.buf.drain(..=pos).collect();
            if let Ok(line) = String::from_utf8(line_bytes)
                && let Ok(HostMessage::DumpTree { request_id }) = decode_ndjson(&line)
            {
                out.push(request_id);
            }
        }
        out
    }

    fn send_snapshot(&mut self, request_id: u64, snapshot: UiTreeSnapshot) {
        if let Ok(line) = encode_ndjson(&PluginMessage::TreeSnapshot {
            request_id,
            snapshot,
        }) {
            let _ = self.stream.set_nonblocking(false);
            let _ = self.stream.write_all(line.as_bytes());
            let _ = self.stream.flush();
            let _ = self.stream.set_nonblocking(true);
        }
    }
}

struct GuiState {
    conn: RustConnection,
    parent_win: Window,
    child_win: Window,
    gc: u32,
    width: u32,
    height: u32,
    timer_id: Option<u32>,
    inspector: Option<InspectorClient>,
    focused: bool,
    hovered_btn: bool,
    pressed_btn: bool,
}

struct TestSynth {
    host: *const clap_host,
    sample_rate: f64,
    phase: f64,
    freq_hz: f64,
    bend_semitones: f64,
    tuning_expr: f64,
    gate: bool,
    gain_bits: AtomicU64,
    dimmed_bits: AtomicU64,
    activity_level: AtomicU32,
    clicked_toggle: AtomicBool,
    gui_scale: f64,
    gui_width: u32,
    gui_height: u32,
    gui: Option<GuiState>,
}

impl TestSynth {
    fn new(host: *const clap_host) -> Self {
        Self {
            host,
            sample_rate: 48_000.0,
            phase: 0.0,
            freq_hz: 440.0,
            bend_semitones: 0.0,
            tuning_expr: 0.0,
            gate: false,
            gain_bits: AtomicU64::new(0.5f64.to_bits()),
            dimmed_bits: AtomicU64::new(0.0f64.to_bits()),
            activity_level: AtomicU32::new(0),
            clicked_toggle: AtomicBool::new(false),
            gui_scale: 1.0,
            gui_width: 400,
            gui_height: 300,
            gui: None,
        }
    }

    fn gain(&self) -> f64 {
        f64::from_bits(self.gain_bits.load(Ordering::Relaxed))
    }

    fn set_gain(&self, v: f64) {
        self.gain_bits
            .store(v.clamp(0.0, 1.0).to_bits(), Ordering::Relaxed);
    }

    fn dimmed(&self) -> f64 {
        f64::from_bits(self.dimmed_bits.load(Ordering::Relaxed))
    }

    fn set_dimmed(&self, v: f64) {
        let clamped = if v >= 0.5 { 1.0f64 } else { 0.0f64 };
        self.dimmed_bits.store(clamped.to_bits(), Ordering::Relaxed);
    }

    fn paint_gui(&mut self) {
        let is_dimmed = self.dimmed() >= 0.5;
        let activity = self.activity_level.load(Ordering::Relaxed);
        let gain = self.gain();

        let Some(gui) = self.gui.as_mut() else {
            return;
        };

        // Model vizia_core's on_press lifecycle: require FocusIn, MotionNotify hover on the
        // button rectangle (20..=180, 200..=260), ButtonPress while focused+hovered, and
        // ButtonRelease while pressed+hovered.
        let in_button = |x: i16, y: i16| (20..=180).contains(&x) && (200..=260).contains(&y);
        while let Ok(Some(ev)) = gui.conn.poll_for_event() {
            match ev {
                Event::FocusIn(_) => gui.focused = true,
                Event::FocusOut(_) => {
                    gui.focused = false;
                    gui.pressed_btn = false;
                }
                Event::MotionNotify(mn) => {
                    gui.hovered_btn = in_button(mn.event_x, mn.event_y);
                }
                Event::ButtonPress(bp) => {
                    if gui.focused && gui.hovered_btn && in_button(bp.event_x, bp.event_y) {
                        gui.pressed_btn = true;
                    }
                }
                Event::ButtonRelease(br) => {
                    if gui.pressed_btn && gui.hovered_btn && in_button(br.event_x, br.event_y) {
                        let prev = self.clicked_toggle.load(Ordering::Relaxed);
                        self.clicked_toggle.store(!prev, Ordering::Relaxed);
                    }
                    gui.pressed_btn = false;
                }
                _ => {}
            }
        }
        let is_toggled = self.clicked_toggle.load(Ordering::Relaxed);

        let bg_color: u32 = if is_dimmed { 0x0022_2228 } else { 0x0030_60A0 };
        let header_color: u32 = if is_dimmed { 0x0040_4048 } else { 0x00E0_A030 };
        let btn_color: u32 = if is_toggled { 0x0030_D060 } else { 0x00D0_4040 };
        let meter_color: u32 = 0x0050_E0F0;

        let w = gui.width as u16;
        let h = gui.height as u16;

        // Background
        let _ = gui
            .conn
            .change_gc(gui.gc, &ChangeGCAux::new().foreground(bg_color));
        let _ = gui.conn.poly_fill_rectangle(
            gui.child_win,
            gui.gc,
            &[Rectangle {
                x: 0,
                y: 0,
                width: w,
                height: h,
            }],
        );

        // Header bar
        let _ = gui
            .conn
            .change_gc(gui.gc, &ChangeGCAux::new().foreground(header_color));
        let _ = gui.conn.poly_fill_rectangle(
            gui.child_win,
            gui.gc,
            &[Rectangle {
                x: 16,
                y: 16,
                width: w.saturating_sub(32),
                height: 48,
            }],
        );

        // Gain + Activity meter bar
        let meter_w = (((w.saturating_sub(40) as f64) * gain) as u16)
            .saturating_add((activity.min(100)) as u16)
            .min(w.saturating_sub(32))
            .max(12);
        let _ = gui
            .conn
            .change_gc(gui.gc, &ChangeGCAux::new().foreground(meter_color));
        let _ = gui.conn.poly_fill_rectangle(
            gui.child_win,
            gui.gc,
            &[Rectangle {
                x: 20,
                y: 96,
                width: meter_w,
                height: 64,
            }],
        );

        // Interactive click button at (20, 200, 160, 60)
        let _ = gui
            .conn
            .change_gc(gui.gc, &ChangeGCAux::new().foreground(btn_color));
        let _ = gui.conn.poly_fill_rectangle(
            gui.child_win,
            gui.gc,
            &[Rectangle {
                x: 20,
                y: 200,
                width: 160,
                height: 60,
            }],
        );

        let _ = gui.conn.flush();

        // Service any pending Tier 1 UI inspector `DumpTree` requests.
        let scale = self.gui_scale.max(0.5) as f32;
        if let Some(insp) = gui.inspector.as_mut() {
            let reqs = insp.poll_requests();
            if !reqs.is_empty() {
                let to_logical = |r: Rect| {
                    Rect::new(r.x / scale, r.y / scale, r.width / scale, r.height / scale)
                };
                let header_phys = Rect::new(16.0, 16.0, w.saturating_sub(32) as f32, 48.0);
                let meter_phys = Rect::new(20.0, 96.0, meter_w as f32, 64.0);
                let btn_phys = Rect::new(20.0, 200.0, 160.0, 60.0);
                let opacity = if is_dimmed { 0.45 } else { 1.0 };
                let nodes = vec![
                    UiNode {
                        id: "header_bar".into(),
                        parent_id: Some("root".into()),
                        role: "label".into(),
                        param_id: Some("2".into()),
                        text: Some(if is_dimmed {
                            "Test Synth (Dimmed)".into()
                        } else {
                            "Test Synth (Active)".into()
                        }),
                        bounds_physical: header_phys,
                        bounds_logical: to_logical(header_phys),
                        text_bounds_physical: Some(Rect::new(24.0, 24.0, 140.0, 20.0)),
                        visible: true,
                        enabled: !is_dimmed,
                        opacity,
                        lint_ignore: false,
                        z_index: 0,
                    },
                    UiNode {
                        id: "gain_meter".into(),
                        parent_id: Some("root".into()),
                        role: "slider".into(),
                        param_id: Some("1".into()),
                        text: Some(format!("{:.1}%", gain * 100.0)),
                        bounds_physical: meter_phys,
                        bounds_logical: to_logical(meter_phys),
                        text_bounds_physical: None,
                        visible: true,
                        enabled: true,
                        opacity,
                        lint_ignore: false,
                        z_index: 0,
                    },
                    UiNode {
                        id: "toggle_btn".into(),
                        parent_id: Some("root".into()),
                        role: "button".into(),
                        param_id: None,
                        text: Some(if is_toggled {
                            "Toggled ON".into()
                        } else {
                            "Toggle OFF".into()
                        }),
                        bounds_physical: btn_phys,
                        bounds_logical: to_logical(btn_phys),
                        text_bounds_physical: Some(Rect::new(30.0, 215.0, 100.0, 20.0)),
                        visible: true,
                        enabled: true,
                        opacity: 1.0,
                        lint_ignore: false,
                        z_index: 0,
                    },
                ];
                let snapshot = UiTreeSnapshot {
                    protocol_version: PROTOCOL_VERSION,
                    plugin_id: "org.pluginchamber.test-synth".into(),
                    parent_window_id: gui.parent_win,
                    scale_factor: self.gui_scale,
                    window_size_physical: [gui.width, gui.height],
                    window_size_logical: [gui.width as f32 / scale, gui.height as f32 / scale],
                    nodes,
                };
                for req_id in reqs {
                    insp.send_snapshot(req_id, snapshot.clone());
                }
            }
        }
    }
}

unsafe fn synth_from_plugin<'a>(plugin: *const clap_plugin) -> &'a mut TestSynth {
    unsafe { &mut *((*plugin).plugin_data as *mut TestSynth) }
}

unsafe extern "C" fn plugin_init(_plugin: *const clap_plugin) -> bool {
    true
}

unsafe extern "C" fn plugin_destroy(plugin: *const clap_plugin) {
    unsafe {
        if !plugin.is_null() {
            let data = (*plugin).plugin_data as *mut TestSynth;
            if !data.is_null() {
                drop(Box::from_raw(data));
            }
            drop(Box::from_raw(plugin.cast_mut()));
        }
    }
}

unsafe extern "C" fn plugin_activate(
    plugin: *const clap_plugin,
    sample_rate: f64,
    _min_frames: u32,
    _max_frames: u32,
) -> bool {
    let synth = unsafe { synth_from_plugin(plugin) };
    synth.sample_rate = sample_rate;
    true
}

unsafe extern "C" fn plugin_deactivate(_plugin: *const clap_plugin) {}
unsafe extern "C" fn plugin_start_processing(_plugin: *const clap_plugin) -> bool {
    true
}
unsafe extern "C" fn plugin_stop_processing(_plugin: *const clap_plugin) {}
unsafe extern "C" fn plugin_reset(plugin: *const clap_plugin) {
    let synth = unsafe { synth_from_plugin(plugin) };
    synth.phase = 0.0;
    synth.gate = false;
}

unsafe fn handle_input_event(synth: &mut TestSynth, header: *const clap_event_header) {
    let hdr = unsafe { &*header };
    if hdr.space_id != CLAP_CORE_EVENT_SPACE_ID {
        return;
    }
    match hdr.type_ {
        CLAP_EVENT_NOTE_ON => {
            let ev = unsafe { &*(header as *const clap_event_note) };
            synth.freq_hz = 440.0 * 2.0f64.powf((ev.key as f64 - 69.0) / 12.0);
            synth.gate = true;
        }
        CLAP_EVENT_NOTE_OFF => {
            synth.gate = false;
        }
        CLAP_EVENT_MIDI => {
            let ev = unsafe { &*(header as *const clap_event_midi) };
            let status = ev.data[0] & 0xF0;
            if status == 0xE0 {
                let raw14 = (ev.data[1] as u16) | ((ev.data[2] as u16) << 7);
                let bipolar = (raw14 as f64 / 8191.5) - 1.0;
                synth.bend_semitones = bipolar * 48.0;
            }
        }
        CLAP_EVENT_NOTE_EXPRESSION => {
            let ev = unsafe { &*(header as *const clap_event_note_expression) };
            if ev.expression_id == CLAP_NOTE_EXPRESSION_TUNING {
                synth.tuning_expr = ev.value;
            }
        }
        CLAP_EVENT_PARAM_VALUE => {
            let ev = unsafe { &*(header as *const clap_event_param_value) };
            match ev.param_id {
                PARAM_GAIN => synth.set_gain(ev.value),
                PARAM_DIMMED => synth.set_dimmed(ev.value),
                _ => {}
            }
        }
        _ => {}
    }
}

unsafe extern "C" fn plugin_process(
    plugin: *const clap_plugin,
    process: *const clap_process,
) -> clap_process_status {
    let synth = unsafe { synth_from_plugin(plugin) };
    let proc = unsafe { &*process };
    let frames = proc.frames_count as usize;

    let in_events = proc.in_events;
    let ev_count = if !in_events.is_null() {
        unsafe { ((*in_events).size.unwrap())(in_events) }
    } else {
        0
    };
    let mut ev_idx = 0u32;

    let mut peak = 0.0f32;
    let out_port = if proc.audio_outputs_count > 0 && !proc.audio_outputs.is_null() {
        Some(unsafe { &*proc.audio_outputs })
    } else {
        None
    };

    for i in 0..frames {
        while ev_idx < ev_count {
            let hdr = unsafe { ((*in_events).get.unwrap())(in_events, ev_idx) };
            if hdr.is_null() {
                break;
            }
            if unsafe { (*hdr).time } as usize <= i {
                unsafe { handle_input_event(synth, hdr) };
                ev_idx += 1;
            } else {
                break;
            }
        }

        let gain = synth.gain();
        let eff_freq =
            synth.freq_hz * 2.0f64.powf((synth.bend_semitones + synth.tuning_expr) / 12.0);
        let sample = if synth.gate {
            let s = (synth.phase * std::f64::consts::TAU).sin() * gain;
            synth.phase = (synth.phase + eff_freq / synth.sample_rate).fract();
            s as f32
        } else {
            0.0
        };
        peak = peak.max(sample.abs());

        if let Some(port) = out_port
            && !port.data32.is_null()
        {
            for ch in 0..(port.channel_count as usize) {
                unsafe {
                    let ch_ptr = *port.data32.add(ch);
                    if !ch_ptr.is_null() {
                        *ch_ptr.add(i) = sample;
                    }
                }
            }
        }
    }

    synth
        .activity_level
        .store((peak * 100.0) as u32, Ordering::Relaxed);
    CLAP_PROCESS_CONTINUE
}

// --- Audio Ports ---
unsafe extern "C" fn audio_ports_count(_plugin: *const clap_plugin, is_input: bool) -> u32 {
    if is_input { 0 } else { 1 }
}

unsafe extern "C" fn audio_ports_get(
    _plugin: *const clap_plugin,
    index: u32,
    is_input: bool,
    info: *mut clap_audio_port_info,
) -> bool {
    if is_input || index != 0 {
        return false;
    }
    let out = unsafe { &mut *info };
    out.id = 0;
    let name = b"Stereo Out\0";
    for (i, &b) in name.iter().enumerate() {
        out.name[i] = b as c_char;
    }
    out.flags = CLAP_AUDIO_PORT_IS_MAIN;
    out.channel_count = 2;
    out.port_type = CLAP_PORT_STEREO.as_ptr();
    out.in_place_pair = u32::MAX;
    true
}

static AUDIO_PORTS_EXT: clap_plugin_audio_ports = clap_plugin_audio_ports {
    count: Some(audio_ports_count),
    get: Some(audio_ports_get),
};

// --- Params ---
unsafe extern "C" fn params_count(_plugin: *const clap_plugin) -> u32 {
    2
}

unsafe extern "C" fn params_get_info(
    _plugin: *const clap_plugin,
    index: u32,
    info: *mut clap_param_info,
) -> bool {
    let out = unsafe { &mut *info };
    out.name.fill(0);
    out.module.fill(0);
    out.cookie = ptr::null_mut();
    match index {
        0 => {
            out.id = PARAM_GAIN;
            out.flags = CLAP_PARAM_IS_AUTOMATABLE;
            for (i, &b) in b"gain\0".iter().enumerate() {
                out.name[i] = b as c_char;
            }
            out.min_value = 0.0;
            out.max_value = 1.0;
            out.default_value = 0.5;
            true
        }
        1 => {
            out.id = PARAM_DIMMED;
            out.flags = CLAP_PARAM_IS_AUTOMATABLE | CLAP_PARAM_IS_STEPPED;
            for (i, &b) in b"dimmed\0".iter().enumerate() {
                out.name[i] = b as c_char;
            }
            out.min_value = 0.0;
            out.max_value = 1.0;
            out.default_value = 0.0;
            true
        }
        _ => false,
    }
}

unsafe extern "C" fn params_get_value(
    plugin: *const clap_plugin,
    param_id: u32,
    value: *mut f64,
) -> bool {
    let synth = unsafe { synth_from_plugin(plugin) };
    match param_id {
        PARAM_GAIN => {
            unsafe { *value = synth.gain() };
            true
        }
        PARAM_DIMMED => {
            unsafe { *value = synth.dimmed() };
            true
        }
        _ => false,
    }
}

unsafe extern "C" fn params_value_to_text(
    _plugin: *const clap_plugin,
    param_id: u32,
    value: f64,
    display: *mut c_char,
    size: u32,
) -> bool {
    let text = match param_id {
        PARAM_GAIN => format!("{:.1}%", value * 100.0),
        PARAM_DIMMED => {
            if value >= 0.5 {
                "Dimmed".to_string()
            } else {
                "Active".to_string()
            }
        }
        _ => return false,
    };
    let bytes = text.as_bytes();
    let max_len = (size as usize).saturating_sub(1).min(bytes.len());
    unsafe {
        ptr::copy_nonoverlapping(bytes.as_ptr() as *const c_char, display, max_len);
        *display.add(max_len) = 0;
    }
    true
}

unsafe extern "C" fn params_text_to_value(
    _plugin: *const clap_plugin,
    param_id: u32,
    display: *const c_char,
    value: *mut f64,
) -> bool {
    let s = unsafe { CStr::from_ptr(display) }.to_string_lossy();
    match param_id {
        PARAM_GAIN => {
            if let Ok(v) = s.trim().trim_end_matches('%').parse::<f64>() {
                unsafe { *value = (v / 100.0).clamp(0.0, 1.0) };
                return true;
            }
            false
        }
        PARAM_DIMMED => {
            let low = s.trim().to_ascii_lowercase();
            if low == "dimmed" || low == "1" || low == "true" {
                unsafe { *value = 1.0 };
                true
            } else if low == "active" || low == "0" || low == "false" {
                unsafe { *value = 0.0 };
                true
            } else {
                false
            }
        }
        _ => false,
    }
}

unsafe extern "C" fn params_flush(
    plugin: *const clap_plugin,
    in_events: *const clap_input_events,
    _out_events: *const clap_output_events,
) {
    let synth = unsafe { synth_from_plugin(plugin) };
    if in_events.is_null() {
        return;
    }
    let n = unsafe { ((*in_events).size.unwrap())(in_events) };
    for i in 0..n {
        let hdr = unsafe { ((*in_events).get.unwrap())(in_events, i) };
        if !hdr.is_null() {
            unsafe { handle_input_event(synth, hdr) };
        }
    }
}

static PARAMS_EXT: clap_plugin_params = clap_plugin_params {
    count: Some(params_count),
    get_info: Some(params_get_info),
    get_value: Some(params_get_value),
    value_to_text: Some(params_value_to_text),
    text_to_value: Some(params_text_to_value),
    flush: Some(params_flush),
};

// --- State ---
unsafe extern "C" fn state_save(plugin: *const clap_plugin, stream: *const clap_ostream) -> bool {
    let synth = unsafe { synth_from_plugin(plugin) };
    let mut data = [0u8; 16];
    data[0..8].copy_from_slice(&synth.gain().to_le_bytes());
    data[8..16].copy_from_slice(&synth.dimmed().to_le_bytes());
    let written = unsafe { ((*stream).write.unwrap())(stream, data.as_ptr() as *const c_void, 16) };
    written == 16
}

unsafe extern "C" fn state_load(plugin: *const clap_plugin, stream: *const clap_istream) -> bool {
    let synth = unsafe { synth_from_plugin(plugin) };
    let mut data = [0u8; 16];
    let read = unsafe { ((*stream).read.unwrap())(stream, data.as_mut_ptr() as *mut c_void, 16) };
    if read != 16 {
        return false;
    }
    synth.set_gain(f64::from_le_bytes(data[0..8].try_into().unwrap()));
    synth.set_dimmed(f64::from_le_bytes(data[8..16].try_into().unwrap()));
    true
}

static STATE_EXT: clap_plugin_state = clap_plugin_state {
    save: Some(state_save),
    load: Some(state_load),
};

// --- Timer ---
unsafe extern "C" fn on_timer(plugin: *const clap_plugin, _timer_id: u32) {
    let synth = unsafe { synth_from_plugin(plugin) };
    synth.paint_gui();
}

static TIMER_EXT: clap_plugin_timer_support = clap_plugin_timer_support {
    on_timer: Some(on_timer),
};

// --- GUI (X11) ---
unsafe extern "C" fn gui_is_api_supported(
    _plugin: *const clap_plugin,
    api: *const c_char,
    is_floating: bool,
) -> bool {
    if is_floating || api.is_null() {
        return false;
    }
    unsafe { CStr::from_ptr(api) == CLAP_WINDOW_API_X11 }
}

unsafe extern "C" fn gui_get_preferred_api(
    _plugin: *const clap_plugin,
    api: *mut *const c_char,
    is_floating: *mut bool,
) -> bool {
    unsafe {
        *api = CLAP_WINDOW_API_X11.as_ptr();
        *is_floating = false;
    }
    true
}

unsafe extern "C" fn gui_create(
    plugin: *const clap_plugin,
    api: *const c_char,
    is_floating: bool,
) -> bool {
    unsafe { gui_is_api_supported(plugin, api, is_floating) }
}

unsafe extern "C" fn gui_destroy(plugin: *const clap_plugin) {
    let synth = unsafe { synth_from_plugin(plugin) };
    if let Some(gui) = synth.gui.take() {
        if let Some(tid) = gui.timer_id
            && let Some(get_ext) = unsafe { (*synth.host).get_extension }
        {
            let timer_ext = unsafe { get_ext(synth.host, CLAP_EXT_TIMER_SUPPORT.as_ptr()) }
                as *const clap_host_timer_support;
            if !timer_ext.is_null()
                && let Some(unreg) = unsafe { (*timer_ext).unregister_timer }
            {
                unsafe { unreg(synth.host, tid) };
            }
        }
        let _ = gui.conn.destroy_window(gui.child_win);
        let _ = gui.conn.flush();
    }
}

unsafe extern "C" fn gui_set_scale(plugin: *const clap_plugin, scale: f64) -> bool {
    let synth = unsafe { synth_from_plugin(plugin) };
    let s = scale.clamp(0.5, 4.0);
    synth.gui_scale = s;
    synth.gui_width = (400.0 * s).round() as u32;
    synth.gui_height = (300.0 * s).round() as u32;
    true
}

unsafe extern "C" fn gui_get_size(
    plugin: *const clap_plugin,
    width: *mut u32,
    height: *mut u32,
) -> bool {
    let synth = unsafe { synth_from_plugin(plugin) };
    unsafe {
        *width = synth.gui_width;
        *height = synth.gui_height;
    }
    true
}

unsafe extern "C" fn gui_can_resize(_plugin: *const clap_plugin) -> bool {
    true
}

unsafe extern "C" fn gui_get_resize_hints(
    _plugin: *const clap_plugin,
    hints: *mut clap_gui_resize_hints,
) -> bool {
    unsafe {
        (*hints).can_resize_horizontally = true;
        (*hints).can_resize_vertically = true;
        (*hints).preserve_aspect_ratio = false;
        (*hints).aspect_ratio_width = 4;
        (*hints).aspect_ratio_height = 3;
    }
    true
}

unsafe extern "C" fn gui_adjust_size(
    _plugin: *const clap_plugin,
    width: *mut u32,
    height: *mut u32,
) -> bool {
    unsafe {
        *width = (*width).clamp(200, 1600);
        *height = (*height).clamp(150, 1200);
    }
    true
}

unsafe extern "C" fn gui_set_size(plugin: *const clap_plugin, width: u32, height: u32) -> bool {
    let synth = unsafe { synth_from_plugin(plugin) };
    synth.gui_width = width;
    synth.gui_height = height;
    if let Some(gui) = synth.gui.as_mut() {
        gui.width = width;
        gui.height = height;
        let _ = gui.conn.configure_window(
            gui.child_win,
            &ConfigureWindowAux::new().width(width).height(height),
        );
        let _ = gui.conn.flush();
    }
    synth.paint_gui();
    true
}

unsafe extern "C" fn gui_set_parent(
    plugin: *const clap_plugin,
    window: *const clap_window,
) -> bool {
    let synth = unsafe { synth_from_plugin(plugin) };
    let parent_win = unsafe { (*window).specific.x11 as Window };
    let Ok((conn, _)) = RustConnection::connect(None) else {
        return false;
    };
    let Ok(child_win) = conn.generate_id() else {
        return false;
    };
    let Ok(gc) = conn.generate_id() else {
        return false;
    };

    let aux = CreateWindowAux::new().event_mask(
        EventMask::EXPOSURE
            | EventMask::BUTTON_PRESS
            | EventMask::BUTTON_RELEASE
            | EventMask::POINTER_MOTION
            | EventMask::FOCUS_CHANGE,
    );
    if conn
        .create_window(
            COPY_DEPTH_FROM_PARENT,
            child_win,
            parent_win,
            0,
            0,
            synth.gui_width as u16,
            synth.gui_height as u16,
            0,
            WindowClass::INPUT_OUTPUT,
            0,
            &aux,
        )
        .is_err()
    {
        return false;
    }
    if conn.create_gc(gc, child_win, &CreateGCAux::new()).is_err() {
        return false;
    }
    let _ = conn.map_window(child_win);
    let _ = conn.flush();

    // Register a 16ms timer with the host so parameter automation updates the GUI automatically!
    let mut timer_id = None;
    if let Some(get_ext) = unsafe { (*synth.host).get_extension } {
        let timer_ext = unsafe { get_ext(synth.host, CLAP_EXT_TIMER_SUPPORT.as_ptr()) }
            as *const clap_host_timer_support;
        if !timer_ext.is_null()
            && let Some(reg) = unsafe { (*timer_ext).register_timer }
        {
            let mut tid = 0u32;
            if unsafe { reg(synth.host, 16, &mut tid) } {
                timer_id = Some(tid);
            }
        }
    }

    let inspector = InspectorClient::connect_if_configured(parent_win);

    synth.gui = Some(GuiState {
        conn,
        parent_win,
        child_win,
        gc,
        width: synth.gui_width,
        height: synth.gui_height,
        timer_id,
        inspector,
        focused: false,
        hovered_btn: false,
        pressed_btn: false,
    });
    synth.paint_gui();
    true
}

unsafe extern "C" fn gui_set_transient(
    _plugin: *const clap_plugin,
    _window: *const clap_window,
) -> bool {
    false
}
unsafe extern "C" fn gui_suggest_title(_plugin: *const clap_plugin, _title: *const c_char) {}
unsafe extern "C" fn gui_show(plugin: *const clap_plugin) -> bool {
    let synth = unsafe { synth_from_plugin(plugin) };
    synth.paint_gui();
    true
}
unsafe extern "C" fn gui_hide(_plugin: *const clap_plugin) -> bool {
    true
}

static GUI_EXT: clap_plugin_gui = clap_plugin_gui {
    is_api_supported: Some(gui_is_api_supported),
    get_preferred_api: Some(gui_get_preferred_api),
    create: Some(gui_create),
    destroy: Some(gui_destroy),
    set_scale: Some(gui_set_scale),
    get_size: Some(gui_get_size),
    can_resize: Some(gui_can_resize),
    get_resize_hints: Some(gui_get_resize_hints),
    adjust_size: Some(gui_adjust_size),
    set_size: Some(gui_set_size),
    set_parent: Some(gui_set_parent),
    set_transient: Some(gui_set_transient),
    suggest_title: Some(gui_suggest_title),
    show: Some(gui_show),
    hide: Some(gui_hide),
};

unsafe extern "C" fn plugin_get_extension(
    _plugin: *const clap_plugin,
    id: *const c_char,
) -> *const c_void {
    if id.is_null() {
        return ptr::null();
    }
    let cid = unsafe { CStr::from_ptr(id) };
    if cid == CLAP_EXT_AUDIO_PORTS {
        &AUDIO_PORTS_EXT as *const _ as *const c_void
    } else if cid == CLAP_EXT_PARAMS {
        &PARAMS_EXT as *const _ as *const c_void
    } else if cid == CLAP_EXT_STATE {
        &STATE_EXT as *const _ as *const c_void
    } else if cid == CLAP_EXT_GUI {
        &GUI_EXT as *const _ as *const c_void
    } else if cid == CLAP_EXT_TIMER_SUPPORT {
        &TIMER_EXT as *const _ as *const c_void
    } else {
        ptr::null()
    }
}

unsafe extern "C" fn plugin_on_main_thread(_plugin: *const clap_plugin) {}

// --- Factory & Entry ---
unsafe extern "C" fn factory_get_plugin_count(_factory: *const clap_plugin_factory) -> u32 {
    1
}

unsafe extern "C" fn factory_get_plugin_descriptor(
    _factory: *const clap_plugin_factory,
    index: u32,
) -> *const clap_plugin_descriptor {
    if index == 0 { &DESCRIPTOR } else { ptr::null() }
}

unsafe extern "C" fn factory_create_plugin(
    _factory: *const clap_plugin_factory,
    host: *const clap_host,
    plugin_id: *const c_char,
) -> *const clap_plugin {
    if host.is_null() || plugin_id.is_null() {
        return ptr::null();
    }
    let req = unsafe { CStr::from_ptr(plugin_id) };
    let expected = unsafe { CStr::from_ptr(DESCRIPTOR.id) };
    if req != expected {
        return ptr::null();
    }

    let data = Box::into_raw(Box::new(TestSynth::new(host)));
    let plugin = Box::new(clap_plugin {
        desc: &DESCRIPTOR,
        plugin_data: data as *mut c_void,
        init: Some(plugin_init),
        destroy: Some(plugin_destroy),
        activate: Some(plugin_activate),
        deactivate: Some(plugin_deactivate),
        start_processing: Some(plugin_start_processing),
        stop_processing: Some(plugin_stop_processing),
        reset: Some(plugin_reset),
        process: Some(plugin_process),
        get_extension: Some(plugin_get_extension),
        on_main_thread: Some(plugin_on_main_thread),
    });
    Box::into_raw(plugin)
}

static FACTORY: clap_plugin_factory = clap_plugin_factory {
    get_plugin_count: Some(factory_get_plugin_count),
    get_plugin_descriptor: Some(factory_get_plugin_descriptor),
    create_plugin: Some(factory_create_plugin),
};

unsafe extern "C" fn entry_init(_path: *const c_char) -> bool {
    true
}
unsafe extern "C" fn entry_deinit() {}
unsafe extern "C" fn entry_get_factory(factory_id: *const c_char) -> *const c_void {
    if factory_id.is_null() {
        return ptr::null();
    }
    if unsafe { CStr::from_ptr(factory_id) == CLAP_PLUGIN_FACTORY_ID } {
        &FACTORY as *const _ as *const c_void
    } else {
        ptr::null()
    }
}

#[unsafe(no_mangle)]
#[allow(non_upper_case_globals)]
pub static clap_entry: clap_plugin_entry = clap_plugin_entry {
    clap_version: CLAP_VERSION,
    init: Some(entry_init),
    deinit: Some(entry_deinit),
    get_factory: Some(entry_get_factory),
};
