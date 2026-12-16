mod audio_data;
mod com;
mod worker;

use std::collections::HashMap;
use std::ffi::c_void;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use host_core::{
    AudioConfig, FdFlags, GuiSize, HostError, HostEvent, LoopCommand, ParamInfo, ParamValue,
    PluginBackend, PluginDescriptor, PluginFormat, PluginLoader, TimerId, TransportState,
    X11ParentHandle,
};
use libloading::Library;
use vst3::Steinberg::Vst::ParameterInfo_::ParameterFlags_;
use vst3::Steinberg::Vst::{
    BusDirections_, BusInfo, ControllerNumbers_, IAudioProcessor, IAudioProcessorTrait, IComponent,
    IComponentHandler, IComponentTrait, IConnectionPoint, IConnectionPointTrait, IEditController,
    IEditControllerTrait, IHostApplication, IMidiMapping, IMidiMappingTrait, IUnitInfo,
    IUnitInfoTrait, MediaTypes_, ParamID, ParameterInfo, ProcessModes_, ProcessSetup, String128,
    SymbolicSampleSizes_, UnitInfo, ViewType,
};
use vst3::Steinberg::{
    FUnknown, IBStream, IPlugFrame, IPlugView, IPlugViewContentScaleSupport,
    IPlugViewContentScaleSupportTrait, IPlugViewTrait, IPluginBaseTrait, IPluginFactory,
    IPluginFactory2, IPluginFactory2Trait, IPluginFactoryTrait, PClassInfo, PClassInfo2,
    PFactoryInfo, TUID, ViewRect, int16, int32, kPlatformTypeX11EmbedWindowID, kResultOk,
};
use vst3::{ComPtr, ComWrapper, Interface};

use crate::com::{
    HostApplication, HostComponentHandler, HostPlugFrame, MemoryBStream, Vst3HostShared,
    char8_array_to_string, guid_as_fid, str_to_string128, string128_to_string, tuid_to_hex,
};
use crate::worker::{Vst3AudioEvent, Vst3AudioWorker};

const STATE_ENVELOPE_MAGIC: &[u8; 8] = b"PCVST3\0\x01";

type GetPluginFactoryFn = unsafe extern "system" fn() -> *mut IPluginFactory;
#[cfg(target_os = "linux")]
type ModuleEntryFn = unsafe extern "C" fn(*mut c_void) -> bool;
#[cfg(target_os = "linux")]
type ModuleExitFn = unsafe extern "C" fn() -> bool;

/// Owns the dynamically loaded VST3 shared library and invokes `ModuleExit` on drop
/// AFTER all COM interfaces created by the module have already been released.
struct Vst3Module {
    lib: Library,
    #[cfg(target_os = "linux")]
    module_entered: bool,
}

impl Vst3Module {
    fn load(path: &Path) -> Result<Self, HostError> {
        let binary = resolve_vst3_binary_path(path)?;
        // SAFETY: Loading a VST3 shared library binary at the resolved path.
        let lib = unsafe { Library::new(&binary) }.map_err(|e| {
            HostError::LoadFailed(format!("failed to load VST3 {}: {e}", binary.display()))
        })?;

        #[cfg(target_os = "linux")]
        let module_entered = {
            // SAFETY: Calling standard Linux VST3 `ModuleEntry` symbol if exported.
            if let Ok(entry) = unsafe { lib.get::<ModuleEntryFn>(b"ModuleEntry\0") } {
                let ok = unsafe { entry(std::ptr::null_mut()) };
                if !ok {
                    return Err(HostError::LoadFailed(format!(
                        "VST3 ModuleEntry returned false for {}",
                        binary.display()
                    )));
                }
                true
            } else {
                false
            }
        };

        Ok(Self {
            lib,
            #[cfg(target_os = "linux")]
            module_entered,
        })
    }

    fn get_plugin_factory(&self) -> Result<ComPtr<IPluginFactory>, HostError> {
        // SAFETY: Resolving and invoking standard VST3 `GetPluginFactory` C entry point.
        let func = unsafe { self.lib.get::<GetPluginFactoryFn>(b"GetPluginFactory\0") }
            .map_err(|e| HostError::LoadFailed(format!("VST3 missing GetPluginFactory: {e}")))?;
        // SAFETY: `GetPluginFactory` returns an owned `IPluginFactory*` (refcount >= 1) or null.
        let raw = unsafe { func() };
        // SAFETY: `ComPtr::from_raw` adopts the returned refcount without adding an extra ref.
        unsafe { ComPtr::from_raw(raw) }
            .ok_or_else(|| HostError::LoadFailed("VST3 GetPluginFactory returned null".into()))
    }
}

impl Drop for Vst3Module {
    fn drop(&mut self) {
        #[cfg(target_os = "linux")]
        if self.module_entered {
            // SAFETY: Calling `ModuleExit` after all COM pointers from this module were dropped.
            if let Ok(exit) = unsafe { self.lib.get::<ModuleExitFn>(b"ModuleExit\0") } {
                let _ = unsafe { exit() };
            }
        }
    }
}

/// Resolve either a `.vst3` bundle directory or a direct `.so`/`.dylib` binary path.
pub fn resolve_vst3_binary_path(path: &Path) -> Result<PathBuf, HostError> {
    if path.is_file() {
        return Ok(path.to_path_buf());
    }
    if !path.is_dir() {
        return Err(HostError::LoadFailed(format!(
            "VST3 path does not exist: {}",
            path.display()
        )));
    }

    let contents = path.join("Contents");
    // Linux VST3 bundle layout: `<Name>.vst3/Contents/<arch>-linux/<Name>.so`
    #[cfg(target_os = "linux")]
    {
        let arch_dir = match std::env::consts::ARCH {
            "aarch64" => "aarch64-linux",
            "x86_64" => "x86_64-linux",
            other => other,
        };
        let preferred = contents.join(arch_dir);
        if let Some(found) = find_first_with_ext(&preferred, "so") {
            return Ok(found);
        }
        if let Ok(entries) = std::fs::read_dir(&contents) {
            for entry in entries.flatten() {
                let p = entry.path();
                if p.is_dir()
                    && p.file_name()
                        .and_then(|n| n.to_str())
                        .is_some_and(|n| n.ends_with("-linux"))
                    && let Some(found) = find_first_with_ext(&p, "so")
                {
                    return Ok(found);
                }
            }
        }
    }

    // macOS VST3 bundle layout: `<Name>.vst3/Contents/MacOS/<Name>`
    #[cfg(target_os = "macos")]
    {
        let macos_dir = contents.join("MacOS");
        if let Ok(entries) = std::fs::read_dir(&macos_dir) {
            for entry in entries.flatten() {
                let p = entry.path();
                if p.is_file() {
                    return Ok(p);
                }
            }
        }
    }

    Err(HostError::LoadFailed(format!(
        "no loadable VST3 binary found inside bundle {}",
        path.display()
    )))
}

#[cfg(target_os = "linux")]
fn find_first_with_ext(dir: &Path, ext: &str) -> Option<PathBuf> {
    let entries = std::fs::read_dir(dir).ok()?;
    for entry in entries.flatten() {
        let p = entry.path();
        if p.is_file() && p.extension().and_then(|e| e.to_str()) == Some(ext) {
            return Some(p);
        }
    }
    None
}

/// VST3 COM host backend implementing `host_core::PluginBackend`.
///
/// Intentionally `!Send`: lives on the session/main thread where `IEditController`,
/// `IPlugView`, and `Steinberg::Linux::IRunLoop` belong, while `process_block`
/// dispatches synchronously to a dedicated parked `Vst3AudioWorker` thread.
pub struct Vst3Backend {
    // Field drop order is strictly ordered for safe COM teardown before unloading `_module`.
    audio_worker: Option<Vst3AudioWorker>,
    plug_view: Option<ComPtr<IPlugView>>,
    plug_frame: ComWrapper<HostPlugFrame>,
    midi_mapping: Option<ComPtr<IMidiMapping>>,
    controller: ComPtr<IEditController>,
    component: ComPtr<IComponent>,
    component_handler: ComWrapper<HostComponentHandler>,
    _host_app: ComWrapper<HostApplication>,
    _factory: ComPtr<IPluginFactory>,
    _module: Vst3Module,

    shared: Arc<Vst3HostShared>,
    split_controller: bool,
    connected: bool,
    descriptor: PluginDescriptor,
    params_cache: Vec<ParamInfo>,
    param_lookup: HashMap<String, ParamID>,
    midi_cc_map: HashMap<(u8, int16), ParamID>,
    pending_param_changes: Vec<(ParamID, f64)>,
    audio_config: AudioConfig,
    has_event_input: bool,
    gui_size: GuiSize,
    next_note_id: i32,
}

impl Vst3Backend {
    pub fn load(path: &Path, requested_plugin_id: Option<&str>) -> Result<Self, HostError> {
        let module = Vst3Module::load(path)?;
        let factory = module.get_plugin_factory()?;

        let (cid, descriptor) = select_audio_module_class(&factory, requested_plugin_id)?;

        let shared = Arc::new(Vst3HostShared::new());
        let host_app = ComWrapper::new(HostApplication);
        let host_app_unknown = host_app
            .as_com_ref::<IHostApplication>()
            .ok_or_else(|| HostError::LoadFailed("HostApplication COM cast failed".into()))?
            .as_ptr() as *mut FUnknown;

        // Instantiate `IComponent`.
        let mut comp_raw: *mut c_void = std::ptr::null_mut();
        // SAFETY: `cid` and `IComponent::IID` are valid 16-byte IDs; `comp_raw` is valid out-ptr.
        let res = unsafe {
            factory.createInstance(cid.as_ptr(), guid_as_fid(&IComponent::IID), &mut comp_raw)
        };
        if res != kResultOk || comp_raw.is_null() {
            return Err(HostError::LoadFailed(format!(
                "VST3 createInstance(IComponent) failed: {res}"
            )));
        }
        // SAFETY: `createInstance` returns an owned `IComponent*` with refcount >= 1.
        let component = unsafe { ComPtr::from_raw(comp_raw as *mut IComponent) }
            .ok_or_else(|| HostError::LoadFailed("VST3 IComponent pointer was null".into()))?;

        // SAFETY: Initializing `IComponent` on main thread with live `IHostApplication`.
        let init_res = unsafe { component.initialize(host_app_unknown) };
        if init_res != kResultOk {
            return Err(HostError::LoadFailed(format!(
                "VST3 IComponent::initialize failed: {init_res}"
            )));
        }

        // Resolve `IEditController` (single-component OR split-component).
        let (controller, split_controller) = if let Some(ctrl) = component.cast::<IEditController>()
        {
            (ctrl, false)
        } else {
            let mut ctrl_cid: TUID = [0; 16];
            // SAFETY: Querying split controller class ID from initialized `IComponent`.
            let cid_res = unsafe { component.getControllerClassId(&mut ctrl_cid) };
            if cid_res != kResultOk {
                // SAFETY: Clean up `IComponent` on error path.
                unsafe {
                    let _ = component.terminate();
                }
                return Err(HostError::LoadFailed(format!(
                    "VST3 getControllerClassId failed: {cid_res}"
                )));
            }
            let mut ctrl_raw: *mut c_void = std::ptr::null_mut();
            // SAFETY: Instantiating split `IEditController` via plugin factory.
            let c_res = unsafe {
                factory.createInstance(
                    ctrl_cid.as_ptr(),
                    guid_as_fid(&IEditController::IID),
                    &mut ctrl_raw,
                )
            };
            if c_res != kResultOk || ctrl_raw.is_null() {
                // SAFETY: Clean up `IComponent` on error path.
                unsafe {
                    let _ = component.terminate();
                }
                return Err(HostError::LoadFailed(format!(
                    "VST3 createInstance(IEditController) failed: {c_res}"
                )));
            }
            // SAFETY: Adopting owned `IEditController*` returned by `createInstance`.
            let ctrl =
                unsafe { ComPtr::from_raw(ctrl_raw as *mut IEditController) }.ok_or_else(|| {
                    unsafe {
                        let _ = component.terminate();
                    }
                    HostError::LoadFailed("VST3 IEditController pointer was null".into())
                })?;
            // SAFETY: Initializing split `IEditController` on main thread.
            let ci_res = unsafe { ctrl.initialize(host_app_unknown) };
            if ci_res != kResultOk {
                // SAFETY: Clean up `IComponent` on error path.
                unsafe {
                    let _ = component.terminate();
                }
                return Err(HostError::LoadFailed(format!(
                    "VST3 IEditController::initialize failed: {ci_res}"
                )));
            }
            (ctrl, true)
        };

        let component_handler = ComWrapper::new(HostComponentHandler::new(Arc::clone(&shared)));
        if let Some(handler_ref) = component_handler.as_com_ref::<IComponentHandler>() {
            // SAFETY: Installing live `IComponentHandler` on initialized `IEditController`.
            unsafe {
                let _ = controller.setComponentHandler(handler_ref.as_ptr());
            }
        }

        // Connect split component <-> controller via `IConnectionPoint` if both expose it,
        // and sync initial component state into the controller.
        let mut connected = false;
        if split_controller {
            if let (Some(comp_cp), Some(ctrl_cp)) = (
                component.cast::<IConnectionPoint>(),
                controller.cast::<IConnectionPoint>(),
            ) {
                // SAFETY: Connecting component and controller `IConnectionPoint` interfaces.
                unsafe {
                    let r1 = comp_cp.connect(ctrl_cp.as_ptr());
                    let r2 = ctrl_cp.connect(comp_cp.as_ptr());
                    if r1 == kResultOk && r2 == kResultOk {
                        connected = true;
                    }
                }
            }
            let stream = ComWrapper::new(MemoryBStream::new(Vec::new()));
            if let Some(s_ref) = stream.as_com_ref::<IBStream>() {
                // SAFETY: Syncing initial component state to split controller via `MemoryBStream`.
                unsafe {
                    if component.getState(s_ref.as_ptr()) == kResultOk {
                        stream.rewind();
                        let _ = controller.setComponentState(s_ref.as_ptr());
                    }
                }
            }
        }

        let midi_mapping = controller.cast::<IMidiMapping>();
        let plug_frame = ComWrapper::new(HostPlugFrame::new(Arc::clone(&shared)));

        let mut backend = Self {
            audio_worker: None,
            plug_view: None,
            plug_frame,
            midi_mapping,
            controller,
            component,
            component_handler,
            _host_app: host_app,
            _factory: factory,
            _module: module,
            shared,
            split_controller,
            connected,
            descriptor,
            params_cache: Vec::new(),
            param_lookup: HashMap::new(),
            midi_cc_map: HashMap::new(),
            pending_param_changes: Vec::new(),
            audio_config: AudioConfig::default(),
            has_event_input: false,
            gui_size: GuiSize {
                width: 800,
                height: 600,
            },
            next_note_id: 1,
        };

        backend.detect_buses();
        backend.refresh_params();
        backend.cache_midi_mapping();
        Ok(backend)
    }

    fn detect_buses(&mut self) {
        // SAFETY: Querying audio/event bus counts & info on initialized `IComponent`.
        unsafe {
            let in_audio = self.component.getBusCount(
                MediaTypes_::kAudio as int32,
                BusDirections_::kInput as int32,
            );
            let out_audio = self.component.getBusCount(
                MediaTypes_::kAudio as int32,
                BusDirections_::kOutput as int32,
            );
            let in_event = self.component.getBusCount(
                MediaTypes_::kEvent as int32,
                BusDirections_::kInput as int32,
            );

            self.has_event_input = in_event > 0;

            let num_inputs = if in_audio > 0 {
                let mut info: BusInfo = std::mem::zeroed();
                if self.component.getBusInfo(
                    MediaTypes_::kAudio as int32,
                    BusDirections_::kInput as int32,
                    0,
                    &mut info,
                ) == kResultOk
                {
                    info.channelCount.max(0) as usize
                } else {
                    2
                }
            } else {
                0
            };

            let num_outputs = if out_audio > 0 {
                let mut info: BusInfo = std::mem::zeroed();
                if self.component.getBusInfo(
                    MediaTypes_::kAudio as int32,
                    BusDirections_::kOutput as int32,
                    0,
                    &mut info,
                ) == kResultOk
                {
                    info.channelCount.max(1) as usize
                } else {
                    2
                }
            } else {
                2
            };

            self.audio_config.num_inputs = num_inputs;
            self.audio_config.num_outputs = num_outputs;
        }
    }

    fn refresh_params(&mut self) {
        self.params_cache.clear();
        self.param_lookup.clear();

        // Build optional `UnitID -> unit name` map via `IUnitInfo` for module parity with CLAP.
        let mut unit_names: HashMap<int32, String> = HashMap::new();
        if let Some(unit_info) = self.controller.cast::<IUnitInfo>() {
            // SAFETY: Querying `IUnitInfo` on initialized controller on main thread.
            unsafe {
                let u_count = unit_info.getUnitCount().max(0);
                for i in 0..u_count {
                    let mut info: UnitInfo = std::mem::zeroed();
                    if unit_info.getUnitInfo(i, &mut info) == kResultOk {
                        let name = string128_to_string(&info.name);
                        if !name.is_empty() && name != "Root" {
                            unit_names.insert(info.id, name);
                        }
                    }
                }
            }
        }

        // SAFETY: Querying `IEditController` parameter table on main thread.
        unsafe {
            let count = self.controller.getParameterCount().max(0);
            for i in 0..count {
                let mut info: ParameterInfo = std::mem::zeroed();
                if self.controller.getParameterInfo(i, &mut info) != kResultOk {
                    continue;
                }
                let id_str = info.id.to_string();
                let name = string128_to_string(&info.title);
                let module = unit_names.get(&info.unitId).cloned().unwrap_or_default();

                let min_plain = self.controller.normalizedParamToPlain(info.id, 0.0);
                let max_plain = self.controller.normalizedParamToPlain(info.id, 1.0);
                let (min_value, max_value) = if min_plain.is_finite()
                    && max_plain.is_finite()
                    && (max_plain - min_plain).abs() > f64::EPSILON
                {
                    (min_plain.min(max_plain), min_plain.max(max_plain))
                } else {
                    (0.0, 1.0)
                };
                let default_plain = self
                    .controller
                    .normalizedParamToPlain(info.id, info.defaultNormalizedValue);
                let default_value = if default_plain.is_finite() {
                    default_plain
                } else {
                    info.defaultNormalizedValue
                };

                self.param_lookup.insert(id_str.clone(), info.id);
                self.param_lookup.entry(name.clone()).or_insert(info.id);
                self.param_lookup
                    .entry(name.to_ascii_lowercase())
                    .or_insert(info.id);
                if !module.is_empty() {
                    let full = format!("{module}/{name}");
                    self.param_lookup
                        .entry(full.to_ascii_lowercase())
                        .or_insert(info.id);
                }

                let flags = info.flags;
                self.params_cache.push(ParamInfo {
                    id: id_str,
                    name,
                    module,
                    min_value,
                    max_value,
                    default_value,
                    is_automatable: (flags & ParameterFlags_::kCanAutomate) != 0,
                    is_stepped: info.stepCount > 0,
                    is_readonly: (flags & ParameterFlags_::kIsReadOnly) != 0,
                    is_hidden: (flags & ParameterFlags_::kIsHidden) != 0,
                    is_modulatable: (flags & ParameterFlags_::kCanAutomate) != 0,
                });
            }
        }
    }

    fn cache_midi_mapping(&mut self) {
        self.midi_cc_map.clear();
        let Some(mm) = self.midi_mapping.as_ref() else {
            return;
        };
        // Cache standard MIDI CC (0..=127), Channel Pressure (kAfterTouch = 128),
        // and Pitch Bend (kPitchBend = 129) across all 16 MIDI channels so audio-thread
        // MPE & MIDI translation performs zero COM queries.
        for ch in 0u8..16u8 {
            for ctrl in 0..=129i16 {
                let mut param_id: ParamID = 0;
                // SAFETY: Calling `IMidiMapping::getMidiControllerAssignment` on main thread.
                let res =
                    unsafe { mm.getMidiControllerAssignment(0, ch as int16, ctrl, &mut param_id) };
                if res == kResultOk {
                    self.midi_cc_map.insert((ch, ctrl), param_id);
                }
            }
        }
    }

    fn resolve_param_id(&self, param_id: &str) -> Result<ParamID, HostError> {
        if let Some(&id) = self.param_lookup.get(param_id) {
            return Ok(id);
        }
        if let Some(&id) = self.param_lookup.get(&param_id.to_ascii_lowercase()) {
            return Ok(id);
        }
        if let Ok(num) = param_id.parse::<ParamID>() {
            return Ok(num);
        }
        Err(HostError::ParamNotFound(param_id.to_string()))
    }
}

impl Drop for Vst3Backend {
    fn drop(&mut self) {
        let _ = self.gui_close();
        let _ = self.deactivate();

        if self.connected
            && let (Some(comp_cp), Some(ctrl_cp)) = (
                self.component.cast::<IConnectionPoint>(),
                self.controller.cast::<IConnectionPoint>(),
            )
        {
            // SAFETY: Disconnecting previously connected component and controller points.
            unsafe {
                let _ = comp_cp.disconnect(ctrl_cp.as_ptr());
                let _ = ctrl_cp.disconnect(comp_cp.as_ptr());
            }
        }

        // SAFETY: Clearing component handler and terminating controller/component before release.
        unsafe {
            let _ = self.controller.setComponentHandler(std::ptr::null_mut());
            if self.split_controller {
                let _ = self.controller.terminate();
            }
            let _ = self.component.terminate();
        }
    }
}

impl Vst3Backend {
    fn apply_output_param_updates(&self, updates: &[(ParamID, f64)]) {
        for &(vst_id, norm) in updates {
            // SAFETY: Syncing processor-emitted output parameter changes onto the main-thread
            // edit controller per VST3 spec.
            unsafe {
                let _ = self.controller.setParamNormalized(vst_id, norm);
            }
        }
    }
}

impl PluginBackend for Vst3Backend {
    fn descriptor(&self) -> PluginDescriptor {
        self.descriptor.clone()
    }

    fn preferred_audio_config(&self) -> AudioConfig {
        self.audio_config
    }

    fn list_params(&self) -> Vec<ParamInfo> {
        self.params_cache.clone()
    }

    fn param_to_plain(&mut self, param_id: &str, value: ParamValue) -> Result<f64, HostError> {
        let vst_id = self.resolve_param_id(param_id)?;
        Ok(match value {
            ParamValue::Plain(v) => v,
            ParamValue::Normalized(n) => {
                // SAFETY: Calling `IEditController::normalizedParamToPlain` on main thread.
                unsafe {
                    self.controller
                        .normalizedParamToPlain(vst_id, n.clamp(0.0, 1.0))
                }
            }
        })
    }

    fn param_to_normalized(&mut self, param_id: &str, plain: f64) -> Result<f64, HostError> {
        let vst_id = self.resolve_param_id(param_id)?;
        // SAFETY: Calling `IEditController::plainParamToNormalized` on main thread.
        let norm = unsafe { self.controller.plainParamToNormalized(vst_id, plain) };
        Ok(norm.clamp(0.0, 1.0))
    }

    fn get_param_value(&mut self, param_id: &str) -> Result<f64, HostError> {
        let vst_id = self.resolve_param_id(param_id)?;
        // SAFETY: Querying current normalized & plain parameter value on main thread.
        unsafe {
            let norm = self.controller.getParamNormalized(vst_id);
            Ok(self.controller.normalizedParamToPlain(vst_id, norm))
        }
    }

    fn set_param_value(&mut self, param_id: &str, value: f64) -> Result<(), HostError> {
        let vst_id = self.resolve_param_id(param_id)?;
        // SAFETY: Converting plain -> normalized and updating `IEditController` on main thread.
        let norm = unsafe {
            let n = self
                .controller
                .plainParamToNormalized(vst_id, value)
                .clamp(0.0, 1.0);
            let _ = self.controller.setParamNormalized(vst_id, n);
            n
        };
        // Queue for the audio processor too (and flush immediately via a 0-sample block if active).
        if let Some(worker) = self.audio_worker.as_mut() {
            let ev = vec![Vst3AudioEvent::ParamNormalized {
                sample_offset: 0,
                param_id: vst_id,
                value_normalized: norm,
            }];
            let mut out_param_updates = Vec::new();
            if worker
                .process(
                    &[],
                    &mut [],
                    ev,
                    TransportState::default(),
                    &mut out_param_updates,
                )
                .is_ok()
            {
                self.apply_output_param_updates(&out_param_updates);
            }
        } else {
            self.pending_param_changes.push((vst_id, norm));
        }
        Ok(())
    }

    fn format_param_value(&mut self, param_id: &str, value: f64) -> Result<String, HostError> {
        let vst_id = self.resolve_param_id(param_id)?;
        // SAFETY: Calling `IEditController::getParamStringByValue` with valid `String128`.
        unsafe {
            let norm = self
                .controller
                .plainParamToNormalized(vst_id, value)
                .clamp(0.0, 1.0);
            let mut buf: String128 = [0; 128];
            if self
                .controller
                .getParamStringByValue(vst_id, norm, &mut buf)
                == kResultOk
            {
                Ok(string128_to_string(&buf))
            } else {
                Ok(format!("{value:.4}"))
            }
        }
    }

    fn parse_param_text(&mut self, param_id: &str, text: &str) -> Result<f64, HostError> {
        let vst_id = self.resolve_param_id(param_id)?;
        let mut buf = str_to_string128(text);
        let mut norm = 0.0f64;
        // SAFETY: Calling `IEditController::getParamValueByString` with NUL-terminated UTF-16.
        let ok = unsafe {
            self.controller
                .getParamValueByString(vst_id, buf.as_mut_ptr(), &mut norm)
                == kResultOk
        };
        if ok {
            // SAFETY: Converting parsed normalized value to plain on main thread.
            return Ok(unsafe { self.controller.normalizedParamToPlain(vst_id, norm) });
        }
        text.trim()
            .parse::<f64>()
            .map_err(|e| HostError::InvalidArgument(format!("cannot parse '{text}': {e}")))
    }

    fn activate(&mut self, config: AudioConfig) -> Result<(), HostError> {
        if self.audio_worker.is_some() {
            self.deactivate()?;
        }
        self.audio_config = config;

        let processor = self.component.cast::<IAudioProcessor>().ok_or_else(|| {
            HostError::AudioError("VST3 component does not implement IAudioProcessor".into())
        })?;

        let mut setup = ProcessSetup {
            processMode: ProcessModes_::kRealtime as int32,
            symbolicSampleSize: SymbolicSampleSizes_::kSample32 as int32,
            maxSamplesPerBlock: config.block_size.max(1) as int32,
            sampleRate: config.sample_rate,
        };

        // SAFETY: Configuring buses, calling `setupProcessing`, and activating `IComponent`
        // on the main thread before spawning the dedicated audio worker thread.
        unsafe {
            if config.num_inputs > 0 {
                let _ = self.component.activateBus(
                    MediaTypes_::kAudio as int32,
                    BusDirections_::kInput as int32,
                    0,
                    1,
                );
            }
            if config.num_outputs > 0 {
                let _ = self.component.activateBus(
                    MediaTypes_::kAudio as int32,
                    BusDirections_::kOutput as int32,
                    0,
                    1,
                );
            }
            if self.has_event_input {
                let _ = self.component.activateBus(
                    MediaTypes_::kEvent as int32,
                    BusDirections_::kInput as int32,
                    0,
                    1,
                );
            }

            let setup_res = processor.setupProcessing(&mut setup);
            if setup_res != kResultOk {
                return Err(HostError::AudioError(format!(
                    "VST3 IAudioProcessor::setupProcessing failed: {setup_res}"
                )));
            }

            let act_res = self.component.setActive(1);
            if act_res != kResultOk {
                return Err(HostError::AudioError(format!(
                    "VST3 IComponent::setActive(true) failed: {act_res}"
                )));
            }
        }

        let worker = match Vst3AudioWorker::spawn(processor, config) {
            Ok(w) => w,
            Err(e) => {
                // SAFETY: Roll back `setActive(true)` if worker failed to start.
                unsafe {
                    let _ = self.component.setActive(0);
                }
                return Err(e);
            }
        };
        self.audio_worker = Some(worker);
        Ok(())
    }

    fn deactivate(&mut self) -> Result<(), HostError> {
        if let Some(worker) = self.audio_worker.take() {
            worker.shutdown();
            // SAFETY: Audio worker has joined and stopped processing; safe to deactivate on main.
            unsafe {
                let _ = self.component.setActive(0);
            }
        }
        Ok(())
    }

    fn is_active(&self) -> bool {
        self.audio_worker.is_some()
    }

    fn process_block(
        &mut self,
        input: &[&[f32]],
        output: &mut [&mut [f32]],
        events: &[HostEvent],
        transport: TransportState,
    ) -> Result<(), HostError> {
        let mut resolved = Vec::with_capacity(events.len() + self.pending_param_changes.len() + 4);

        // Drain any UI-originated edits from `HostComponentHandler` and queued param changes.
        for (pid, norm) in self.component_handler.drain_edits() {
            resolved.push(Vst3AudioEvent::ParamNormalized {
                sample_offset: 0,
                param_id: pid,
                value_normalized: norm,
            });
        }
        for (pid, norm) in self.pending_param_changes.drain(..) {
            resolved.push(Vst3AudioEvent::ParamNormalized {
                sample_offset: 0,
                param_id: pid,
                value_normalized: norm,
            });
        }

        for ev in events {
            match ev {
                HostEvent::NoteOn {
                    sample_offset,
                    channel,
                    note,
                    velocity,
                    note_id,
                } => {
                    let nid = note_id.unwrap_or_else(|| {
                        let id = self.next_note_id;
                        self.next_note_id = self.next_note_id.wrapping_add(1).max(1);
                        id
                    });
                    resolved.push(Vst3AudioEvent::NoteOn {
                        sample_offset: *sample_offset,
                        channel: *channel,
                        note: *note,
                        velocity: *velocity,
                        note_id: nid,
                    });
                }
                HostEvent::NoteOff {
                    sample_offset,
                    channel,
                    note,
                    velocity,
                    note_id,
                } => {
                    resolved.push(Vst3AudioEvent::NoteOff {
                        sample_offset: *sample_offset,
                        channel: *channel,
                        note: *note,
                        velocity: *velocity,
                        note_id: note_id.unwrap_or(-1),
                    });
                }
                HostEvent::MidiPitchBend {
                    sample_offset,
                    channel,
                    value_bipolar,
                } => {
                    let ctrl = ControllerNumbers_::kPitchBend as int16;
                    if let Some(&param_id) = self.midi_cc_map.get(&(*channel & 0x0f, ctrl)) {
                        let norm = ((value_bipolar.clamp(-1.0, 1.0) + 1.0) * 0.5) as f64;
                        resolved.push(Vst3AudioEvent::ParamNormalized {
                            sample_offset: *sample_offset,
                            param_id,
                            value_normalized: norm,
                        });
                    }
                }
                HostEvent::MidiCc {
                    sample_offset,
                    channel,
                    cc,
                    value,
                } => {
                    if let Some(&param_id) = self.midi_cc_map.get(&(*channel & 0x0f, *cc as int16))
                    {
                        resolved.push(Vst3AudioEvent::ParamNormalized {
                            sample_offset: *sample_offset,
                            param_id,
                            value_normalized: value.clamp(0.0, 1.0) as f64,
                        });
                    }
                }
                HostEvent::ChannelPressure {
                    sample_offset,
                    channel,
                    pressure,
                } => {
                    let ctrl = ControllerNumbers_::kAfterTouch as int16;
                    if let Some(&param_id) = self.midi_cc_map.get(&(*channel & 0x0f, ctrl)) {
                        resolved.push(Vst3AudioEvent::ParamNormalized {
                            sample_offset: *sample_offset,
                            param_id,
                            value_normalized: pressure.clamp(0.0, 1.0) as f64,
                        });
                    }
                }
                HostEvent::NoteExpression {
                    sample_offset,
                    channel,
                    note,
                    note_id,
                    kind,
                    value,
                } => {
                    if matches!(kind, host_core::NoteExprKind::Pressure) {
                        resolved.push(Vst3AudioEvent::PolyPressure {
                            sample_offset: *sample_offset,
                            channel: *channel,
                            note: *note,
                            pressure: (*value as f32).clamp(0.0, 1.0),
                            note_id: note_id.unwrap_or(-1),
                        });
                    } else {
                        resolved.push(Vst3AudioEvent::NoteExpression {
                            sample_offset: *sample_offset,
                            note_id: note_id.unwrap_or(-1),
                            kind: *kind,
                            value: *value,
                        });
                    }
                }
                HostEvent::ParamAutomate {
                    sample_offset,
                    param_id,
                    plain_value,
                } => {
                    if let Ok(vst_id) = self.resolve_param_id(param_id) {
                        // SAFETY: Converting plain -> normalized on main thread before audio handoff.
                        let norm = unsafe {
                            self.controller
                                .plainParamToNormalized(vst_id, *plain_value)
                                .clamp(0.0, 1.0)
                        };
                        // Keep controller synchronized with automated value.
                        // SAFETY: Updating controller normalized value on main thread.
                        unsafe {
                            let _ = self.controller.setParamNormalized(vst_id, norm);
                        }
                        resolved.push(Vst3AudioEvent::ParamNormalized {
                            sample_offset: *sample_offset,
                            param_id: vst_id,
                            value_normalized: norm,
                        });
                    }
                }
            }
        }

        let worker = self
            .audio_worker
            .as_mut()
            .ok_or_else(|| HostError::AudioError("VST3 audio worker is not active".into()))?;
        let mut out_param_updates = Vec::new();
        worker.process(input, output, resolved, transport, &mut out_param_updates)?;
        self.apply_output_param_updates(&out_param_updates);
        Ok(())
    }

    fn save_state(&mut self) -> Result<Vec<u8>, HostError> {
        let comp_stream = ComWrapper::new(MemoryBStream::new(Vec::new()));
        let comp_ref = comp_stream
            .as_com_ref::<IBStream>()
            .ok_or_else(|| HostError::StateError("failed to get IBStream ref".into()))?;
        // SAFETY: Calling `IComponent::getState` with a valid `MemoryBStream`.
        let comp_res = unsafe { self.component.getState(comp_ref.as_ptr()) };
        if comp_res != kResultOk {
            return Err(HostError::StateError(format!(
                "VST3 IComponent::getState failed: {comp_res}"
            )));
        }
        let comp_bytes = comp_stream.to_vec();

        let ctrl_bytes = if self.split_controller {
            let ctrl_stream = ComWrapper::new(MemoryBStream::new(Vec::new()));
            if let Some(ctrl_ref) = ctrl_stream.as_com_ref::<IBStream>() {
                // SAFETY: Calling optional `IEditController::getState` on split controller.
                if unsafe { self.controller.getState(ctrl_ref.as_ptr()) } == kResultOk {
                    ctrl_stream.to_vec()
                } else {
                    Vec::new()
                }
            } else {
                Vec::new()
            }
        } else {
            Vec::new()
        };

        let mut out = Vec::with_capacity(16 + comp_bytes.len() + ctrl_bytes.len());
        out.extend_from_slice(STATE_ENVELOPE_MAGIC);
        out.extend_from_slice(&(comp_bytes.len() as u32).to_le_bytes());
        out.extend_from_slice(&comp_bytes);
        out.extend_from_slice(&(ctrl_bytes.len() as u32).to_le_bytes());
        out.extend_from_slice(&ctrl_bytes);
        Ok(out)
    }

    fn load_state(&mut self, bytes: &[u8]) -> Result<(), HostError> {
        let (comp_slice, ctrl_slice) = if bytes.starts_with(STATE_ENVELOPE_MAGIC)
            && bytes.len() >= 16
        {
            let comp_len = u32::from_le_bytes(bytes[8..12].try_into().unwrap()) as usize;
            let comp_end = 12usize
                .checked_add(comp_len)
                .ok_or_else(|| HostError::StateError("VST3 state envelope overflow".into()))?;
            let ctrl_start = comp_end
                .checked_add(4)
                .filter(|&end| end <= bytes.len())
                .ok_or_else(|| HostError::StateError("truncated VST3 state envelope".into()))?;
            let ctrl_len =
                u32::from_le_bytes(bytes[comp_end..ctrl_start].try_into().unwrap()) as usize;
            let ctrl_end = ctrl_start
                .checked_add(ctrl_len)
                .filter(|&end| end <= bytes.len())
                .ok_or_else(|| HostError::StateError("truncated VST3 controller state".into()))?;
            (&bytes[12..comp_end], Some(&bytes[ctrl_start..ctrl_end]))
        } else {
            (bytes, None)
        };

        let comp_stream = ComWrapper::new(MemoryBStream::new(comp_slice.to_vec()));
        let comp_ref = comp_stream
            .as_com_ref::<IBStream>()
            .ok_or_else(|| HostError::StateError("failed to get IBStream ref".into()))?;
        // SAFETY: Calling `IComponent::setState` and `IEditController::setComponentState`.
        unsafe {
            let res = self.component.setState(comp_ref.as_ptr());
            if res != kResultOk {
                return Err(HostError::StateError(format!(
                    "VST3 IComponent::setState failed: {res}"
                )));
            }
            comp_stream.rewind();
            let _ = self.controller.setComponentState(comp_ref.as_ptr());
        }

        if let Some(ctrl_bytes) = ctrl_slice
            && !ctrl_bytes.is_empty()
        {
            let ctrl_stream = ComWrapper::new(MemoryBStream::new(ctrl_bytes.to_vec()));
            if let Some(ctrl_ref) = ctrl_stream.as_com_ref::<IBStream>() {
                // SAFETY: Calling `IEditController::setState` with saved controller bytes.
                unsafe {
                    let _ = self.controller.setState(ctrl_ref.as_ptr());
                }
            }
        }

        // Proactively refresh parameter cache after `load_state` (matching CLAP parity).
        self.refresh_params();
        Ok(())
    }

    fn gui_open(&mut self, parent: X11ParentHandle, scale: f64) -> Result<GuiSize, HostError> {
        // SAFETY: Calling `IEditController::createView(kEditor)` on main thread.
        let raw_view = unsafe { self.controller.createView(ViewType::kEditor) };
        // SAFETY: Adopting owned `IPlugView*` returned by `createView`.
        let view = unsafe { ComPtr::from_raw(raw_view) }.ok_or_else(|| {
            HostError::Unsupported("VST3 plugin returned null IPlugView for editor".into())
        })?;

        // SAFETY: Checking X11 embed support before attaching.
        let supported = unsafe { view.isPlatformTypeSupported(kPlatformTypeX11EmbedWindowID) };
        if supported != kResultOk {
            return Err(HostError::Unsupported(format!(
                "VST3 plugin does not support X11EmbedWindowID (result={supported})"
            )));
        }

        // Attach our `IPlugFrame` + `Steinberg::Linux::IRunLoop` COM frame BEFORE `attached()`.
        if let Some(frame_ref) = self.plug_frame.as_com_ref::<IPlugFrame>() {
            // SAFETY: `self.plug_frame` outlives `view` and implements both `IPlugFrame` & `IRunLoop`.
            unsafe {
                let _ = view.setFrame(frame_ref.as_ptr());
            }
        }

        if let Some(scale_ext) = view.cast::<IPlugViewContentScaleSupport>() {
            // SAFETY: Setting content scale factor before querying size / attaching.
            unsafe {
                let _ = scale_ext.setContentScaleFactor(scale as f32);
            }
        }

        let mut rect = ViewRect {
            left: 0,
            top: 0,
            right: 800,
            bottom: 600,
        };
        // SAFETY: Querying preferred initial size from `IPlugView`.
        unsafe {
            let _ = view.getSize(&mut rect);
        }

        let parent_ptr = parent.window_id as usize as *mut c_void;
        // SAFETY: `parent.window_id` is a valid mapped X11 window owned by `X11Driver` until `gui_close()`.
        let att_res = unsafe { view.attached(parent_ptr, kPlatformTypeX11EmbedWindowID) };
        if att_res != kResultOk {
            // SAFETY: Detach frame on error path before dropping `view`.
            unsafe {
                let _ = view.setFrame(std::ptr::null_mut());
            }
            self.plug_frame.clear_all();
            return Err(HostError::GuiError(format!(
                "VST3 IPlugView::attached(X11EmbedWindowID) failed: {att_res}"
            )));
        }

        // Re-query size after attach in case the plugin adjusted dimensions during attach.
        // SAFETY: Valid `ViewRect` out-pointer on main thread.
        unsafe {
            let _ = view.getSize(&mut rect);
        }
        let size = GuiSize {
            width: (rect.right - rect.left).max(1) as u32,
            height: (rect.bottom - rect.top).max(1) as u32,
        };
        self.gui_size = size;
        self.plug_view = Some(view);
        Ok(size)
    }

    fn gui_resize(&mut self, width: u32, height: u32) -> Result<GuiSize, HostError> {
        let view = self
            .plug_view
            .as_ref()
            .ok_or_else(|| HostError::GuiError("VST3 GUI is not open".into()))?;

        let mut rect = ViewRect {
            left: 0,
            top: 0,
            right: width as int32,
            bottom: height as int32,
        };
        // SAFETY: Calling `checkSizeConstraint` and `onSize` on live `IPlugView` on main thread.
        unsafe {
            let _ = view.checkSizeConstraint(&mut rect);
            let res = view.onSize(&mut rect);
            if res != kResultOk {
                return Err(HostError::GuiError(format!(
                    "VST3 IPlugView::onSize failed: {res}"
                )));
            }
        }
        let size = GuiSize {
            width: (rect.right - rect.left).max(1) as u32,
            height: (rect.bottom - rect.top).max(1) as u32,
        };
        self.gui_size = size;
        Ok(size)
    }

    fn gui_close(&mut self) -> Result<(), HostError> {
        let mut result = Ok(());
        if let Some(view) = self.plug_view.take() {
            // SAFETY: The view and frame remain live on the main thread through both calls.
            let removed = unsafe {
                let removed = view.removed();
                let _ = view.setFrame(std::ptr::null_mut());
                removed
            };
            if removed != kResultOk {
                result = Err(HostError::GuiError(format!(
                    "IPlugView::removed failed ({removed})"
                )));
            }
        }
        self.plug_frame.clear_all();
        result
    }

    fn poll_main_thread(&mut self) -> Vec<LoopCommand> {
        if self.shared.take_param_rescan() {
            self.refresh_params();
        }
        self.shared.drain_commands()
    }

    fn on_timer(&mut self, timer_id: TimerId) {
        self.plug_frame.dispatch_timer(timer_id);
    }

    fn on_fd(&mut self, fd: i32, _flags: FdFlags) {
        self.plug_frame.dispatch_fd(fd);
    }
}

fn select_audio_module_class(
    factory: &ComPtr<IPluginFactory>,
    requested_plugin_id: Option<&str>,
) -> Result<(TUID, PluginDescriptor), HostError> {
    let factory2 = factory.cast::<IPluginFactory2>();

    let mut factory_vendor = String::new();
    // SAFETY: Querying `IPluginFactory::getFactoryInfo` with zeroed struct.
    unsafe {
        let mut finfo: PFactoryInfo = std::mem::zeroed();
        if factory.getFactoryInfo(&mut finfo) == kResultOk {
            factory_vendor = char8_array_to_string(&finfo.vendor);
        }
    }

    // SAFETY: Querying class count from valid `IPluginFactory`.
    let count = unsafe { factory.countClasses().max(0) };
    let mut candidates: Vec<(TUID, PluginDescriptor)> = Vec::new();

    for i in 0..count {
        if let Some(f2) = factory2.as_ref() {
            // SAFETY: Querying `PClassInfo2` via `IPluginFactory2`.
            let mut info: PClassInfo2 = unsafe { std::mem::zeroed() };
            if unsafe { f2.getClassInfo2(i, &mut info) } == kResultOk {
                let category = char8_array_to_string(&info.category);
                if category != "Audio Module Class" {
                    continue;
                }
                let cid_hex = tuid_to_hex(&info.cid);
                let name = char8_array_to_string(&info.name);
                let vendor_raw = char8_array_to_string(&info.vendor);
                let vendor = if vendor_raw.is_empty() {
                    factory_vendor.clone()
                } else {
                    vendor_raw
                };
                let version = char8_array_to_string(&info.version);
                let subcats = char8_array_to_string(&info.subCategories);
                let features: Vec<String> = subcats
                    .split('|')
                    .filter(|s| !s.is_empty())
                    .map(String::from)
                    .collect();
                candidates.push((
                    info.cid,
                    PluginDescriptor {
                        id: cid_hex,
                        name,
                        vendor,
                        version,
                        format: PluginFormat::Vst3,
                        description: subcats,
                        features,
                    },
                ));
                continue;
            }
        }

        // Fallback to `IPluginFactory::getClassInfo`.
        // SAFETY: Querying `PClassInfo` from valid `IPluginFactory`.
        let mut info: PClassInfo = unsafe { std::mem::zeroed() };
        if unsafe { factory.getClassInfo(i, &mut info) } == kResultOk {
            let category = char8_array_to_string(&info.category);
            if category != "Audio Module Class" {
                continue;
            }
            candidates.push((
                info.cid,
                PluginDescriptor {
                    id: tuid_to_hex(&info.cid),
                    name: char8_array_to_string(&info.name),
                    vendor: factory_vendor.clone(),
                    version: String::new(),
                    format: PluginFormat::Vst3,
                    description: String::new(),
                    features: Vec::new(),
                },
            ));
        }
    }

    if candidates.is_empty() {
        return Err(HostError::LoadFailed(
            "VST3 factory contains no 'Audio Module Class' components".into(),
        ));
    }

    if let Some(req) = requested_plugin_id {
        let req_low = req.to_ascii_lowercase();
        candidates
            .into_iter()
            .find(|(_, d)| d.id.eq_ignore_ascii_case(req) || d.name.to_ascii_lowercase() == req_low)
            .ok_or_else(|| {
                HostError::LoadFailed(format!("VST3 plugin id/name '{req}' not found in factory"))
            })
    } else {
        Ok(candidates.remove(0))
    }
}

pub struct Vst3PluginLoader;

impl PluginLoader for Vst3PluginLoader {
    fn load(
        &self,
        path: &Path,
        plugin_id: Option<&str>,
    ) -> Result<Box<dyn PluginBackend>, HostError> {
        let backend = Vst3Backend::load(path, plugin_id)?;
        Ok(Box::new(backend))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use vst3::Steinberg::IBStream_::IStreamSeekMode_;
    use vst3::Steinberg::IBStreamTrait;
    use vst3::Steinberg::Linux::{
        FileDescriptor, IEventHandler, IEventHandlerTrait, IRunLoop, IRunLoopTrait, ITimerHandler,
        ITimerHandlerTrait,
    };
    use vst3::Steinberg::Vst::{IEventListTrait, IParamValueQueueTrait, IParameterChangesTrait};
    use vst3::{Class, ComRef};

    struct CountingHandler {
        ticks: Arc<AtomicUsize>,
        last_fd: Arc<AtomicUsize>,
    }

    impl Class for CountingHandler {
        type Interfaces = (ITimerHandler, IEventHandler);
    }

    impl ITimerHandlerTrait for CountingHandler {
        unsafe fn onTimer(&self) {
            self.ticks.fetch_add(1, Ordering::Relaxed);
        }
    }

    impl IEventHandlerTrait for CountingHandler {
        unsafe fn onFDIsSet(&self, fd: FileDescriptor) {
            self.last_fd.store(fd as usize, Ordering::Relaxed);
        }
    }

    #[test]
    fn test_memory_bstream_roundtrip_and_seek() {
        let stream = ComWrapper::new(MemoryBStream::new(Vec::new()));
        let ib = stream.to_com_ptr::<IBStream>().unwrap();
        let payload = b"vst3-state-payload-1234";
        let mut written = 0i32;
        // SAFETY: Valid payload and out-pointer.
        let res = unsafe {
            ib.write(
                payload.as_ptr() as *mut c_void,
                payload.len() as i32,
                &mut written,
            )
        };
        assert_eq!(res, kResultOk);
        assert_eq!(written as usize, payload.len());

        let mut pos = -1i64;
        // SAFETY: Seeking back to start on valid `MemoryBStream`.
        assert_eq!(
            unsafe { ib.seek(0, IStreamSeekMode_::kIBSeekSet as i32, &mut pos) },
            kResultOk
        );
        assert_eq!(pos, 0);

        let mut read_buf = vec![0u8; payload.len()];
        let mut read_n = 0i32;
        // SAFETY: Valid destination slice and out-pointer.
        assert_eq!(
            unsafe {
                ib.read(
                    read_buf.as_mut_ptr() as *mut c_void,
                    read_buf.len() as i32,
                    &mut read_n,
                )
            },
            kResultOk
        );
        assert_eq!(read_n as usize, payload.len());
        assert_eq!(&read_buf, payload);
    }

    #[test]
    fn test_plug_frame_irunloop_timer_and_fd_lifecycle() {
        let shared = Arc::new(Vst3HostShared::new());
        let frame = ComWrapper::new(HostPlugFrame::new(Arc::clone(&shared)));
        // Verify `IPlugFrame` can be cast via COM `QueryInterface` to `Steinberg::Linux::IRunLoop`.
        let plug_frame = frame.to_com_ptr::<IPlugFrame>().unwrap();
        let run_loop = plug_frame
            .cast::<IRunLoop>()
            .expect("IPlugFrame must expose Steinberg::Linux::IRunLoop");

        let ticks = Arc::new(AtomicUsize::new(0));
        let last_fd = Arc::new(AtomicUsize::new(0));
        let handler = ComWrapper::new(CountingHandler {
            ticks: Arc::clone(&ticks),
            last_fd: Arc::clone(&last_fd),
        });
        let timer_ref = handler.as_com_ref::<ITimerHandler>().unwrap();
        let fd_ref = handler.as_com_ref::<IEventHandler>().unwrap();

        // SAFETY: Registering valid COM handlers with `IRunLoop`.
        unsafe {
            assert_eq!(run_loop.registerTimer(timer_ref.as_ptr(), 16), kResultOk);
            assert_eq!(
                run_loop.registerEventHandler(fd_ref.as_ptr(), 42),
                kResultOk
            );
        }

        let cmds = shared.drain_commands();
        assert_eq!(cmds.len(), 2);
        let timer_id = match cmds[0] {
            LoopCommand::RegisterTimer { id, period_ms } => {
                assert_eq!(period_ms, 16);
                id
            }
            ref other => panic!("expected RegisterTimer, got {other:?}"),
        };
        assert!(matches!(cmds[1], LoopCommand::RegisterFd { fd: 42, .. }));

        frame.dispatch_timer(timer_id);
        frame.dispatch_fd(42);
        assert_eq!(ticks.load(Ordering::Relaxed), 1);
        assert_eq!(last_fd.load(Ordering::Relaxed), 42);

        // SAFETY: Unregistering previously registered COM handlers.
        unsafe {
            assert_eq!(run_loop.unregisterTimer(timer_ref.as_ptr()), kResultOk);
            assert_eq!(run_loop.unregisterEventHandler(fd_ref.as_ptr()), kResultOk);
        }
        let unreg = shared.drain_commands();
        assert!(unreg.contains(&LoopCommand::UnregisterTimer { id: timer_id }));
        assert!(unreg.contains(&LoopCommand::UnregisterFd { fd: 42 }));
    }

    #[test]
    fn test_zero_alloc_param_changes_and_event_list() {
        let params = ComWrapper::new(audio_data::Vst3ParameterChanges::new());
        let events = ComWrapper::new(audio_data::Vst3EventList::new());

        // SAFETY: Single-threaded test simulating audio worker block usage.
        unsafe {
            params.clear();
            params.add_param_point(101, 0, 0.25);
            params.add_param_point(101, 64, 0.75);
            params.add_param_point(202, 16, 1.0);
            assert_eq!(params.getParameterCount(), 2);

            let q0 = ComRef::from_raw(params.getParameterData(0)).unwrap();
            assert_eq!(q0.getParameterId(), 101);
            assert_eq!(q0.getPointCount(), 2);
            let mut off = 0;
            let mut val = 0.0;
            assert_eq!(q0.getPoint(1, &mut off, &mut val), kResultOk);
            assert_eq!(off, 64);
            assert!((val - 0.75).abs() < 1e-12);

            events.clear();
            assert_eq!(events.getEventCount(), 0);
        }
    }

    #[test]
    fn test_string128_utf16_roundtrip() {
        let encoded = str_to_string128("Oscillators 1 — Cutoff");
        assert_eq!(string128_to_string(&encoded), "Oscillators 1 — Cutoff");
    }
}
