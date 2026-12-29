//! A full-output transparent overlay using wlr-layer-shell. It carries the
//! same wgpu renderer as the X11, Windows and macOS desktop windows, but
//! Wayland does not let a client position an ordinary window or pass clicks
//! through it selectively, so the overlay is its own protocol surface.
mod capture;
pub mod compositor;
pub mod input;
mod kwin;
mod sampler;

use self::compositor::{Compositor, Output};
use super::Event;
use crate::{ledges::WindowRect, render::View};
use anyhow::{Context, Result, anyhow, bail};
use glam::Vec2;
use raw_window_handle::{
    RawDisplayHandle, RawWindowHandle, WaylandDisplayHandle, WaylandWindowHandle,
};
use std::{cell::RefCell, collections::VecDeque, ffi::c_void, ptr::NonNull, rc::Rc, time::Instant};
use wayland_client::{
    Connection, Dispatch, EventQueue, Proxy, QueueHandle, WEnum,
    backend::{ObjectId, WaylandError},
    protocol::{wl_compositor, wl_output, wl_pointer, wl_region, wl_registry, wl_seat, wl_surface},
};
use wayland_protocols::wp::viewporter::client::{wp_viewport, wp_viewporter};
use wayland_protocols_wlr::layer_shell::v1::client::{zwlr_layer_shell_v1, zwlr_layer_surface_v1};

const BTN_LEFT: u32 = 0x110;
/// How long to wait before trying an output again that took no overlay.
const REFUSAL: std::time::Duration = std::time::Duration::from_secs(5);

/// No monitor is connected, or none that would take the overlay.
#[derive(Debug)]
pub struct NoOutput;

impl std::fmt::Display for NoOutput {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("No monitor is available for the overlay")
    }
}

impl std::error::Error for NoOutput {}

struct OutputBinding {
    global: u32,
    proxy: wl_output::WlOutput,
    name: Option<String>,
    scale: i32,
}

#[derive(Default)]
struct State {
    registry: Option<wl_registry::WlRegistry>,
    globals: Vec<(u32, String, u32)>,
    compositor: Option<wl_compositor::WlCompositor>,
    layer_shell: Option<zwlr_layer_shell_v1::ZwlrLayerShellV1>,
    viewporter: Option<wp_viewporter::WpViewporter>,
    seat: Option<wl_seat::WlSeat>,
    pointer: Option<wl_pointer::WlPointer>,
    outputs: Vec<OutputBinding>,
    focus: Option<ObjectId>,
    capture: Option<capture::CursorCapture>,
    // What the compositor asked of each layer surface.
    configure: Vec<(ObjectId, u32, u32, u32)>,
    closed: Vec<ObjectId>,
    input: VecDeque<InputEvent>,
}

impl State {
    /// The latest size for this surface, with the serial to acknowledge.
    fn take_configure(&mut self, id: &ObjectId) -> Option<(u32, u32, u32)> {
        let mut last = None;
        self.configure.retain(|(surface, serial, width, height)| {
            let own = surface == id;
            if own {
                last = Some((*serial, *width, *height));
            }
            !own
        });
        last
    }
}

/// Pointer events, with the surface their position belongs to.
enum InputEvent {
    Enter(ObjectId, f64, f64),
    Motion(ObjectId, f64, f64),
    Leave(ObjectId),
    Button(Option<ObjectId>, bool),
}

impl Dispatch<wl_registry::WlRegistry, ()> for State {
    fn event(
        state: &mut Self,
        registry: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        match event {
            wl_registry::Event::Global {
                name,
                interface,
                version,
            } => {
                // Bind outputs on arrival, including those added after startup.
                if interface == "wl_output" {
                    state.outputs.push(OutputBinding {
                        global: name,
                        proxy: registry.bind(name, version.min(4), qh, name),
                        name: None,
                        scale: 1,
                    });
                }
                state.globals.push((name, interface, version));
            }
            wl_registry::Event::GlobalRemove { name } => {
                state.globals.retain(|(id, _, _)| *id != name);
                if let Some(i) = state.outputs.iter().position(|o| o.global == name) {
                    state.capture = None;
                    let output = state.outputs.remove(i);
                    if output.proxy.version() >= 3 {
                        output.proxy.release();
                    }
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_compositor::WlCompositor, ()> for State {
    fn event(
        _: &mut Self,
        _: &wl_compositor::WlCompositor,
        _: wl_compositor::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<wl_surface::WlSurface, ()> for State {
    fn event(
        _: &mut Self,
        _: &wl_surface::WlSurface,
        _: wl_surface::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<wl_region::WlRegion, ()> for State {
    fn event(
        _: &mut Self,
        _: &wl_region::WlRegion,
        _: wl_region::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<wp_viewport::WpViewport, ()> for State {
    fn event(
        _: &mut Self,
        _: &wp_viewport::WpViewport,
        _: wp_viewport::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<zwlr_layer_shell_v1::ZwlrLayerShellV1, ()> for State {
    fn event(
        _: &mut Self,
        _: &zwlr_layer_shell_v1::ZwlrLayerShellV1,
        _: zwlr_layer_shell_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<wp_viewporter::WpViewporter, ()> for State {
    fn event(
        _: &mut Self,
        _: &wp_viewporter::WpViewporter,
        _: wp_viewporter::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<wl_output::WlOutput, u32> for State {
    fn event(
        state: &mut Self,
        _: &wl_output::WlOutput,
        event: wl_output::Event,
        data: &u32,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let Some(output) = state.outputs.iter_mut().find(|o| o.global == *data) else {
            return;
        };
        match event {
            wl_output::Event::Name { name } => output.name = Some(name),
            wl_output::Event::Scale { factor } => output.scale = factor,
            _ => {}
        }
    }
}

impl Dispatch<wl_seat::WlSeat, ()> for State {
    fn event(
        state: &mut Self,
        seat: &wl_seat::WlSeat,
        event: wl_seat::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_seat::Event::Capabilities {
            capabilities: WEnum::Value(capabilities),
        } = event
        {
            if capabilities.contains(wl_seat::Capability::Pointer) {
                state
                    .pointer
                    .get_or_insert_with(|| seat.get_pointer(qh, ()));
            } else if let Some(pointer) = state.pointer.take() {
                state.capture = None;
                if pointer.version() >= 3 {
                    pointer.release();
                }
            }
        }
    }
}

impl Dispatch<wl_pointer::WlPointer, ()> for State {
    fn event(
        state: &mut Self,
        _: &wl_pointer::WlPointer,
        event: wl_pointer::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wl_pointer::Event::Enter {
                surface,
                surface_x,
                surface_y,
                ..
            } => {
                state.focus = Some(surface.id());
                state
                    .input
                    .push_back(InputEvent::Enter(surface.id(), surface_x, surface_y));
            }
            wl_pointer::Event::Motion {
                surface_x,
                surface_y,
                ..
            } => {
                if let Some(surface) = state.focus.clone() {
                    state
                        .input
                        .push_back(InputEvent::Motion(surface, surface_x, surface_y));
                }
            }
            wl_pointer::Event::Leave { surface, .. } => {
                state.focus = None;
                state.input.push_back(InputEvent::Leave(surface.id()));
            }
            wl_pointer::Event::Button {
                button,
                state: value,
                ..
            } if button == BTN_LEFT => {
                let pressed = matches!(value, WEnum::Value(wl_pointer::ButtonState::Pressed));
                state
                    .input
                    .push_back(InputEvent::Button(state.focus.clone(), pressed));
            }
            _ => {}
        }
    }
}

impl Dispatch<zwlr_layer_surface_v1::ZwlrLayerSurfaceV1, ()> for State {
    fn event(
        state: &mut Self,
        layer_surface: &zwlr_layer_surface_v1::ZwlrLayerSurfaceV1,
        event: zwlr_layer_surface_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            zwlr_layer_surface_v1::Event::Configure {
                serial,
                width,
                height,
                ..
            } => state
                .configure
                .push((layer_surface.id(), serial, width, height)),
            zwlr_layer_surface_v1::Event::Closed => state.closed.push(layer_surface.id()),
            _ => {}
        }
    }
}

/// One transparent surface. It stays on the output it was opened on.
struct Overlay {
    surface: wl_surface::WlSurface,
    layer_surface: zwlr_layer_surface_v1::ZwlrLayerSurfaceV1,
    viewport: Option<wp_viewport::WpViewport>,
}

impl Overlay {
    /// Returns the surface and the logical size the compositor gave it.
    fn open(
        queue: &mut EventQueue<State>,
        state: &mut State,
        output: Option<&wl_output::WlOutput>,
        exclusive_zone: i32,
        scale: f64,
    ) -> Result<(Self, (u32, u32))> {
        let qh = queue.handle();
        let compositor = state.compositor.clone().context("no wl_compositor")?;
        let layer_shell = state.layer_shell.clone().context("no layer shell")?;
        let surface = compositor.create_surface(&qh, ());
        let layer_surface = layer_shell.get_layer_surface(
            &surface,
            output,
            zwlr_layer_shell_v1::Layer::Overlay,
            "net.mercen.migu".into(),
            &qh,
            (),
        );
        layer_surface.set_anchor(
            zwlr_layer_surface_v1::Anchor::Top
                | zwlr_layer_surface_v1::Anchor::Bottom
                | zwlr_layer_surface_v1::Anchor::Left
                | zwlr_layer_surface_v1::Anchor::Right,
        );
        layer_surface.set_exclusive_zone(exclusive_zone);
        layer_surface
            .set_keyboard_interactivity(zwlr_layer_surface_v1::KeyboardInteractivity::None);
        layer_surface.set_size(0, 0);
        let viewport = state
            .viewporter
            .as_ref()
            .map(|viewporter| viewporter.get_viewport(&surface, &qh, ()));
        surface.set_buffer_scale(if viewport.is_some() {
            1
        } else {
            scale.ceil().max(1.0) as i32
        });
        // An explicit empty region is what makes the uncovered surface
        // click-through; a null region means the whole surface.
        let empty = compositor.create_region(&qh, ());
        surface.set_input_region(Some(&empty));
        surface.commit();
        empty.destroy();

        let overlay = Self {
            surface,
            layer_surface,
            viewport,
        };
        for _ in 0..8 {
            if let Err(error) = queue.roundtrip(state) {
                return Err(anyhow!("Wayland layer configure: {error}"));
            }
            let id = overlay.layer_surface.id();
            if let Some((serial, width, height)) = state.take_configure(&id) {
                overlay.layer_surface.ack_configure(serial);
                return Ok((overlay, (width, height)));
            }
        }
        overlay.destroy();
        Err(NoOutput.into())
    }

    fn destroy(self) {
        self.layer_surface.destroy();
        if let Some(viewport) = self.viewport {
            viewport.destroy();
        }
        self.surface.destroy();
    }
}

/// The overlay on the next output, where part of her can already show.
struct Side {
    overlay: Overlay,
    output_global: u32,
    output_name: String,
    output_origin: Vec2,
    logical: (u32, u32),
    scale: f64,
    dpi: f64,
    last_region: Option<Vec<(i32, i32, i32, i32)>>,
    // Its output changed, so it has to be opened anew.
    stale: bool,
}

pub struct Layer {
    conn: Connection,
    queue: EventQueue<State>,
    qh: QueueHandle<State>,
    state: State,
    overlay: Overlay,
    side: Option<Side>,
    // Surfaces that are no longer of use, in the order they were given up.
    retired: Vec<Overlay>,
    // Where the mouse button went down. Only this surface hears its release.
    pressed_on: Option<ObjectId>,
    // An output that did not take the overlay. Don't ask it on every frame.
    refused: Option<(String, Instant)>,
    compositor: wl_compositor::WlCompositor,
    compositor_ipc: Compositor,
    output_global: Option<u32>,
    output_name: String,
    output_origin: Vec2,
    logical: (u32, u32),
    physical: (u32, u32),
    scale: f64,
    dpi: f64,
    buffer_scale: i32,
    last_region: Option<Vec<(i32, i32, i32, i32)>>,
    pointer_inside: bool,
    pointer_pos: Option<Vec2>,
    pointer_down: bool,
    handover_hold: bool,
    override_cursor: Option<Vec2>,
    global_cursor: Option<Vec2>,
    motion: Option<input::PointerInput>,
    motion_cursor: Option<Vec2>,
    motion_scale: f32,
    calib_raw: f32,
    calib_screen: f32,
    motion_delta: Vec2,
    input_warned: bool,
    own_window: Option<compositor::LogicalRect>,
    window_revision: Option<u64>,
    pending_events: VecDeque<Event>,
}

impl Layer {
    pub fn new() -> Result<Self> {
        let conn = Connection::connect_to_env().context("connect to the Wayland display")?;
        let mut queue = conn.new_event_queue::<State>();
        let qh = queue.handle();
        let mut state = State::default();
        let registry = conn.display().get_registry(&qh, ());
        state.registry = Some(registry.clone());
        queue
            .roundtrip(&mut state)
            .map_err(|e| anyhow!("Wayland registry: {e}"))?;

        let global = |state: &State, interface: &str| {
            state
                .globals
                .iter()
                .find(|(_, name, _)| name == interface)
                .map(|(name, _, version)| (*name, *version))
        };
        let Some((compositor_name, compositor_version)) = global(&state, "wl_compositor") else {
            bail!("Wayland compositor has no wl_compositor");
        };
        let Some((layer_name, layer_version)) = global(&state, "zwlr_layer_shell_v1") else {
            bail!("Wayland compositor has no zwlr_layer_shell_v1");
        };
        state.compositor = Some(registry.bind(compositor_name, compositor_version.min(6), &qh, ()));
        state.layer_shell = Some(registry.bind(layer_name, layer_version.min(4), &qh, ()));
        if let Some((name, version)) = global(&state, "wp_viewporter") {
            state.viewporter = Some(registry.bind(name, version.min(1), &qh, ()));
        }
        let seat = global(&state, "wl_seat").map(|(name, version)| {
            registry.bind::<wl_seat::WlSeat, _, _>(name, version.min(9), &qh, ())
        });
        state.seat = seat;
        queue
            .roundtrip(&mut state)
            .map_err(|e| anyhow!("Wayland globals: {e}"))?;

        if state.outputs.is_empty() {
            return Err(NoOutput.into());
        }

        let compositor_ipc = Compositor::detect(|name| {
            state
                .outputs
                .iter()
                .any(|o| o.name.as_deref() == Some(name))
        });
        let preferred = compositor_ipc.focused_output();
        let chosen = preferred.as_ref().and_then(|preferred| {
            state
                .outputs
                .iter()
                .position(|o| o.name.as_deref() == Some(preferred.name.as_str()))
        });
        let (output_name, output_origin, scale) = match (&preferred, chosen) {
            (Some(preferred), _) => (preferred.name.clone(), preferred.origin, preferred.scale),
            (None, Some(index)) => {
                let output = &state.outputs[index];
                (
                    output.name.clone().unwrap_or_default(),
                    Vec2::ZERO,
                    f64::from(output.scale.max(1)),
                )
            }
            (None, None) => (String::new(), Vec2::ZERO, 1.),
        };
        let output = chosen
            .map(|index| &state.outputs[index])
            .or_else(|| state.outputs.first());
        let output_global = output.map(|o| o.global);
        let scale = if compositor_ipc.supports_surfaces() || preferred.is_some() {
            scale
        } else {
            f64::from(output.map_or(1, |o| o.scale).max(1))
        };

        let compositor = state.compositor.as_ref().unwrap().clone();
        let proxy = output.map(|o| o.proxy.clone());
        let zone = exclusive_zone(&compositor_ipc);
        let (overlay, (width, height)) =
            Overlay::open(&mut queue, &mut state, proxy.as_ref(), zone, scale)?;
        let buffer_scale = if overlay.viewport.is_some() {
            1
        } else {
            scale.ceil().max(1.0) as i32
        };
        let fallback = preferred.as_ref().map(|o| (o.width, o.height));
        let logical = match (width, height, fallback) {
            (w, h, _) if w > 0 && h > 0 => (w, h),
            (_, _, Some((w, h))) if w > 0. && h > 0. => (w.round() as u32, h.round() as u32),
            _ => (1, 1),
        };
        if let Some(viewport) = &overlay.viewport {
            viewport.set_destination(logical.0 as i32, logical.1 as i32);
        }
        let physical = physical_size(logical, scale, overlay.viewport.is_some());
        let dpi = if overlay.viewport.is_some() {
            scale
        } else {
            f64::from(buffer_scale)
        };
        state.sync_capture(&qh, compositor_ipc.capture_layout());
        let _ = conn.flush();
        let mut layer = Self {
            conn,
            queue,
            qh,
            state,
            overlay,
            side: None,
            retired: Vec::new(),
            pressed_on: None,
            refused: None,
            compositor,
            compositor_ipc,
            output_global,
            output_name,
            output_origin,
            logical,
            physical,
            scale,
            dpi,
            buffer_scale,
            last_region: None,
            pointer_inside: false,
            pointer_pos: None,
            pointer_down: false,
            handover_hold: false,
            override_cursor: None,
            global_cursor: None,
            motion: None,
            motion_cursor: None,
            motion_scale: 1.,
            calib_raw: 0.,
            calib_screen: 0.,
            motion_delta: Vec2::ZERO,
            input_warned: false,
            own_window: None,
            window_revision: None,
            pending_events: VecDeque::new(),
        };
        layer.refresh_cursor();
        Ok(layer)
    }

    pub fn physical_size(&self) -> (u32, u32) {
        self.physical
    }

    pub fn dpi(&self) -> f64 {
        self.dpi
    }

    fn raw_handles(&self, side: bool) -> Result<(NonNull<c_void>, NonNull<c_void>)> {
        let overlay = if side {
            &self.side.as_ref().context("no overlay beside her")?.overlay
        } else {
            &self.overlay
        };
        let display = self.conn.backend().display_ptr();
        let display = NonNull::new(display.cast())
            .ok_or_else(|| anyhow!("Wayland display pointer is null"))?;
        let surface = overlay.surface.id().as_ptr();
        let surface = NonNull::new(surface.cast())
            .ok_or_else(|| anyhow!("Wayland surface pointer is null"))?;
        Ok((display, surface))
    }

    fn drain(&mut self) -> Result<usize> {
        let mut total = 0;
        for _ in 0..16 {
            let dispatched = self
                .queue
                .dispatch_pending(&mut self.state)
                .map_err(|e| anyhow!("Wayland dispatch: {e}"))?;
            total += dispatched;
            let _ = self.conn.flush();
            let backend = self.conn.backend();
            let fd = backend.poll_fd();
            let mut poll = libc::pollfd {
                fd: std::os::fd::AsRawFd::as_raw_fd(&fd),
                events: libc::POLLIN,
                revents: 0,
            };
            let ready = unsafe { libc::poll(&mut poll, 1, 0) };
            if ready <= 0 || poll.revents & libc::POLLIN == 0 {
                break;
            }
            if let Some(guard) = self.conn.prepare_read() {
                match guard.read() {
                    Ok(count) => total += count,
                    Err(WaylandError::Io(error))
                        if error.kind() == std::io::ErrorKind::WouldBlock => {}
                    Err(error) => return Err(anyhow!("Wayland read: {error}")),
                }
            } else if dispatched == 0 {
                break;
            }
        }
        Ok(total)
    }

    pub fn poll(&mut self) -> Vec<Event> {
        if let Err(error) = self.drain() {
            eprintln!("Wayland connection: {error}");
            self.pending_events.push_back(Event::Closed);
        }
        // A partial IPC/Wayland match must not disable relative input. Drop
        // the device handles once exact tracking is available again.
        if self.compositor_ipc.supplies_cursor() || self.state.capture.is_some() {
            self.motion = None;
        } else {
            self.motion.get_or_insert_with(input::PointerInput::new);
        }
        let now = Instant::now();
        let raw_delta = self
            .motion
            .as_mut()
            .map(|motion| motion.poll(now))
            .unwrap_or(Vec2::ZERO);
        let motion_active = self
            .motion
            .as_ref()
            .is_some_and(input::PointerInput::active);
        if !self.input_warned
            && self
                .motion
                .as_ref()
                .is_some_and(input::PointerInput::blocked)
        {
            self.input_warned = true;
            eprintln!(
                "Desktop Migu: mouse input is not readable for Wayland cursor tracking. \
                 Run the installer with --input-access."
            );
        }
        self.motion_delta = Vec2::ZERO;
        let pointer_was_inside = self.pointer_inside;
        let mut exact_motion = Vec2::ZERO;
        let mut events = Vec::new();
        let factor = self.dpi as f32;
        let here = self.overlay.surface.id();
        let beside = self
            .side
            .as_ref()
            .map(|side| (side.overlay.surface.id(), side.output_origin));
        while let Some(input) = self.state.input.pop_front() {
            // Where a point on that surface lies on this overlay. Nothing is
            // known about the surfaces she has left.
            let shift = |surface: &ObjectId| match &beside {
                _ if *surface == here => Some(Vec2::ZERO),
                Some((side, origin)) if side == surface => Some(*origin - self.output_origin),
                _ => None,
            };
            match input {
                InputEvent::Leave(surface)
                    if surface != here
                        && self.pointer_down
                        && self.pressed_on.as_ref() == Some(&surface) =>
                {
                    // The hold was taken away, so no release will follow.
                    self.pointer_down = false;
                    self.pressed_on = None;
                    self.pointer_inside = false;
                    self.pointer_pos = None;
                    events.push(Event::Button(false));
                }
                InputEvent::Enter(surface, x, y) | InputEvent::Motion(surface, x, y) => {
                    let Some(shift) = shift(&surface) else {
                        continue;
                    };
                    let logical = Vec2::new(x as f32, y as f32) + shift;
                    let pos = logical * factor;
                    if self.pointer_inside
                        && let Some(previous) = self.pointer_pos
                    {
                        exact_motion += (pos - previous) / factor;
                    }
                    self.motion_cursor = Some(logical);
                    self.pointer_pos = Some(pos);
                    self.pointer_inside = true;
                    self.override_cursor = None;
                    events.push(Event::PointerMoved(pos));
                }
                InputEvent::Leave(surface) => {
                    if shift(&surface).is_none() {
                        continue;
                    }
                    if self.pointer_inside || self.pointer_down {
                        self.pointer_inside = false;
                        if !self.pointer_down {
                            self.pointer_pos = None;
                        }
                        events.push(Event::PointerLeft);
                    }
                }
                InputEvent::Button(surface, pressed) => {
                    self.pointer_down = pressed;
                    self.pressed_on = surface.filter(|_| pressed);
                    self.handover_hold = false;
                    events.push(Event::Button(pressed));
                }
            }
        }
        if motion_active
            && !pointer_was_inside
            && self.override_cursor.is_none()
            && !self.pointer_inside
            && !self.pointer_down
            && raw_delta != Vec2::ZERO
        {
            let size = Vec2::new(self.logical.0 as f32, self.logical.1 as f32);
            let base = self.motion_cursor.unwrap_or(size * 0.5);
            let max = (size - Vec2::ONE).max(Vec2::ZERO);
            // Raw counts are not pixels. Limit the estimated chase target's
            // travel, but let the recognizer see the entire relative stroke.
            self.motion_delta = raw_delta;
            let step = (raw_delta * self.motion_scale).clamp_length_max(16.);
            self.motion_cursor = Some((base + step).clamp(Vec2::ZERO, max));
        }
        if self.pointer_inside
            && pointer_was_inside
            && exact_motion.length() > 0.01
            && raw_delta.length() > 0.01
        {
            self.calib_raw += raw_delta.length();
            self.calib_screen += exact_motion.length();
            if self.calib_raw >= 60. && self.calib_screen >= 30. {
                let ratio = self.calib_screen / self.calib_raw;
                if (0.02..=20.).contains(&ratio) {
                    self.motion_scale = self.motion_scale * 0.65 + ratio * 0.35;
                }
                self.calib_raw = 0.;
                self.calib_screen = 0.;
            }
        } else if !self.pointer_inside {
            self.calib_raw = 0.;
            self.calib_screen = 0.;
        }
        if let Some(side) = &mut self.side {
            let id = side.overlay.layer_surface.id();
            if let Some((serial, width, height)) = self.state.take_configure(&id) {
                side.overlay.layer_surface.ack_configure(serial);
                side.stale |= (width, height) != side.logical;
            }
            side.stale |= self.state.closed.contains(&id);
            // Panels can move the overlay there without resizing it.
            match self.compositor_ipc.output(&side.output_name) {
                Some(output) => {
                    side.output_origin = output.origin;
                    side.stale |= (output.scale.max(1.) - side.scale).abs() > 1e-3;
                }
                None => side.stale = true,
            }
        }
        let id = self.overlay.layer_surface.id();
        if let Some((serial, width, height)) = self.state.take_configure(&id) {
            self.overlay.layer_surface.ack_configure(serial);
            let logical = match (width, height) {
                (w, h) if w > 0 && h > 0 => (w, h),
                _ => self.logical,
            };
            let changed = logical != self.logical;
            self.logical = logical;
            self.update_output_geometry();
            if changed {
                events.push(Event::Resized);
            }
        }
        if !self.compositor_ipc.supports_surfaces()
            && let Some(factor) = self.output_scale()
            && self.set_scale(f64::from(factor.max(1)))
        {
            events.push(Event::Resized);
        }
        self.refresh_cursor();
        while let Some(event) = self.pending_events.pop_front() {
            events.push(event);
        }
        if self.state.closed.contains(&id) {
            events.push(Event::Closed);
        }
        self.state.closed.clear();
        self.state.configure.clear();
        events
    }

    /// Whether a point, in pixels of this overlay, is on another output.
    pub fn beyond(&self, point: Vec2) -> bool {
        self.compositor_ipc
            .crossing(&self.output_name, self.global(point))
            .is_some()
    }

    /// The side on which the next output lies on the way to a point: 1 for
    /// the right, -1 for the left.
    pub fn doorway(&self, point: Vec2) -> Option<f32> {
        let (side, output) = self
            .compositor_ipc
            .neighbour(&self.output_name, self.global(point))?;
        (!self.refuses(&output)).then_some(side)
    }

    /// The output that continues this one on a side, at the height of a point
    /// if there is one. Also returns whether it reaches that height.
    pub fn beside(&self, side: f32, height: f32) -> Option<(Output, bool)> {
        let past = self.logical.0 as f32 + 1e5;
        let point = self.global(Vec2::new(0., height)) + Vec2::X * side * past;
        let (_, output) = self.compositor_ipc.neighbour(&self.output_name, point)?;
        let level = point.y >= output.origin.y - 64.
            && point.y < output.origin.y + output.height as f32 + 64.;
        (!self.refuses(&output)).then_some((output, level))
    }

    /// The output that a point, in pixels of this overlay, has moved on to.
    pub fn destination(&self, point: Vec2) -> Option<Output> {
        self.compositor_ipc
            .crossing(&self.output_name, self.global(point))
            .filter(|output| !self.refuses(output))
    }

    fn global(&self, point: Vec2) -> Vec2 {
        point / self.dpi as f32 + self.output_origin
    }

    fn refuses(&self, output: &Output) -> bool {
        // KWin can report a new monitor before Wayland does.
        let known = |o: &OutputBinding| o.name.as_ref() == Some(&output.name);
        !self.state.outputs.iter().any(known)
            || self
                .refused
                .as_ref()
                .is_some_and(|(name, at)| *name == output.name && at.elapsed() < REFUSAL)
    }

    /// Leave this output alone for a while.
    pub fn refuse(&mut self, output: &Output) {
        self.refused = Some((output.name.clone(), Instant::now()));
    }

    /// Whether the overlay beside her is on this output and in order.
    pub fn has_side(&self, output: &Output) -> bool {
        self.side
            .as_ref()
            .is_some_and(|side| side.output_name == output.name && !side.stale)
    }

    // A layer surface cannot change its output, so another one is open there
    // before she reaches it.
    pub fn open_side(&mut self, output: &Output) -> Result<()> {
        debug_assert!(self.side.is_none());
        let (output_global, proxy) = self
            .state
            .outputs
            .iter()
            .find(|o| o.name.as_deref() == Some(output.name.as_str()))
            .map(|o| (o.global, o.proxy.clone()))
            .context("Wayland does not know this monitor")?;
        let scale = output.scale.max(1.);
        let zone = exclusive_zone(&self.compositor_ipc);
        let (overlay, size) =
            Overlay::open(&mut self.queue, &mut self.state, Some(&proxy), zone, scale)?;
        let logical = if size.0 > 0 && size.1 > 0 {
            size
        } else {
            (output.width.round() as u32, output.height.round() as u32)
        };
        let dpi = if let Some(viewport) = &overlay.viewport {
            viewport.set_destination(logical.0 as i32, logical.1 as i32);
            scale
        } else {
            scale.ceil()
        };
        self.side = Some(Side {
            overlay,
            output_global,
            output_name: output.name.clone(),
            output_origin: output.origin,
            logical,
            scale,
            dpi,
            last_region: None,
            stale: false,
        });
        Ok(())
    }

    /// The size of the overlay beside her in pixels, and its density.
    pub fn side_size(&self) -> ((u32, u32), f64) {
        self.side.as_ref().map_or(((1, 1), 1.), |side| {
            let viewport = side.overlay.viewport.is_some();
            (physical_size(side.logical, side.scale, viewport), side.dpi)
        })
    }

    /// The same scene as in `view`, as seen through the overlay beside her.
    pub fn side_view(&self, view: &View) -> Option<View> {
        let side = self.side.as_ref()?;
        let ((width, height), dpi) = self.side_size();
        Some(View {
            size: [width, height],
            scale: view.scale * (dpi / self.dpi) as f32,
            origin: overlay_point(self.global(view.origin), side.output_origin, dpi),
            ..*view
        })
    }

    /// Make the overlay beside her the one she is on, and the other way round.
    /// Returns what a point, in pixels, has become.
    pub fn swap(&mut self, point: Vec2) -> Option<Vec2> {
        let output_global = self.output_global?;
        let mut side = self.side.take()?;
        let global = self.global(point);
        let pointer = self.pointer_pos.map(|p| self.global(p));
        let old = Side {
            dpi: self.dpi,
            output_global,
            output_name: std::mem::replace(&mut self.output_name, side.output_name),
            output_origin: std::mem::replace(&mut self.output_origin, side.output_origin),
            logical: std::mem::replace(&mut self.logical, side.logical),
            scale: std::mem::replace(&mut self.scale, side.scale),
            last_region: std::mem::replace(&mut self.last_region, side.last_region.take()),
            overlay: std::mem::replace(&mut self.overlay, side.overlay),
            stale: false,
        };
        self.output_global = Some(side.output_global);
        self.side = Some(old);
        self.refused = None;
        self.update_output_geometry();
        self.pointer_pos = pointer.map(|p| overlay_point(p, self.output_origin, self.dpi));
        self.override_cursor = None;
        self.own_window = None;
        self.window_revision = None;
        self.refresh_cursor();
        Some(overlay_point(global, self.output_origin, self.dpi))
    }

    /// Give up the overlay beside her. It stays until `forget`.
    pub fn close_side(&mut self) {
        if let Some(side) = self.side.take() {
            if self.pointer_down && self.pressed_on.as_ref() == Some(&side.overlay.surface.id()) {
                // Its positions stop here. Ask the compositor for them.
                self.pointer_inside = false;
                self.pointer_pos = None;
            }
            self.retired.push(side.overlay);
        }
    }

    /// The retired surface that still has to hear the button being let go.
    pub fn grabbed(&self) -> Option<usize> {
        let pressed = self.pressed_on.as_ref().filter(|_| self.pointer_down)?;
        self.retired.iter().position(|o| o.surface.id() == *pressed)
    }

    pub fn retired(&self) -> usize {
        self.retired.len()
    }

    /// Close a retired surface. Nothing may draw on it any more.
    pub fn forget(&mut self, index: usize) {
        self.retired.remove(index).destroy();
        let _ = self.conn.flush();
    }

    pub(super) fn same_output(&self, other: &Self) -> bool {
        self.output_global.is_some() && self.output_global == other.output_global
    }

    fn output_scale(&self) -> Option<i32> {
        let output = self
            .state
            .outputs
            .iter()
            .find(|o| Some(o.global) == self.output_global)
            .or_else(|| self.state.outputs.first())?;
        Some(output.scale)
    }

    fn set_scale(&mut self, scale: f64) -> bool {
        let scale = scale.max(1.0);
        if (scale - self.scale).abs() < 1e-3 {
            return false;
        }
        self.scale = scale;
        self.update_output_geometry();
        true
    }

    fn update_output_geometry(&mut self) {
        let logical = self.logical;
        self.physical = physical_size(logical, self.scale, self.overlay.viewport.is_some());
        self.buffer_scale = if self.overlay.viewport.is_some() {
            1
        } else {
            self.scale.ceil().max(1.0) as i32
        };
        self.dpi = if self.overlay.viewport.is_some() {
            self.scale
        } else {
            f64::from(self.buffer_scale)
        };
        self.overlay.surface.set_buffer_scale(self.buffer_scale);
        if let Some(viewport) = &self.overlay.viewport {
            viewport.set_destination(logical.0 as i32, logical.1 as i32);
        }
        if let Some(cursor) = &mut self.motion_cursor {
            let size = Vec2::new(logical.0 as f32, logical.1 as f32);
            *cursor = cursor.clamp(Vec2::ZERO, (size - Vec2::ONE).max(Vec2::ZERO));
        }
    }

    fn refresh_cursor(&mut self) {
        let global = if self.compositor_ipc.supplies_cursor() {
            self.compositor_ipc.cursor()
        } else {
            self.state
                .capture
                .as_ref()
                .and_then(capture::CursorCapture::global)
        };
        self.global_cursor =
            global.map(|global| overlay_point(global, self.output_origin, self.dpi));
    }

    pub fn reports_windows(&self) -> bool {
        matches!(self.compositor_ipc, Compositor::Kwin(_))
    }

    pub fn has_global_cursor(&self) -> bool {
        self.global_cursor.is_some()
    }

    pub fn remote_motion(&self) -> Option<(Vec2, Vec2)> {
        if self.pointer_inside
            || self.pointer_down
            || self.handover_hold
            || self.override_cursor.is_some()
            || self.global_cursor.is_some()
            || !self.motion.as_ref()?.active()
        {
            return None;
        }
        Some((self.motion_cursor? * self.dpi as f32, self.motion_delta))
    }

    pub fn cursor(&self) -> Option<Vec2> {
        let local = self
            .pointer_pos
            .filter(|_| self.pointer_inside || self.pointer_down);
        // KWin's global sample arrives over D-Bus, behind local grab events.
        if self.compositor_ipc.is_kwin() && local.is_some() {
            return local;
        }
        self.global_cursor.or(self.override_cursor).or(local)
    }

    pub fn button(&self) -> bool {
        self.pointer_down || self.handover_hold
    }

    pub fn begin_handover(&mut self) {
        self.handover_hold = true;
    }

    pub fn end_handover(&mut self) {
        self.handover_hold = false;
        self.override_cursor = None;
    }

    pub fn set_cursor_override(&mut self, cursor: Option<Vec2>) {
        self.override_cursor = cursor;
        if let Some(cursor) = cursor {
            self.motion_cursor = Some(cursor / self.dpi as f32);
        }
    }

    fn snapshot_windows(&mut self, seen: Option<u64>) -> Option<(Option<u64>, Vec<WindowRect>)> {
        if !self.compositor_ipc.supports_surfaces() {
            return None;
        }
        let (revision, snapshot) = self.compositor_ipc.snapshot(&self.output_name, seen)?;
        if let Some(output) = &snapshot.output {
            self.output_origin = output.origin;
            if output.scale > 0. && self.set_scale(output.scale) {
                self.pending_events.push_back(Event::Resized);
            }
        }
        if !snapshot.outputs.is_empty() {
            self.state.sync_capture(&self.qh, &snapshot.outputs);
            // The cached overlay point uses both the new layout and the new DPI.
            self.refresh_cursor();
        }
        self.own_window = snapshot.own;
        if let Some(cursor) = snapshot.cursor {
            self.global_cursor = Some(overlay_point(cursor, self.output_origin, self.dpi));
        }
        Some((
            revision,
            compositor::physical_windows(&snapshot, self.output_origin, self.dpi),
        ))
    }

    pub fn windows(&mut self) -> Option<Vec<WindowRect>> {
        let (revision, windows) = self.snapshot_windows(self.window_revision)?;
        self.window_revision = revision;
        Some(windows)
    }

    /// Convert a point in the tutorial window's physical pixels into the
    /// overlay's physical pixels. Hyprland knows the real pointer position;
    /// niri exposes our own window's geometry instead.
    pub fn locate_window_point(&mut self, point: Vec2, window_dpi: f64) -> Option<Vec2> {
        if self.own_window.is_none() && self.compositor_ipc.supports_surfaces() {
            // This one-off lookup supplies the tutorial geometry. Let the
            // desktop scan consume the same KWin generation afterwards.
            self.snapshot_windows(None);
        }
        if let Some(cursor) = self.global_cursor {
            return Some(cursor);
        }
        let own = self.own_window?;
        let logical = point / window_dpi as f32;
        let global = Vec2::new(own.left, own.top) + logical;
        Some((global - self.output_origin) * self.dpi as f32)
    }

    pub fn set_pointer_region(&mut self, rects: Option<&[(f32, f32, f32, f32)]>) {
        let rects = rects.unwrap_or_default();
        let origin = self.output_origin;
        let mut changed = apply_region(
            (&self.compositor, &self.qh),
            &self.overlay,
            (Vec2::ZERO, self.logical, self.dpi as f32),
            rects,
            &mut self.last_region,
        );
        if let Some(side) = &mut self.side {
            changed |= apply_region(
                (&self.compositor, &self.qh),
                &side.overlay,
                (side.output_origin - origin, side.logical, self.dpi as f32),
                rects,
                &mut side.last_region,
            );
        }
        if changed {
            let _ = self.conn.flush();
        }
    }
}

/// Let an overlay take clicks in these rectangles only. They are in pixels of
/// the overlay she is on, `shift` logical pixels away from this one.
fn apply_region(
    (compositor, qh): (&wl_compositor::WlCompositor, &QueueHandle<State>),
    overlay: &Overlay,
    (shift, size, factor): (Vec2, (u32, u32), f32),
    rects: &[(f32, f32, f32, f32)],
    last: &mut Option<Vec<(i32, i32, i32, i32)>>,
) -> bool {
    let mut known = Vec::new();
    for &(left, top, right, bottom) in rects {
        if !left.is_finite() || !top.is_finite() || !right.is_finite() || !bottom.is_finite() {
            continue;
        }
        let x = (left / factor - shift.x).floor().max(0.0) as i32;
        let y = (top / factor - shift.y).floor().max(0.0) as i32;
        let right = (right / factor - shift.x).ceil().min(size.0 as f32) as i32;
        let bottom = (bottom / factor - shift.y).ceil().min(size.1 as f32) as i32;
        let width = right - x;
        let height = bottom - y;
        if width > 0 && height > 0 {
            known.push((x, y, width, height));
        }
    }
    known.sort_unstable();
    known.dedup();
    if last.as_ref() == Some(&known) {
        return false;
    }
    let region = compositor.create_region(qh, ());
    for &(x, y, width, height) in &known {
        region.add(x, y, width, height);
    }
    overlay.surface.set_input_region(Some(&region));
    overlay.surface.commit();
    region.destroy();
    *last = Some(known);
    true
}

/// Zero stands on top of the panels, -1 covers them.
fn exclusive_zone(compositor: &Compositor) -> i32 {
    if compositor.respects_panels() { 0 } else { -1 }
}

fn overlay_point(global: Vec2, output_origin: Vec2, dpi: f64) -> Vec2 {
    (global - output_origin) * dpi as f32
}

fn physical_size(logical: (u32, u32), scale: f64, viewporter: bool) -> (u32, u32) {
    if viewporter {
        (
            ((logical.0 as f64 * scale).round() as u32).max(1),
            ((logical.1 as f64 * scale).round() as u32).max(1),
        )
    } else {
        let factor = scale.ceil().max(1.0) as u32;
        ((logical.0 * factor).max(1), (logical.1 * factor).max(1))
    }
}

/// Create a wgpu surface over a layer-shell surface. The layer must outlive
/// the returned surface; `Pane` and `Desktop` both hold the same handle.
pub fn create_wgpu_surface(
    instance: &wgpu::Instance,
    layer: &Rc<RefCell<Layer>>,
    side: bool,
) -> Result<wgpu::Surface<'static>> {
    let layer = layer.borrow();
    let (display, surface) = layer.raw_handles(side)?;
    let raw_display = RawDisplayHandle::Wayland(WaylandDisplayHandle::new(display));
    let raw_window = RawWindowHandle::Wayland(WaylandWindowHandle::new(surface));
    // SAFETY: the Wayland connection and wl_surface are owned by `Layer`,
    // which is kept alive by the `Rc` held alongside the returned surface.
    unsafe {
        instance
            .create_surface_unsafe(wgpu::SurfaceTargetUnsafe::RawHandle {
                raw_display_handle: raw_display,
                raw_window_handle: raw_window,
            })
            .map_err(|e| anyhow!("Wayland wgpu surface: {e}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn overlay_point_follows_output_origin_and_fractional_scale() {
        let origin = Vec2::new(1920., 0.);
        assert_eq!(
            overlay_point(Vec2::new(2060., 200.), origin, 1.5),
            Vec2::new(210., 300.)
        );
        assert_eq!(physical_size((1280, 720), 1.5, true), (1920, 1080));
        assert_eq!(physical_size((1280, 720), 1.5, false), (2560, 1440));
    }
}
