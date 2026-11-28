use std::collections::HashMap;
use std::ffi::{c_char, c_void};
use std::io::{Cursor, Read, Seek, SeekFrom, Write};
use std::os::unix::io::RawFd;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

use host_core::{FdFlags, LoopCommand, TimerId};
use vst3::Steinberg::IBStream_::IStreamSeekMode_;
use vst3::Steinberg::Linux::{
    FileDescriptor, IEventHandler, IEventHandlerTrait, IRunLoop, IRunLoopTrait, ITimerHandler,
    ITimerHandlerTrait, TimerInterval,
};
use vst3::Steinberg::Vst::{
    IComponentHandler, IComponentHandlerTrait, IHostApplication, IHostApplicationTrait, ParamID,
    ParamValue, String128,
};
use vst3::Steinberg::{
    IBStream, IBStreamTrait, IPlugFrame, IPlugFrameTrait, IPlugView, TUID, ViewRect, char8, int32,
    int64, kInvalidArgument, kNotImplemented, kResultFalse, kResultOk, tresult,
};
use vst3::{Class, ComPtr, ComRef};

/// Shared main-thread notification state bridged from COM callbacks to `Vst3Backend`.
pub struct Vst3HostShared {
    pending_commands: Mutex<Vec<LoopCommand>>,
    params_rescan_requested: AtomicBool,
    next_timer_id: AtomicU32,
}

impl Vst3HostShared {
    pub fn new() -> Self {
        Self {
            pending_commands: Mutex::new(Vec::new()),
            params_rescan_requested: AtomicBool::new(false),
            next_timer_id: AtomicU32::new(1),
        }
    }

    pub fn push_command(&self, cmd: LoopCommand) {
        if let Ok(mut q) = self.pending_commands.lock() {
            q.push(cmd);
        }
    }

    pub fn drain_commands(&self) -> Vec<LoopCommand> {
        self.pending_commands
            .lock()
            .map(|mut q| std::mem::take(&mut *q))
            .unwrap_or_default()
    }

    pub fn request_param_rescan(&self) {
        self.params_rescan_requested.store(true, Ordering::Release);
    }

    pub fn take_param_rescan(&self) -> bool {
        self.params_rescan_requested.swap(false, Ordering::AcqRel)
    }

    pub fn next_timer_id(&self) -> TimerId {
        TimerId(self.next_timer_id.fetch_add(1, Ordering::Relaxed))
    }
}

/// Decode a NUL-terminated UTF-16 VST3 `String128` buffer into a Rust `String`.
pub fn string128_to_string(buf: &String128) -> String {
    let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..len])
}

/// Encode a Rust `&str` into a NUL-terminated UTF-16 VST3 `String128` buffer.
pub fn str_to_string128(s: &str) -> String128 {
    let mut out: String128 = [0; 128];
    for (dst, ch) in out.iter_mut().take(127).zip(s.encode_utf16()) {
        *dst = ch as vst3::Steinberg::Vst::TChar;
    }
    out
}

/// Decode a NUL-terminated ASCII/UTF-8 `char8` array into a Rust `String`.
pub fn char8_array_to_string(buf: &[char8]) -> String {
    let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    let bytes: Vec<u8> = buf[..len].iter().map(|&c| c.to_ne_bytes()[0]).collect();
    String::from_utf8_lossy(&bytes).into_owned()
}

/// Format a 16-byte VST3 `TUID` as an uppercase 32-character hex string.
pub fn tuid_to_hex(tuid: &TUID) -> String {
    let mut out = String::with_capacity(32);
    for &b in tuid {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{:02X}", b.to_ne_bytes()[0]);
    }
    out
}

/// Minimal COM `IHostApplication` identifying `pluginchamber` to VST3 plugins.
pub struct HostApplication;

impl Class for HostApplication {
    type Interfaces = (IHostApplication,);
}

impl IHostApplicationTrait for HostApplication {
    unsafe fn getName(&self, name: *mut String128) -> tresult {
        if name.is_null() {
            return kInvalidArgument;
        }
        // SAFETY: Caller guarantees `name` points to a valid writable `String128`.
        unsafe {
            *name = str_to_string128("pluginchamber");
        }
        kResultOk
    }

    unsafe fn createInstance(
        &self,
        _cid: *mut TUID,
        _iid: *mut TUID,
        obj: *mut *mut c_void,
    ) -> tresult {
        if !obj.is_null() {
            // SAFETY: Caller passed a valid out-pointer.
            unsafe {
                *obj = std::ptr::null_mut();
            }
        }
        kNotImplemented
    }
}

/// COM `IComponentHandler` receiving UI/controller edit & restart notifications.
pub struct HostComponentHandler {
    shared: Arc<Vst3HostShared>,
    pending_edits: Mutex<Vec<(ParamID, f64)>>,
}

impl HostComponentHandler {
    pub fn new(shared: Arc<Vst3HostShared>) -> Self {
        Self {
            shared,
            pending_edits: Mutex::new(Vec::new()),
        }
    }

    pub fn drain_edits(&self) -> Vec<(ParamID, f64)> {
        self.pending_edits
            .lock()
            .map(|mut v| std::mem::take(&mut *v))
            .unwrap_or_default()
    }
}

impl Class for HostComponentHandler {
    type Interfaces = (IComponentHandler,);
}

impl IComponentHandlerTrait for HostComponentHandler {
    unsafe fn beginEdit(&self, _id: ParamID) -> tresult {
        kResultOk
    }

    unsafe fn performEdit(&self, id: ParamID, value_normalized: ParamValue) -> tresult {
        if let Ok(mut q) = self.pending_edits.lock() {
            q.push((id, value_normalized));
        }
        kResultOk
    }

    unsafe fn endEdit(&self, _id: ParamID) -> tresult {
        kResultOk
    }

    unsafe fn restartComponent(&self, _flags: int32) -> tresult {
        self.shared.request_param_rescan();
        kResultOk
    }
}

/// In-memory COM `IBStream` used for `IComponent::getState`/`setState` and
/// `IEditController::setComponentState`/`getState`/`setState`.
pub struct MemoryBStream {
    cursor: Mutex<Cursor<Vec<u8>>>,
}

impl MemoryBStream {
    pub fn new(initial: Vec<u8>) -> Self {
        Self {
            cursor: Mutex::new(Cursor::new(initial)),
        }
    }

    pub fn to_vec(&self) -> Vec<u8> {
        self.cursor
            .lock()
            .map(|c| c.get_ref().clone())
            .unwrap_or_default()
    }

    pub fn rewind(&self) {
        if let Ok(mut c) = self.cursor.lock() {
            c.set_position(0);
        }
    }
}

impl Class for MemoryBStream {
    type Interfaces = (IBStream,);
}

impl IBStreamTrait for MemoryBStream {
    unsafe fn read(
        &self,
        buffer: *mut c_void,
        num_bytes: int32,
        num_bytes_read: *mut int32,
    ) -> tresult {
        if num_bytes < 0 || (num_bytes > 0 && buffer.is_null()) {
            return kInvalidArgument;
        }
        let Ok(mut cursor) = self.cursor.lock() else {
            return kResultFalse;
        };
        let slice = if num_bytes == 0 {
            &mut []
        } else {
            // SAFETY: Caller guarantees `buffer` is valid for `num_bytes` writable bytes.
            unsafe { std::slice::from_raw_parts_mut(buffer as *mut u8, num_bytes as usize) }
        };
        let n = cursor.read(slice).unwrap_or(0) as int32;
        if !num_bytes_read.is_null() {
            // SAFETY: Caller passed a valid writable `int32` out-pointer.
            unsafe {
                *num_bytes_read = n;
            }
        }
        kResultOk
    }

    unsafe fn write(
        &self,
        buffer: *mut c_void,
        num_bytes: int32,
        num_bytes_written: *mut int32,
    ) -> tresult {
        if num_bytes < 0 || (num_bytes > 0 && buffer.is_null()) {
            return kInvalidArgument;
        }
        let Ok(mut cursor) = self.cursor.lock() else {
            return kResultFalse;
        };
        let slice = if num_bytes == 0 {
            &[]
        } else {
            // SAFETY: Caller guarantees `buffer` is valid for `num_bytes` readable bytes.
            unsafe { std::slice::from_raw_parts(buffer as *const u8, num_bytes as usize) }
        };
        let n = cursor.write(slice).unwrap_or(0) as int32;
        if !num_bytes_written.is_null() {
            // SAFETY: Caller passed a valid writable `int32` out-pointer.
            unsafe {
                *num_bytes_written = n;
            }
        }
        kResultOk
    }

    unsafe fn seek(&self, pos: int64, mode: int32, result: *mut int64) -> tresult {
        let Ok(mut cursor) = self.cursor.lock() else {
            return kResultFalse;
        };
        let target = match u32::try_from(mode) {
            Ok(IStreamSeekMode_::kIBSeekSet) => {
                if pos < 0 {
                    return kInvalidArgument;
                }
                SeekFrom::Start(pos as u64)
            }
            Ok(IStreamSeekMode_::kIBSeekCur) => SeekFrom::Current(pos),
            Ok(IStreamSeekMode_::kIBSeekEnd) => SeekFrom::End(pos),
            _ => return kInvalidArgument,
        };
        match cursor.seek(target) {
            Ok(new_pos) => {
                if !result.is_null() {
                    // SAFETY: Caller passed a valid writable `int64` out-pointer.
                    unsafe {
                        *result = new_pos as int64;
                    }
                }
                kResultOk
            }
            Err(_) => kResultFalse,
        }
    }

    unsafe fn tell(&self, pos: *mut int64) -> tresult {
        if pos.is_null() {
            return kInvalidArgument;
        }
        let Ok(cursor) = self.cursor.lock() else {
            return kResultFalse;
        };
        // SAFETY: Caller passed a valid writable `int64` out-pointer.
        unsafe {
            *pos = cursor.position() as int64;
        }
        kResultOk
    }
}

/// COM object implementing both `IPlugFrame` and `Steinberg::Linux::IRunLoop`.
///
/// Plugins query `IPlugFrame` for `IRunLoop` to register X11/POSIX file descriptors
/// and periodic GUI timers. All registrations translate into `LoopCommand`s serviced
/// by `x11-driver`'s unified `calloop` event loop.
pub struct HostPlugFrame {
    shared: Arc<Vst3HostShared>,
    fd_handlers: Mutex<HashMap<RawFd, ComPtr<IEventHandler>>>,
    timer_handlers: Mutex<HashMap<TimerId, ComPtr<ITimerHandler>>>,
}

impl HostPlugFrame {
    pub fn new(shared: Arc<Vst3HostShared>) -> Self {
        Self {
            shared,
            fd_handlers: Mutex::new(HashMap::new()),
            timer_handlers: Mutex::new(HashMap::new()),
        }
    }

    pub fn dispatch_fd(&self, fd: RawFd) {
        let handler = self
            .fd_handlers
            .lock()
            .ok()
            .and_then(|map| map.get(&fd).cloned());
        if let Some(h) = handler {
            // SAFETY: `h` is a live, ref-counted `ComPtr<IEventHandler>` invoked on main thread.
            unsafe {
                h.onFDIsSet(fd);
            }
        }
    }

    pub fn dispatch_timer(&self, timer_id: TimerId) {
        let handler = self
            .timer_handlers
            .lock()
            .ok()
            .and_then(|map| map.get(&timer_id).cloned());
        if let Some(h) = handler {
            // SAFETY: `h` is a live, ref-counted `ComPtr<ITimerHandler>` invoked on main thread.
            unsafe {
                h.onTimer();
            }
        }
    }

    /// Release all registered COM FD/timer handler references and emit unregister commands.
    pub fn clear_all(&self) {
        if let Ok(mut fds) = self.fd_handlers.lock() {
            for fd in fds.keys().copied().collect::<Vec<_>>() {
                self.shared.push_command(LoopCommand::UnregisterFd { fd });
            }
            fds.clear();
        }
        if let Ok(mut timers) = self.timer_handlers.lock() {
            for id in timers.keys().copied().collect::<Vec<_>>() {
                self.shared
                    .push_command(LoopCommand::UnregisterTimer { id });
            }
            timers.clear();
        }
    }
}

impl Drop for HostPlugFrame {
    fn drop(&mut self) {
        self.clear_all();
    }
}

impl Class for HostPlugFrame {
    type Interfaces = (IPlugFrame, IRunLoop);
}

impl IPlugFrameTrait for HostPlugFrame {
    unsafe fn resizeView(&self, view: *mut IPlugView, new_size: *mut ViewRect) -> tresult {
        if new_size.is_null() {
            return kInvalidArgument;
        }
        // SAFETY: Caller guarantees `new_size` points to a valid `ViewRect`.
        let rect = unsafe { *new_size };
        let width = (rect.right - rect.left).max(1) as u32;
        let height = (rect.bottom - rect.top).max(1) as u32;
        self.shared
            .push_command(LoopCommand::ResizeParent { width, height });

        // Per VST3 spec, the host notifies `view->onSize(newSize)` to confirm the resize.
        if !view.is_null() {
            // SAFETY: `view` is a borrowed `IPlugView*` valid for the duration of `resizeView`.
            if let Some(v) = unsafe { ComRef::from_raw(view) } {
                let mut confirmed = ViewRect {
                    left: 0,
                    top: 0,
                    right: width as int32,
                    bottom: height as int32,
                };
                // SAFETY: Calling `IPlugView::onSize` on main thread with a valid `ViewRect`.
                unsafe {
                    use vst3::Steinberg::IPlugViewTrait as _;
                    let _ = v.onSize(&mut confirmed);
                }
            }
        }
        kResultOk
    }
}

impl IRunLoopTrait for HostPlugFrame {
    unsafe fn registerEventHandler(
        &self,
        handler: *mut IEventHandler,
        fd: FileDescriptor,
    ) -> tresult {
        // SAFETY: `handler` is a borrowed COM pointer; `to_com_ptr` calls `AddRef`.
        let Some(com_ref) = (unsafe { ComRef::from_raw(handler) }) else {
            return kInvalidArgument;
        };
        let owned = com_ref.to_com_ptr();
        if let Ok(mut map) = self.fd_handlers.lock() {
            map.insert(fd, owned);
        }
        self.shared.push_command(LoopCommand::RegisterFd {
            fd,
            interest: FdFlags {
                read: true,
                write: false,
                error: true,
                hangup: false,
            },
        });
        kResultOk
    }

    unsafe fn unregisterEventHandler(&self, handler: *mut IEventHandler) -> tresult {
        if handler.is_null() {
            return kInvalidArgument;
        }
        let mut removed = Vec::new();
        if let Ok(mut map) = self.fd_handlers.lock() {
            map.retain(|&fd, existing| {
                if existing.as_ptr() == handler {
                    removed.push(fd);
                    false
                } else {
                    true
                }
            });
        }
        for fd in removed {
            self.shared.push_command(LoopCommand::UnregisterFd { fd });
        }
        kResultOk
    }

    unsafe fn registerTimer(
        &self,
        handler: *mut ITimerHandler,
        milliseconds: TimerInterval,
    ) -> tresult {
        // SAFETY: `handler` is a borrowed COM pointer; `to_com_ptr` calls `AddRef`.
        let Some(com_ref) = (unsafe { ComRef::from_raw(handler) }) else {
            return kInvalidArgument;
        };
        let owned = com_ref.to_com_ptr();
        let id = self.shared.next_timer_id();
        let period_ms = (milliseconds.clamp(1, u32::MAX as u64)) as u32;
        if let Ok(mut map) = self.timer_handlers.lock() {
            map.insert(id, owned);
        }
        self.shared
            .push_command(LoopCommand::RegisterTimer { id, period_ms });
        kResultOk
    }

    unsafe fn unregisterTimer(&self, handler: *mut ITimerHandler) -> tresult {
        if handler.is_null() {
            return kInvalidArgument;
        }
        let mut removed = Vec::new();
        if let Ok(mut map) = self.timer_handlers.lock() {
            map.retain(|&id, existing| {
                if existing.as_ptr() == handler {
                    removed.push(id);
                    false
                } else {
                    true
                }
            });
        }
        for id in removed {
            self.shared
                .push_command(LoopCommand::UnregisterTimer { id });
        }
        kResultOk
    }
}

/// Convert a COM interface `Guid` (`[u8; 16]`) to a `FIDString` pointer for `createInstance`.
#[inline]
pub fn guid_as_fid(guid: &[u8; 16]) -> *const c_char {
    guid.as_ptr() as *const c_char
}
