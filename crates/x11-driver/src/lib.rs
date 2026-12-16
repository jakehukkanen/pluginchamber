use std::collections::HashMap;
use std::os::fd::{AsFd, BorrowedFd, RawFd};
use std::time::{Duration, Instant};

use calloop::generic::Generic;
use calloop::timer::{TimeoutAction, Timer};
use calloop::{EventLoop, Interest, Mode, PostAction, RegistrationToken};
use host_core::{
    ChildDetachTimeout, CursorInfo, DispatchedLoopEvent, DisplayDriver, FdFlags, GuiSize,
    HostError, ImageBuffer, KeyModifier, LoopCommand, MouseButton, Region, TimerId,
    X11ParentHandle,
};
use x11rb::COPY_DEPTH_FROM_PARENT;
use x11rb::connection::Connection;
use x11rb::protocol::Event;
use x11rb::protocol::xfixes::ConnectionExt as _;
use x11rb::protocol::xproto::{
    self, AtomEnum, ConfigureWindowAux, ConnectionExt as _, CreateWindowAux, EventMask,
    ImageFormat, ImageOrder, InputFocus, MapState, PropMode, StackMode, Visualtype, Window,
    WindowClass,
};
use x11rb::protocol::xtest::ConnectionExt as _;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;

mod keysym;

/// Non-owning wrapper around a POSIX file descriptor managed by a plugin.
/// Dropping this wrapper intentionally does NOT close the underlying FD.
struct BorrowedRawFd(RawFd);

impl AsFd for BorrowedRawFd {
    fn as_fd(&self) -> BorrowedFd<'_> {
        // SAFETY: The plugin registers and unregisters this FD via CLAP posix_fd_support
        // or VST3 IRunLoop; we remove its calloop RegistrationToken on UnregisterFd or
        // when the plugin instance closes its GUI.
        unsafe { BorrowedFd::borrow_raw(self.0) }
    }
}

#[derive(Default)]
struct LoopDispatchState {
    events: Vec<DispatchedLoopEvent>,
}

struct WindowEntry {
    window: Window,
    x: i16,
    y: i16,
    width: u32,
    height: u32,
}

#[derive(Default)]
struct InstanceLoopSources {
    fds: HashMap<i32, RegistrationToken>,
    timers: HashMap<TimerId, RegistrationToken>,
}

/// X11 virtual display driver built on pure-Rust `x11rb` + unified `calloop` FD/timer loop.
///
/// Works identically against Xvfb (Docker / GitHub Actions / NixOS) and real X11 servers,
/// and serves both CLAP (`posix_fd_support` + `timer_support`) and VST3 (`Linux::IRunLoop`).
pub struct X11Driver {
    conn: RustConnection,
    screen_num: usize,
    display_name: Option<String>,
    root: Window,
    root_width: u16,
    root_height: u16,
    root_visual: Visualtype,
    image_byte_order: ImageOrder,
    windows: HashMap<String, WindowEntry>,
    window_to_instance: HashMap<Window, String>,
    next_tile_x: i16,
    next_tile_y: i16,
    row_max_height: u32,
    event_loop: EventLoop<'static, LoopDispatchState>,
    loop_sources: HashMap<String, InstanceLoopSources>,
    xtest_available: bool,
    xfixes_available: bool,
}

impl X11Driver {
    /// Connect to the X11 display specified by `display_name` (or `$DISPLAY` when `None`).
    pub fn connect(display_name: Option<&str>) -> Result<Self, HostError> {
        let resolved_display = display_name
            .map(|s| s.to_string())
            .or_else(|| std::env::var("DISPLAY").ok());

        let (conn, screen_num) = RustConnection::connect(display_name)
            .map_err(|e| HostError::GuiError(format!("failed to connect to X11 display: {e}")))?;

        let setup = conn.setup();
        let screen = setup
            .roots
            .get(screen_num)
            .ok_or_else(|| HostError::GuiError("invalid X11 screen number".into()))?;
        let root = screen.root;
        let root_width = screen.width_in_pixels;
        let root_height = screen.height_in_pixels;
        let root_visual_id = screen.root_visual;
        let image_byte_order = setup.image_byte_order;

        let root_visual = screen
            .allowed_depths
            .iter()
            .flat_map(|d| d.visuals.iter())
            .find(|v| v.visual_id == root_visual_id)
            .copied()
            .ok_or_else(|| HostError::GuiError("root visual not found".into()))?;

        let xtest_available = conn
            .xtest_get_version(2, 2)
            .ok()
            .and_then(|c| c.reply().ok())
            .is_some();

        let xfixes_available = conn
            .xfixes_query_version(4, 0)
            .ok()
            .and_then(|c| c.reply().ok())
            .is_some_and(|r| r.major_version >= 2);

        let event_loop = EventLoop::<LoopDispatchState>::try_new().map_err(|e| {
            HostError::GuiError(format!("failed to create calloop event loop: {e}"))
        })?;

        Ok(Self {
            conn,
            screen_num,
            display_name: resolved_display,
            root,
            root_width,
            root_height,
            root_visual,
            image_byte_order,
            windows: HashMap::new(),
            window_to_instance: HashMap::new(),
            next_tile_x: 0,
            next_tile_y: 0,
            row_max_height: 0,
            event_loop,
            loop_sources: HashMap::new(),
            xtest_available,
            xfixes_available,
        })
    }

    pub fn display_name(&self) -> Option<&str> {
        self.display_name.as_deref()
    }

    pub fn xtest_available(&self) -> bool {
        self.xtest_available
    }

    pub fn xfixes_available(&self) -> bool {
        self.xfixes_available
    }

    fn allocate_tile_position(&mut self, width: u32, height: u32) -> (i16, i16) {
        let pad = 16i16;
        if self.next_tile_x as u32 + width > self.root_width as u32 && self.next_tile_x > 0 {
            self.next_tile_x = 0;
            self.next_tile_y = self
                .next_tile_y
                .saturating_add(self.row_max_height as i16 + pad);
            self.row_max_height = 0;
        }
        let pos = (self.next_tile_x, self.next_tile_y);
        self.next_tile_x = self.next_tile_x.saturating_add(width as i16 + pad);
        self.row_max_height = self.row_max_height.max(height);
        if self.next_tile_y as u32 >= self.root_height as u32 {
            self.next_tile_y = 0;
        }
        pos
    }

    fn window_entry(&self, instance_id: &str) -> Result<&WindowEntry, HostError> {
        self.windows.get(instance_id).ok_or_else(|| {
            HostError::GuiError(format!("no X11 window open for instance '{instance_id}'"))
        })
    }

    fn window_root_origin(&self, window: Window) -> Result<(i16, i16), HostError> {
        let reply = self
            .conn
            .translate_coordinates(window, self.root, 0, 0)
            .map_err(|e| HostError::GuiError(format!("translate_coordinates failed: {e}")))?
            .reply()
            .map_err(|e| HostError::GuiError(format!("translate_coordinates reply failed: {e}")))?;
        Ok((reply.dst_x, reply.dst_y))
    }

    fn wait_for_children(
        &self,
        instance_id: &str,
        window: Window,
    ) -> Result<Option<ChildDetachTimeout>, HostError> {
        const TIMEOUT_MS: u64 = 500;
        let deadline = Instant::now() + Duration::from_millis(TIMEOUT_MS);
        // QueryTree observes both destruction and reparenting, even if the notification
        // has already been drained. Don't consume unrelated calloop events here.
        loop {
            let tree = self
                .conn
                .query_tree(window)
                .map_err(|e| {
                    HostError::GuiError(format!("{instance_id}: query_tree({window}): {e}"))
                })?
                .reply()
                .map_err(|e| {
                    HostError::GuiError(format!("{instance_id}: query_tree({window}) reply: {e}"))
                })?;
            if tree.children.is_empty() {
                tracing::debug!(instance_id, window, "all editor children detached");
                return Ok(None);
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                let remaining_children = tree.children.len();
                tracing::warn!(
                    instance_id,
                    window,
                    remaining_children,
                    timeout_ms = TIMEOUT_MS,
                    "child detachment timed out, destroying parent"
                );
                return Ok(Some(ChildDetachTimeout {
                    instance_id: instance_id.into(),
                    timeout_ms: TIMEOUT_MS,
                    remaining_children,
                }));
            }
            std::thread::sleep(remaining.min(Duration::from_millis(2)));
        }
    }

    fn drain_x11_events(&mut self, out: &mut Vec<DispatchedLoopEvent>) {
        while let Ok(Some(event)) = self.conn.poll_for_event() {
            if let Event::ConfigureNotify(cfg) = event
                && let Some(instance_id) = self.window_to_instance.get(&cfg.window).cloned()
            {
                if let Some(entry) = self.windows.get_mut(&instance_id) {
                    entry.x = cfg.x;
                    entry.y = cfg.y;
                    entry.width = cfg.width as u32;
                    entry.height = cfg.height as u32;
                }
                out.push(DispatchedLoopEvent::WindowResized {
                    instance_id,
                    size: GuiSize {
                        width: cfg.width as u32,
                        height: cfg.height as u32,
                    },
                });
            }
        }
    }

    fn require_xtest(&self) -> Result<(), HostError> {
        if !self.xtest_available {
            return Err(HostError::GuiError(
                "XTEST extension is not available on this X11 display".into(),
            ));
        }
        Ok(())
    }

    fn raise_and_focus_window(&self, window: Window) {
        let _ = self.conn.configure_window(
            window,
            &ConfigureWindowAux::new().stack_mode(StackMode::ABOVE),
        );
        // Walk down to the deepest viewable embedded child window (e.g. plugin GLX/XCB child),
        // falling back to the host parent window if none exists.
        let mut focus_target = window;
        for _ in 0..8 {
            let next = self
                .conn
                .query_tree(focus_target)
                .ok()
                .and_then(|c| c.reply().ok())
                .and_then(|t| {
                    t.children.iter().rev().copied().find(|&child| {
                        self.conn
                            .get_window_attributes(child)
                            .ok()
                            .and_then(|c| c.reply().ok())
                            .is_some_and(|attr| attr.map_state == MapState::VIEWABLE)
                    })
                });
            match next {
                Some(child) => focus_target = child,
                None => break,
            }
        }
        let _ =
            self.conn
                .set_input_focus(InputFocus::POINTER_ROOT, focus_target, x11rb::CURRENT_TIME);
        // Sync roundtrip so the X server commits both raise and focus before XTest events.
        let _ = self
            .conn
            .get_input_focus()
            .ok()
            .and_then(|c| c.reply().ok());
    }

    fn resolve_keycode_and_shift(&self, keysym: u32) -> Result<(u8, bool), HostError> {
        let setup = self.conn.setup();
        let min_kc = setup.min_keycode;
        let max_kc = setup.max_keycode;
        let count = max_kc.saturating_sub(min_kc).saturating_add(1);
        let reply = self
            .conn
            .get_keyboard_mapping(min_kc, count)
            .map_err(|e| HostError::GuiError(format!("get_keyboard_mapping failed: {e}")))?
            .reply()
            .map_err(|e| HostError::GuiError(format!("get_keyboard_mapping reply failed: {e}")))?;

        let per_kc = reply.keysyms_per_keycode as usize;
        if per_kc == 0 {
            return Err(HostError::GuiError("empty X11 keyboard mapping".into()));
        }

        // First look in unshifted column 0, then shifted column 1.
        for shift_col in [0usize, 1usize] {
            if shift_col >= per_kc {
                continue;
            }
            for (i, chunk) in reply.keysyms.chunks_exact(per_kc).enumerate() {
                if chunk[shift_col] == keysym {
                    return Ok((min_kc.saturating_add(i as u8), shift_col == 1));
                }
            }
        }

        Err(HostError::InvalidArgument(format!(
            "keysym 0x{keysym:x} not mapped on current X11 keyboard"
        )))
    }

    fn send_fake_key(&self, keycode: u8, pressed: bool) -> Result<(), HostError> {
        let ev_type = if pressed {
            xproto::KEY_PRESS_EVENT
        } else {
            xproto::KEY_RELEASE_EVENT
        };
        self.conn
            .xtest_fake_input(ev_type, keycode, 0, self.root, 0, 0, 0)
            .map_err(|e| HostError::GuiError(format!("xtest key input failed: {e}")))?;
        Ok(())
    }
}

fn fd_flags_to_interest(flags: FdFlags) -> Interest {
    match (flags.read, flags.write) {
        (true, true) => Interest::BOTH,
        (true, false) => Interest::READ,
        (false, true) => Interest::WRITE,
        (false, false) => Interest::EMPTY,
    }
}

/// Convert X11 ZPixmap pixel data (typically 32-bit BGRX or 24-bit BGR) into packed RGBA8888.
#[allow(clippy::too_many_arguments)]
pub fn zpixmap_to_rgba(
    data: &[u8],
    width: u32,
    height: u32,
    depth: u8,
    red_mask: u32,
    green_mask: u32,
    blue_mask: u32,
    lsb_first: bool,
) -> Result<Vec<u8>, HostError> {
    let pixel_count = (width as usize).saturating_mul(height as usize);
    let mut rgba = Vec::with_capacity(pixel_count * 4);

    let r_shift = red_mask.trailing_zeros();
    let g_shift = green_mask.trailing_zeros();
    let b_shift = blue_mask.trailing_zeros();

    let bpp = if data.len() >= pixel_count * 4 {
        4usize
    } else if data.len() >= pixel_count * 3 && depth == 24 {
        3usize
    } else {
        return Err(HostError::GuiError(format!(
            "unexpected ZPixmap buffer size {} for {}x{} (depth {})",
            data.len(),
            width,
            height,
            depth
        )));
    };

    for px in data.chunks_exact(bpp).take(pixel_count) {
        let word = if bpp == 4 {
            if lsb_first {
                u32::from_le_bytes([px[0], px[1], px[2], px[3]])
            } else {
                u32::from_be_bytes([px[0], px[1], px[2], px[3]])
            }
        } else if lsb_first {
            (px[0] as u32) | ((px[1] as u32) << 8) | ((px[2] as u32) << 16)
        } else {
            ((px[0] as u32) << 16) | ((px[1] as u32) << 8) | (px[2] as u32)
        };

        let r = ((word & red_mask) >> r_shift) as u8;
        let g = ((word & green_mask) >> g_shift) as u8;
        let b = ((word & blue_mask) >> b_shift) as u8;
        rgba.extend_from_slice(&[r, g, b, 255]);
    }

    Ok(rgba)
}

impl DisplayDriver for X11Driver {
    fn create_window(
        &mut self,
        instance_id: &str,
        title: &str,
        width: u32,
        height: u32,
    ) -> Result<X11ParentHandle, HostError> {
        let w = width.clamp(1, u16::MAX as u32);
        let h = height.clamp(1, u16::MAX as u32);
        let (x, y) = self.allocate_tile_position(w, h);

        let win_id = self
            .conn
            .generate_id()
            .map_err(|e| HostError::GuiError(format!("generate_id failed: {e}")))?;

        let screen = &self.conn.setup().roots[self.screen_num];
        let aux = CreateWindowAux::new()
            .background_pixel(screen.black_pixel)
            .event_mask(
                EventMask::EXPOSURE
                    | EventMask::STRUCTURE_NOTIFY
                    | EventMask::SUBSTRUCTURE_NOTIFY
                    | EventMask::KEY_PRESS
                    | EventMask::KEY_RELEASE
                    | EventMask::BUTTON_PRESS
                    | EventMask::BUTTON_RELEASE
                    | EventMask::POINTER_MOTION,
            );

        self.conn
            .create_window(
                COPY_DEPTH_FROM_PARENT,
                win_id,
                self.root,
                x,
                y,
                w as u16,
                h as u16,
                0,
                WindowClass::INPUT_OUTPUT,
                0,
                &aux,
            )
            .map_err(|e| HostError::GuiError(format!("create_window failed: {e}")))?;

        let _ = self.conn.change_property8(
            PropMode::REPLACE,
            win_id,
            AtomEnum::WM_NAME,
            AtomEnum::STRING,
            title.as_bytes(),
        );

        self.conn
            .map_window(win_id)
            .map_err(|e| HostError::GuiError(format!("map_window failed: {e}")))?;
        self.conn
            .flush()
            .map_err(|e| HostError::GuiError(format!("X11 flush failed: {e}")))?;

        self.windows.insert(
            instance_id.to_string(),
            WindowEntry {
                window: win_id,
                x,
                y,
                width: w,
                height: h,
            },
        );
        self.window_to_instance
            .insert(win_id, instance_id.to_string());

        Ok(X11ParentHandle {
            window_id: win_id,
            display_name: self.display_name.clone(),
        })
    }

    fn resize_window(
        &mut self,
        instance_id: &str,
        width: u32,
        height: u32,
    ) -> Result<GuiSize, HostError> {
        let w = width.clamp(1, u16::MAX as u32);
        let h = height.clamp(1, u16::MAX as u32);
        let window = self.window_entry(instance_id)?.window;

        let aux = ConfigureWindowAux::new().width(w).height(h);
        self.conn
            .configure_window(window, &aux)
            .map_err(|e| HostError::GuiError(format!("configure_window failed: {e}")))?;
        self.conn
            .flush()
            .map_err(|e| HostError::GuiError(format!("X11 flush failed: {e}")))?;

        if let Some(entry) = self.windows.get_mut(instance_id) {
            entry.width = w;
            entry.height = h;
            let right_edge = entry.x.saturating_add(w as i16).saturating_add(16);
            if entry.y == self.next_tile_y && right_edge > self.next_tile_x {
                self.next_tile_x = right_edge;
                self.row_max_height = self.row_max_height.max(h);
            }
        }
        Ok(GuiSize {
            width: w,
            height: h,
        })
    }

    fn window_size(&self, instance_id: &str) -> Result<GuiSize, HostError> {
        let entry = self.window_entry(instance_id)?;
        let geom = self
            .conn
            .get_geometry(entry.window)
            .map_err(|e| HostError::GuiError(format!("get_geometry failed: {e}")))?
            .reply()
            .map_err(|e| HostError::GuiError(format!("get_geometry reply failed: {e}")))?;
        Ok(GuiSize {
            width: geom.width as u32,
            height: geom.height as u32,
        })
    }

    fn destroy_window(
        &mut self,
        instance_id: &str,
    ) -> Result<Option<ChildDetachTimeout>, HostError> {
        let Some(entry) = self.windows.remove(instance_id) else {
            return Ok(None);
        };
        let window = entry.window;
        self.window_to_instance.remove(&window);
        let detached = self.wait_for_children(instance_id, window);
        // Still attempt cleanup when the tree query failed.
        let destroyed = self
            .conn
            .destroy_window(window)
            .map_err(|e| {
                HostError::GuiError(format!("{instance_id}: destroy_window({window}): {e}"))
            })
            .and_then(|cookie| {
                cookie.check().map_err(|e| {
                    HostError::GuiError(format!(
                        "{instance_id}: destroy_window({window}) check: {e}"
                    ))
                })
            });
        if destroyed.is_ok() {
            tracing::debug!(instance_id, window, "editor parent destroyed");
        }
        let warning = detached?;
        destroyed?;
        Ok(warning)
    }

    fn apply_loop_command(&mut self, instance_id: &str, cmd: LoopCommand) -> Result<(), HostError> {
        let handle = self.event_loop.handle();
        let sources = self
            .loop_sources
            .entry(instance_id.to_string())
            .or_default();

        match cmd {
            LoopCommand::RegisterFd { fd, interest } => {
                if let Some(old) = sources.fds.remove(&fd) {
                    handle.remove(old);
                }
                let inst = instance_id.to_string();
                let source = Generic::new(
                    BorrowedRawFd(fd),
                    fd_flags_to_interest(interest),
                    Mode::Level,
                );
                let token = handle
                    .insert_source(source, move |readiness, _, state| {
                        state.events.push(DispatchedLoopEvent::FdReady {
                            instance_id: inst.clone(),
                            fd,
                            flags: FdFlags {
                                read: readiness.readable,
                                write: readiness.writable,
                                error: readiness.error,
                                hangup: false,
                            },
                        });
                        Ok(PostAction::Continue)
                    })
                    .map_err(|e| {
                        HostError::GuiError(format!("failed to register FD {fd} in calloop: {e}"))
                    })?;
                sources.fds.insert(fd, token);
            }
            LoopCommand::ModifyFd { fd, interest } => {
                // Re-register with updated interest cleanly.
                if let Some(old) = sources.fds.remove(&fd) {
                    handle.remove(old);
                }
                let inst = instance_id.to_string();
                let source = Generic::new(
                    BorrowedRawFd(fd),
                    fd_flags_to_interest(interest),
                    Mode::Level,
                );
                let token = handle
                    .insert_source(source, move |readiness, _, state| {
                        state.events.push(DispatchedLoopEvent::FdReady {
                            instance_id: inst.clone(),
                            fd,
                            flags: FdFlags {
                                read: readiness.readable,
                                write: readiness.writable,
                                error: readiness.error,
                                hangup: false,
                            },
                        });
                        Ok(PostAction::Continue)
                    })
                    .map_err(|e| {
                        HostError::GuiError(format!("failed to modify FD {fd} in calloop: {e}"))
                    })?;
                sources.fds.insert(fd, token);
            }
            LoopCommand::UnregisterFd { fd } => {
                if let Some(token) = sources.fds.remove(&fd) {
                    handle.remove(token);
                }
            }
            LoopCommand::RegisterTimer { id, period_ms } => {
                if let Some(old) = sources.timers.remove(&id) {
                    handle.remove(old);
                }
                let period = Duration::from_millis(period_ms.max(1) as u64);
                let inst = instance_id.to_string();
                let timer = Timer::from_duration(period);
                let token = handle
                    .insert_source(timer, move |_, _, state| {
                        state.events.push(DispatchedLoopEvent::TimerFired {
                            instance_id: inst.clone(),
                            timer_id: id,
                        });
                        TimeoutAction::ToDuration(period)
                    })
                    .map_err(|e| {
                        HostError::GuiError(format!("failed to register timer {id:?}: {e}"))
                    })?;
                sources.timers.insert(id, token);
            }
            LoopCommand::UnregisterTimer { id } => {
                if let Some(token) = sources.timers.remove(&id) {
                    handle.remove(token);
                }
            }
            LoopCommand::ResizeParent { width, height } => {
                self.resize_window(instance_id, width, height)?;
            }
            LoopCommand::GuiClosed => {
                self.release_all_inputs();
                self.clear_instance_loop_sources(instance_id);
                self.destroy_window(instance_id)?;
            }
        }
        Ok(())
    }

    fn clear_instance_loop_sources(&mut self, instance_id: &str) {
        let handle = self.event_loop.handle();
        if let Some(sources) = self.loop_sources.remove(instance_id) {
            for (_, token) in sources.fds {
                handle.remove(token);
            }
            for (_, token) in sources.timers {
                handle.remove(token);
            }
        }
    }

    fn pump(&mut self, duration_ms: u64) -> Result<Vec<DispatchedLoopEvent>, HostError> {
        let _ = self.conn.flush();
        let deadline = Instant::now() + Duration::from_millis(duration_ms);
        let mut state = LoopDispatchState::default();

        loop {
            self.drain_x11_events(&mut state.events);
            let now = Instant::now();
            let remaining = deadline.saturating_duration_since(now);
            self.event_loop
                .dispatch(Some(remaining), &mut state)
                .map_err(|e| HostError::GuiError(format!("calloop dispatch failed: {e}")))?;
            self.drain_x11_events(&mut state.events);
            if Instant::now() >= deadline || duration_ms == 0 {
                break;
            }
            // If an FD or timer woke us up immediately, yield back to the session
            // so the plugin can handle the FD/timer callback right away.
            if !state.events.is_empty() {
                break;
            }
        }

        let _ = self.conn.flush();
        Ok(state.events)
    }

    fn focus_window(&mut self, instance_id: &str) -> Result<(), HostError> {
        let window = self.window_entry(instance_id)?.window;
        self.raise_and_focus_window(window);
        Ok(())
    }

    fn mouse_move(&mut self, instance_id: &str, x: i32, y: i32) -> Result<(), HostError> {
        self.require_xtest()?;
        let window = self.window_entry(instance_id)?.window;
        let (ox, oy) = self.window_root_origin(window)?;
        let rx = (ox as i32 + x).clamp(0, self.root_width as i32 - 1) as i16;
        let ry = (oy as i32 + y).clamp(0, self.root_height as i32 - 1) as i16;

        self.conn
            .xtest_fake_input(xproto::MOTION_NOTIFY_EVENT, 0, 0, self.root, rx, ry, 0)
            .map_err(|e| HostError::GuiError(format!("xtest mouse move failed: {e}")))?;
        self.conn
            .flush()
            .map_err(|e| HostError::GuiError(format!("X11 flush failed: {e}")))?;
        Ok(())
    }

    fn mouse_button(
        &mut self,
        instance_id: &str,
        x: i32,
        y: i32,
        button: MouseButton,
        pressed: bool,
    ) -> Result<(), HostError> {
        self.require_xtest()?;
        let window = self.window_entry(instance_id)?.window;
        let (ox, oy) = self.window_root_origin(window)?;
        let rx = (ox as i32 + x).clamp(0, self.root_width as i32 - 1) as i16;
        let ry = (oy as i32 + y).clamp(0, self.root_height as i32 - 1) as i16;

        if pressed {
            // Ensure target window is raised and focused so XTest hits it cleanly.
            self.raise_and_focus_window(window);
        }

        let btn_code: u8 = match button {
            MouseButton::Left => 1,
            MouseButton::Middle => 2,
            MouseButton::Right => 3,
        };
        let ev_type = if pressed {
            xproto::BUTTON_PRESS_EVENT
        } else {
            xproto::BUTTON_RELEASE_EVENT
        };
        self.conn
            .xtest_fake_input(ev_type, btn_code, 0, self.root, rx, ry, 0)
            .map_err(|e| HostError::GuiError(format!("xtest mouse button failed: {e}")))?;
        self.conn
            .flush()
            .map_err(|e| HostError::GuiError(format!("X11 flush failed: {e}")))?;
        Ok(())
    }

    fn mouse_scroll(
        &mut self,
        instance_id: &str,
        x: i32,
        y: i32,
        delta_y: i32,
    ) -> Result<(), HostError> {
        self.require_xtest()?;
        self.mouse_move(instance_id, x, y)?;
        let window = self.window_entry(instance_id)?.window;
        let (ox, oy) = self.window_root_origin(window)?;
        let rx = (ox as i32 + x).clamp(0, self.root_width as i32 - 1) as i16;
        let ry = (oy as i32 + y).clamp(0, self.root_height as i32 - 1) as i16;

        // X11 convention: button 4 = scroll up (positive dy), button 5 = scroll down (negative dy).
        let button: u8 = if delta_y > 0 { 4 } else { 5 };
        let steps = delta_y.unsigned_abs().max(1);
        for _ in 0..steps {
            self.conn
                .xtest_fake_input(xproto::BUTTON_PRESS_EVENT, button, 0, self.root, rx, ry, 0)
                .map_err(|e| HostError::GuiError(format!("xtest scroll press failed: {e}")))?;
            self.conn
                .xtest_fake_input(
                    xproto::BUTTON_RELEASE_EVENT,
                    button,
                    0,
                    self.root,
                    rx,
                    ry,
                    0,
                )
                .map_err(|e| HostError::GuiError(format!("xtest scroll release failed: {e}")))?;
        }
        self.conn
            .flush()
            .map_err(|e| HostError::GuiError(format!("X11 flush failed: {e}")))?;
        Ok(())
    }

    fn key_press(
        &mut self,
        instance_id: &str,
        key: &str,
        mods: &[KeyModifier],
    ) -> Result<(), HostError> {
        self.require_xtest()?;
        let window = self.window_entry(instance_id)?.window;
        self.raise_and_focus_window(window);

        let keysym = keysym::parse_key_to_keysym(key)?;
        let (keycode, needs_shift) = self.resolve_keycode_and_shift(keysym)?;

        let mut mod_keycodes = Vec::new();
        let mut has_shift = false;
        for m in mods {
            let sym = match m {
                KeyModifier::Shift => {
                    has_shift = true;
                    keysym::XK_SHIFT_L
                }
                KeyModifier::Ctrl => keysym::XK_CONTROL_L,
                KeyModifier::Alt => keysym::XK_ALT_L,
                KeyModifier::Super => keysym::XK_SUPER_L,
            };
            if let Ok((kc, _)) = self.resolve_keycode_and_shift(sym) {
                mod_keycodes.push(kc);
            }
        }
        if needs_shift
            && !has_shift
            && let Ok((kc, _)) = self.resolve_keycode_and_shift(keysym::XK_SHIFT_L)
        {
            mod_keycodes.push(kc);
        }

        for &kc in &mod_keycodes {
            self.send_fake_key(kc, true)?;
        }
        self.send_fake_key(keycode, true)?;
        self.send_fake_key(keycode, false)?;
        for &kc in mod_keycodes.iter().rev() {
            self.send_fake_key(kc, false)?;
        }
        self.conn
            .flush()
            .map_err(|e| HostError::GuiError(format!("X11 flush failed: {e}")))?;
        Ok(())
    }

    fn release_all_inputs(&mut self) {
        if !self.xtest_available {
            return;
        }
        // Release all standard mouse buttons (1..=5).
        for btn in 1u8..=5u8 {
            let _ = self.conn.xtest_fake_input(
                xproto::BUTTON_RELEASE_EVENT,
                btn,
                0,
                self.root,
                0,
                0,
                0,
            );
        }
        // Release all standard modifier keys.
        for sym in [
            keysym::XK_SHIFT_L,
            keysym::XK_CONTROL_L,
            keysym::XK_ALT_L,
            keysym::XK_SUPER_L,
        ] {
            if let Ok((kc, _)) = self.resolve_keycode_and_shift(sym) {
                let _ = self.send_fake_key(kc, false);
            }
        }
        let _ = self.conn.flush();
    }

    fn capture_window(
        &mut self,
        instance_id: &str,
        region: Option<Region>,
    ) -> Result<ImageBuffer, HostError> {
        let window = self.window_entry(instance_id)?.window;
        // Raise window so no sibling occludes it during GetImage.
        let _ = self.conn.configure_window(
            window,
            &ConfigureWindowAux::new().stack_mode(StackMode::ABOVE),
        );
        let _ = self.conn.flush();

        let geom = self
            .conn
            .get_geometry(window)
            .map_err(|e| HostError::GuiError(format!("get_geometry failed: {e}")))?
            .reply()
            .map_err(|e| HostError::GuiError(format!("get_geometry reply failed: {e}")))?;

        let (x, y, w, h) = match region {
            Some(r) => {
                if r.x.saturating_add(r.width) > geom.width as u32
                    || r.y.saturating_add(r.height) > geom.height as u32
                {
                    return Err(HostError::InvalidArgument(format!(
                        "capture region ({}, {}, {}x{}) exceeds window {}x{}",
                        r.x, r.y, r.width, r.height, geom.width, geom.height
                    )));
                }
                (r.x as i16, r.y as i16, r.width as u16, r.height as u16)
            }
            None => (0, 0, geom.width, geom.height),
        };

        let reply = self
            .conn
            .get_image(ImageFormat::Z_PIXMAP, window, x, y, w, h, !0u32)
            .map_err(|e| HostError::GuiError(format!("get_image failed: {e}")))?
            .reply()
            .map_err(|e| HostError::GuiError(format!("get_image reply failed: {e}")))?;

        let lsb_first = self.image_byte_order == ImageOrder::LSB_FIRST;
        let rgba = zpixmap_to_rgba(
            &reply.data,
            w as u32,
            h as u32,
            reply.depth,
            self.root_visual.red_mask,
            self.root_visual.green_mask,
            self.root_visual.blue_mask,
            lsb_first,
        )?;
        ImageBuffer::new(w as u32, h as u32, rgba)
    }

    fn get_cursor(&mut self, instance_id: Option<&str>) -> Result<CursorInfo, HostError> {
        if !self.xfixes_available {
            return Err(HostError::Unsupported(
                "XFixes (>= 2.0) extension is not available on this X11 display".into(),
            ));
        }

        let reply = self
            .conn
            .xfixes_get_cursor_image_and_name()
            .map_err(|e| HostError::GuiError(format!("xfixes get_cursor failed: {e}")))?
            .reply()
            .map_err(|e| HostError::GuiError(format!("xfixes get_cursor reply failed: {e}")))?;

        let root_x = reply.x as i32;
        let root_y = reply.y as i32;
        let (x, y) = if let Some(id) = instance_id {
            if let Some(entry) = self.windows.get(id) {
                let (ox, oy) = self.window_root_origin(entry.window)?;
                (root_x - ox as i32, root_y - oy as i32)
            } else {
                (root_x, root_y)
            }
        } else {
            (root_x, root_y)
        };

        let raw_name = String::from_utf8_lossy(&reply.name);
        let trimmed = raw_name.trim_matches('\0').trim();
        let name = if trimmed.is_empty() {
            None
        } else {
            Some(trimmed.to_string())
        };

        // 64-bit FNV-1a hash of the ARGB cursor sprite pixels.
        let mut hash: u64 = 0xcbf29ce484222325;
        for pixel in &reply.cursor_image {
            for b in pixel.to_le_bytes() {
                hash ^= b as u64;
                hash = hash.wrapping_mul(0x100000001b3);
            }
        }

        Ok(CursorInfo {
            name,
            serial: reply.cursor_serial,
            x,
            y,
            root_x,
            root_y,
            width: reply.width,
            height: reply.height,
            xhot: reply.xhot,
            yhot: reply.yhot,
            image_hash: format!("{hash:016x}"),
        })
    }
}

impl Drop for X11Driver {
    fn drop(&mut self) {
        self.release_all_inputs();
        let wins: Vec<Window> = self.windows.values().map(|e| e.window).collect();
        for w in wins {
            let _ = self.conn.destroy_window(w);
        }
        let _ = self.conn.flush();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_zpixmap_bgrx_to_rgba() {
        // Little-endian BGRX pixel: B=0x10, G=0x20, R=0x30, X=0x00
        let raw = vec![0x10, 0x20, 0x30, 0x00, 0xAA, 0xBB, 0xCC, 0x00];
        let rgba =
            zpixmap_to_rgba(&raw, 2, 1, 24, 0x00FF_0000, 0x0000_FF00, 0x0000_00FF, true).unwrap();
        assert_eq!(rgba, vec![0x30, 0x20, 0x10, 255, 0xCC, 0xBB, 0xAA, 255]);
    }

    #[test]
    fn test_keysym_parsing() {
        assert_eq!(keysym::parse_key_to_keysym("a").unwrap(), b'a' as u32);
        assert_eq!(keysym::parse_key_to_keysym("Return").unwrap(), 0xff0d);
        assert_eq!(keysym::parse_key_to_keysym("Escape").unwrap(), 0xff1b);
        assert_eq!(keysym::parse_key_to_keysym("F1").unwrap(), 0xffbe);
        assert!(keysym::parse_key_to_keysym("NotARealKeyName").is_err());
    }

    #[test]
    fn test_xfixes_get_cursor_under_xvfb() {
        if std::env::var("DISPLAY").is_err() {
            return;
        }
        let mut driver = X11Driver::connect(None).expect("connect to X11 display");
        if !driver.xfixes_available() || !driver.xtest_available() {
            return;
        }

        let handle = driver
            .create_window("cursor_test", "Cursor Test", 320, 240)
            .expect("create_window");
        driver.pump(16).expect("pump");

        driver
            .mouse_move("cursor_test", 42, 24)
            .expect("mouse_move");
        let initial = driver
            .get_cursor(Some("cursor_test"))
            .expect("get_cursor initial");
        assert_eq!((initial.x, initial.y), (42, 24));
        assert_eq!(initial.image_hash.len(), 16);

        // Assign a named glyph cursor to the test window and verify XFixes reports it.
        let font = driver.conn.generate_id().expect("font id");
        driver
            .conn
            .open_font(font, b"cursor")
            .expect("open cursor font");
        let cursor = driver.conn.generate_id().expect("cursor id");
        // Glyph 108/109 = XC_sb_h_double_arrow
        driver
            .conn
            .create_glyph_cursor(
                cursor, font, font, 108, 109, 0, 0, 0, 0xffff, 0xffff, 0xffff,
            )
            .expect("create_glyph_cursor");
        driver
            .conn
            .xfixes_set_cursor_name(cursor, b"ew-resize")
            .expect("xfixes_set_cursor_name");
        driver
            .conn
            .change_window_attributes(
                handle.window_id,
                &xproto::ChangeWindowAttributesAux::new().cursor(cursor),
            )
            .expect("set window cursor");
        driver.conn.flush().expect("flush");
        driver.pump(16).expect("pump");

        let updated = driver
            .get_cursor(Some("cursor_test"))
            .expect("get_cursor updated");
        assert_eq!(updated.name.as_deref(), Some("ew-resize"));
        assert_ne!(updated.serial, initial.serial);
        assert!(updated.width > 0 && updated.height > 0);

        let _ = driver.conn.free_cursor(cursor);
        let _ = driver.conn.close_font(font);
        let _ = driver.destroy_window("cursor_test");
    }
}
