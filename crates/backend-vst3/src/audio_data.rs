use std::cell::UnsafeCell;

use vst3::Steinberg::Vst::{
    Event, IEventList, IEventListTrait, IParamValueQueue, IParamValueQueueTrait, IParameterChanges,
    IParameterChangesTrait, ParamID, ParamValue,
};
use vst3::Steinberg::{int32, kInvalidArgument, kResultFalse, kResultOk, tresult};
use vst3::{Class, ComWrapper};

const MAX_PARAM_QUEUES: usize = 128;
const MAX_POINTS_PER_QUEUE: usize = 64;
const MAX_EVENTS_PER_BLOCK: usize = 256;

struct ParamQueueInner {
    param_id: ParamID,
    points: Vec<(int32, ParamValue)>,
}

/// Pre-allocated COM `IParamValueQueue` owned exclusively by the audio worker thread.
/// Reused across process blocks with zero heap allocations inside `process()`.
pub struct Vst3ParamValueQueue {
    inner: UnsafeCell<ParamQueueInner>,
}

// SAFETY: `Vst3ParamValueQueue` is owned exclusively by `Vst3AudioWorker`'s single
// audio thread and is never accessed concurrently from multiple threads.
unsafe impl Send for Vst3ParamValueQueue {}
// SAFETY: Same single-thread confinement invariant on the audio worker thread.
unsafe impl Sync for Vst3ParamValueQueue {}

impl Vst3ParamValueQueue {
    pub fn new() -> Self {
        Self {
            inner: UnsafeCell::new(ParamQueueInner {
                param_id: 0,
                points: Vec::with_capacity(MAX_POINTS_PER_QUEUE),
            }),
        }
    }

    /// Reset this queue for a new `param_id` without freeing capacity.
    ///
    /// # Safety
    /// Must only be called on the audio thread when no plugin is concurrently reading the queue.
    pub unsafe fn reset(&self, param_id: ParamID) {
        // SAFETY: Audio-thread exclusive access upheld by caller.
        let inner = unsafe { &mut *self.inner.get() };
        inner.param_id = param_id;
        inner.points.clear();
    }

    /// Append a point if pre-allocated capacity allows (never allocates on the audio thread).
    ///
    /// # Safety
    /// Must only be called on the audio thread.
    pub unsafe fn push_no_alloc(&self, sample_offset: int32, value: ParamValue) -> Option<int32> {
        // SAFETY: Audio-thread exclusive access upheld by caller.
        let inner = unsafe { &mut *self.inner.get() };
        if inner.points.len() >= inner.points.capacity() {
            return None;
        }
        let idx = inner.points.len() as int32;
        inner.points.push((sample_offset, value));
        Some(idx)
    }

    /// Read all points accumulated in this queue (used for draining output parameter changes).
    ///
    /// # Safety
    /// Must only be called on the audio thread after `process()` returns.
    pub unsafe fn snapshot(&self) -> (ParamID, Option<ParamValue>) {
        // SAFETY: Audio-thread exclusive access upheld by caller.
        let inner = unsafe { &*self.inner.get() };
        (inner.param_id, inner.points.last().map(|&(_, v)| v))
    }
}

impl Class for Vst3ParamValueQueue {
    type Interfaces = (IParamValueQueue,);
}

impl IParamValueQueueTrait for Vst3ParamValueQueue {
    unsafe fn getParameterId(&self) -> ParamID {
        // SAFETY: Single-threaded access during `process()`.
        unsafe { (*self.inner.get()).param_id }
    }

    unsafe fn getPointCount(&self) -> int32 {
        // SAFETY: Single-threaded access during `process()`.
        unsafe { (*self.inner.get()).points.len() as int32 }
    }

    unsafe fn getPoint(
        &self,
        index: int32,
        sample_offset: *mut int32,
        value: *mut ParamValue,
    ) -> tresult {
        if index < 0 || sample_offset.is_null() || value.is_null() {
            return kInvalidArgument;
        }
        // SAFETY: Single-threaded access during `process()`.
        let inner = unsafe { &*self.inner.get() };
        let Some(&(off, val)) = inner.points.get(index as usize) else {
            return kInvalidArgument;
        };
        // SAFETY: Caller passed valid writable out-pointers.
        unsafe {
            *sample_offset = off;
            *value = val;
        }
        kResultOk
    }

    unsafe fn addPoint(
        &self,
        sample_offset: int32,
        value: ParamValue,
        index: *mut int32,
    ) -> tresult {
        // SAFETY: Single-threaded access during `process()`.
        let Some(idx) = (unsafe { self.push_no_alloc(sample_offset, value) }) else {
            return kResultFalse;
        };
        if !index.is_null() {
            // SAFETY: Caller passed a valid writable out-pointer.
            unsafe {
                *index = idx;
            }
        }
        kResultOk
    }
}

struct ParamChangesInner {
    active_count: usize,
    queues: Vec<ComWrapper<Vst3ParamValueQueue>>,
}

/// Pre-allocated pool of COM `IParamValueQueue`s implementing `IParameterChanges`.
/// Guarantees zero heap allocations during `IAudioProcessor::process()`.
pub struct Vst3ParameterChanges {
    inner: UnsafeCell<ParamChangesInner>,
}

// SAFETY: Owned exclusively by `Vst3AudioWorker`'s single audio thread.
unsafe impl Send for Vst3ParameterChanges {}
// SAFETY: Same single-thread confinement invariant.
unsafe impl Sync for Vst3ParameterChanges {}

impl Vst3ParameterChanges {
    pub fn new() -> Self {
        let mut queues = Vec::with_capacity(MAX_PARAM_QUEUES);
        for _ in 0..MAX_PARAM_QUEUES {
            queues.push(ComWrapper::new(Vst3ParamValueQueue::new()));
        }
        Self {
            inner: UnsafeCell::new(ParamChangesInner {
                active_count: 0,
                queues,
            }),
        }
    }

    /// Clear active queues for the next block without deallocating.
    ///
    /// # Safety
    /// Must only be called on the audio thread outside `process()`.
    pub unsafe fn clear(&self) {
        // SAFETY: Audio-thread exclusive access upheld by caller.
        let inner = unsafe { &mut *self.inner.get() };
        inner.active_count = 0;
    }

    /// Add a parameter point to the queue for `param_id` with zero allocations.
    ///
    /// # Safety
    /// Must only be called on the audio thread.
    pub unsafe fn add_param_point(
        &self,
        param_id: ParamID,
        sample_offset: int32,
        value_normalized: ParamValue,
    ) {
        // SAFETY: Audio-thread exclusive access upheld by caller.
        let inner = unsafe { &mut *self.inner.get() };
        for q in inner.queues.iter().take(inner.active_count) {
            // SAFETY: `q` is exclusively accessed on the audio thread.
            if unsafe { q.getParameterId() } == param_id {
                let _ = unsafe { q.push_no_alloc(sample_offset, value_normalized) };
                return;
            }
        }
        if inner.active_count < inner.queues.len() {
            let q = &inner.queues[inner.active_count];
            inner.active_count += 1;
            // SAFETY: `q` is newly activated for this block on the audio thread.
            unsafe {
                q.reset(param_id);
                let _ = q.push_no_alloc(sample_offset, value_normalized);
            }
        }
    }

    /// Drain output parameter changes written by the plugin during `process()`.
    ///
    /// # Safety
    /// Must only be called on the audio thread after `process()` returns.
    pub unsafe fn collect_latest(&self, out: &mut Vec<(ParamID, ParamValue)>) {
        out.clear();
        // SAFETY: Audio-thread exclusive access upheld by caller.
        let inner = unsafe { &*self.inner.get() };
        for q in inner.queues.iter().take(inner.active_count) {
            // SAFETY: Audio-thread exclusive access upheld by caller.
            let (id, val) = unsafe { q.snapshot() };
            if let Some(v) = val {
                out.push((id, v));
            }
        }
    }
}

impl Class for Vst3ParameterChanges {
    type Interfaces = (IParameterChanges,);
}

impl IParameterChangesTrait for Vst3ParameterChanges {
    unsafe fn getParameterCount(&self) -> int32 {
        // SAFETY: Single-threaded access during `process()`.
        unsafe { (*self.inner.get()).active_count as int32 }
    }

    unsafe fn getParameterData(&self, index: int32) -> *mut IParamValueQueue {
        if index < 0 {
            return std::ptr::null_mut();
        }
        // SAFETY: Single-threaded access during `process()`.
        let inner = unsafe { &*self.inner.get() };
        let idx = index as usize;
        if idx >= inner.active_count {
            return std::ptr::null_mut();
        }
        // Per VST3 spec, `getParameterData` returns a non-owning raw pointer valid for `process()`.
        inner.queues[idx]
            .as_com_ref::<IParamValueQueue>()
            .map(|r| r.as_ptr())
            .unwrap_or(std::ptr::null_mut())
    }

    unsafe fn addParameterData(
        &self,
        id: *const ParamID,
        index: *mut int32,
    ) -> *mut IParamValueQueue {
        if id.is_null() {
            return std::ptr::null_mut();
        }
        // SAFETY: Caller passed a valid readable `ParamID` pointer.
        let param_id = unsafe { *id };
        // SAFETY: Single-threaded access during `process()`.
        let inner = unsafe { &mut *self.inner.get() };
        for (i, q) in inner.queues.iter().enumerate().take(inner.active_count) {
            // SAFETY: Single-threaded access during `process()`.
            if unsafe { q.getParameterId() } == param_id {
                if !index.is_null() {
                    // SAFETY: Caller passed a valid writable out-pointer.
                    unsafe {
                        *index = i as int32;
                    }
                }
                return q
                    .as_com_ref::<IParamValueQueue>()
                    .map(|r| r.as_ptr())
                    .unwrap_or(std::ptr::null_mut());
            }
        }
        if inner.active_count >= inner.queues.len() {
            return std::ptr::null_mut();
        }
        let slot = inner.active_count;
        inner.active_count += 1;
        let q = &inner.queues[slot];
        // SAFETY: Single-threaded access during `process()`.
        unsafe {
            q.reset(param_id);
        }
        if !index.is_null() {
            // SAFETY: Caller passed a valid writable out-pointer.
            unsafe {
                *index = slot as int32;
            }
        }
        q.as_com_ref::<IParamValueQueue>()
            .map(|r| r.as_ptr())
            .unwrap_or(std::ptr::null_mut())
    }
}

/// Pre-allocated COM `IEventList` reused across audio blocks with zero allocations.
pub struct Vst3EventList {
    events: UnsafeCell<Vec<Event>>,
}

// SAFETY: Owned exclusively by `Vst3AudioWorker`'s single audio thread.
unsafe impl Send for Vst3EventList {}
// SAFETY: Same single-thread confinement invariant.
unsafe impl Sync for Vst3EventList {}

impl Vst3EventList {
    pub fn new() -> Self {
        Self {
            events: UnsafeCell::new(Vec::with_capacity(MAX_EVENTS_PER_BLOCK)),
        }
    }

    /// Clear events for the next block without freeing capacity.
    ///
    /// # Safety
    /// Must only be called on the audio thread outside `process()`.
    pub unsafe fn clear(&self) {
        // SAFETY: Audio-thread exclusive access upheld by caller.
        unsafe {
            (*self.events.get()).clear();
        }
    }

    /// Append an event if pre-allocated capacity allows (zero allocations).
    ///
    /// # Safety
    /// Must only be called on the audio thread.
    pub unsafe fn push_no_alloc(&self, ev: Event) -> bool {
        // SAFETY: Audio-thread exclusive access upheld by caller.
        let vec = unsafe { &mut *self.events.get() };
        if vec.len() >= vec.capacity() {
            return false;
        }
        vec.push(ev);
        true
    }
}

impl Class for Vst3EventList {
    type Interfaces = (IEventList,);
}

impl IEventListTrait for Vst3EventList {
    unsafe fn getEventCount(&self) -> int32 {
        // SAFETY: Single-threaded access during `process()`.
        unsafe { (*self.events.get()).len() as int32 }
    }

    unsafe fn getEvent(&self, index: int32, e: *mut Event) -> tresult {
        if index < 0 || e.is_null() {
            return kInvalidArgument;
        }
        // SAFETY: Single-threaded access during `process()`.
        let vec = unsafe { &*self.events.get() };
        let Some(&ev) = vec.get(index as usize) else {
            return kInvalidArgument;
        };
        // SAFETY: Caller passed a valid writable `Event` out-pointer.
        unsafe {
            *e = ev;
        }
        kResultOk
    }

    unsafe fn addEvent(&self, e: *mut Event) -> tresult {
        if e.is_null() {
            return kInvalidArgument;
        }
        // SAFETY: Caller passed a valid readable `Event` pointer.
        let ev = unsafe { *e };
        // SAFETY: Single-threaded access during `process()`.
        if unsafe { self.push_no_alloc(ev) } {
            kResultOk
        } else {
            kResultFalse
        }
    }
}
