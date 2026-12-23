//! Click-safe global cursor tracking on niri. The compositor reports the
//! pointer position and hotspot through an `ext-image-copy-capture` cursor
//! session for each output, without capturing frames or taking input from
//! other surfaces.
use super::{State, compositor::Output};
use glam::Vec2;
use wayland_client::{
    Connection, Dispatch, QueueHandle,
    protocol::{wl_pointer, wl_registry},
};
use wayland_protocols::ext::{
    image_capture_source::v1::client::{
        ext_image_capture_source_v1::ExtImageCaptureSourceV1,
        ext_output_image_capture_source_manager_v1::ExtOutputImageCaptureSourceManagerV1,
    },
    image_copy_capture::v1::client::{
        ext_image_copy_capture_cursor_session_v1::{self, ExtImageCopyCaptureCursorSessionV1},
        ext_image_copy_capture_manager_v1::ExtImageCopyCaptureManagerV1,
    },
};

struct OutputSession {
    global: u32,
    name: String,
    info: Output,
}

#[derive(Default)]
pub(super) struct Tracking {
    active: Option<u32>,
    global: Option<Vec2>,
}

impl Tracking {
    fn position(&mut self, output: u32, info: &Output, x: i32, y: i32) {
        if let Some(global) = output_global(info, x, y) {
            self.active = Some(output);
            self.global = Some(global);
        }
    }

    fn leave(&mut self, output: u32) {
        if self.active == Some(output) {
            self.active = None;
            self.global = None;
        }
    }

    fn global(&self) -> Option<Vec2> {
        self.global
    }
}

/// Convert a cursor session position, in the output's display-oriented
/// physical pixels, into global logical desktop coordinates.
fn output_global(output: &Output, x: i32, y: i32) -> Option<Vec2> {
    if !(output.scale > 0.) {
        return None;
    }
    Some(output.origin + Vec2::new(x as f32, y as f32) / output.scale as f32)
}

pub struct CursorCapture {
    outputs: Vec<OutputSession>,
    tracking: Tracking,
    _manager: ExtImageCopyCaptureManagerV1,
    _source_manager: ExtOutputImageCaptureSourceManagerV1,
    _sources: Vec<ExtImageCaptureSourceV1>,
    _sessions: Vec<ExtImageCopyCaptureCursorSessionV1>,
}

impl CursorCapture {
    pub(super) fn connect(
        registry: &wl_registry::WlRegistry,
        globals: &[(u32, String, u32)],
        state: &State,
        qh: &QueueHandle<State>,
        layout: &[Output],
    ) -> Option<Self> {
        if layout.is_empty() {
            return None;
        }
        let global = |interface: &str| {
            globals
                .iter()
                .find(|(_, name, _)| name == interface)
                .map(|(name, _, version)| (*name, *version))
        };
        let (capture_name, capture_version) = global("ext_image_copy_capture_manager_v1")?;
        let (source_name, source_version) = global("ext_output_image_capture_source_manager_v1")?;
        let pointer: &wl_pointer::WlPointer = state.pointer.as_ref()?;
        let manager = registry.bind::<ExtImageCopyCaptureManagerV1, _, _>(
            capture_name,
            capture_version.min(1),
            qh,
            (),
        );
        let source_manager = registry.bind::<ExtOutputImageCaptureSourceManagerV1, _, _>(
            source_name,
            source_version.min(1),
            qh,
            (),
        );
        let mut outputs = Vec::new();
        let mut sources = Vec::new();
        let mut sessions = Vec::new();
        for binding in &state.outputs {
            let Some(name) = binding.name.as_deref() else {
                continue;
            };
            let Some(info) = layout.iter().find(|output| output.name == name) else {
                continue;
            };
            let source = source_manager.create_source(&binding.proxy, qh, ());
            let session =
                manager.create_pointer_cursor_session(&source, pointer, qh, binding.global);
            outputs.push(OutputSession {
                global: binding.global,
                name: name.to_owned(),
                info: info.clone(),
            });
            sources.push(source);
            sessions.push(session);
        }
        if sessions.is_empty() {
            return None;
        }
        trace(&format!(
            "cursor capture active on {} output(s)",
            sessions.len()
        ));
        Some(Self {
            outputs,
            tracking: Tracking::default(),
            _manager: manager,
            _source_manager: source_manager,
            _sources: sources,
            _sessions: sessions,
        })
    }

    pub(super) fn position(&mut self, output: u32, x: i32, y: i32) {
        if let Some(session) = self.outputs.iter().find(|entry| entry.global == output) {
            self.tracking.position(output, &session.info, x, y);
        }
    }

    pub(super) fn leave(&mut self, output: u32) {
        self.tracking.leave(output);
    }

    pub(super) fn global(&self) -> Option<Vec2> {
        self.tracking.global()
    }

    pub(super) fn update_outputs(&mut self, outputs: &[Output]) {
        if outputs.is_empty() {
            return;
        }
        for session in &mut self.outputs {
            if let Some(info) = outputs.iter().find(|output| output.name == session.name) {
                session.info = info.clone();
            }
        }
        if let Some(active) = self.tracking.active
            && let Some(session) = self.outputs.iter().find(|entry| entry.global == active)
            && !outputs.iter().any(|output| output.name == session.name)
        {
            self.tracking = Tracking::default();
        }
    }
}

impl Dispatch<ExtImageCopyCaptureCursorSessionV1, u32> for State {
    fn event(
        state: &mut Self,
        _: &ExtImageCopyCaptureCursorSessionV1,
        event: ext_image_copy_capture_cursor_session_v1::Event,
        output: &u32,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            ext_image_copy_capture_cursor_session_v1::Event::Position { x, y } => {
                state.input.push_back(super::InputEvent::CapturePosition {
                    output: *output,
                    x,
                    y,
                });
            }
            ext_image_copy_capture_cursor_session_v1::Event::Leave => {
                state
                    .input
                    .push_back(super::InputEvent::CaptureLeave { output: *output });
            }
            _ => {}
        }
    }
}

wayland_client::delegate_noop!(State: ignore ExtImageCopyCaptureManagerV1);
wayland_client::delegate_noop!(State: ignore ExtOutputImageCaptureSourceManagerV1);
wayland_client::delegate_noop!(State: ignore ExtImageCaptureSourceV1);

fn trace(message: &str) {
    if std::env::var_os("MIGU_TRACE").is_some() {
        eprintln!("[migu] {message}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn output(name: &str, origin: Vec2, scale: f64) -> Output {
        Output {
            name: name.into(),
            origin,
            width: 1280.,
            height: 720.,
            scale,
        }
    }

    #[test]
    fn session_position_uses_output_origin_and_fractional_scale() {
        let right = output("DP-2", Vec2::new(1920., 0.), 1.5);
        let global = output_global(&right, 210, 300).unwrap();
        assert_eq!(global, Vec2::new(2060., 200.));
        // Same output as the overlay at its own scale lands on the exact
        // physical pixel the session reported.
        let overlay_origin = Vec2::new(1920., 0.);
        let dpi = 1.5;
        assert_eq!(
            (global - overlay_origin) * dpi as f32,
            Vec2::new(210., 300.)
        );
        // An output left of the overlay has a negative logical origin.
        let left = output("DP-1", Vec2::new(-1280., 0.), 1.25);
        assert_eq!(
            output_global(&left, 100, 50).unwrap(),
            Vec2::new(-1200., 40.)
        );
    }

    #[test]
    fn session_position_rejects_nonpositive_scale() {
        let broken = output("DP-1", Vec2::ZERO, 0.);
        assert_eq!(output_global(&broken, 10, 10), None);
    }

    #[test]
    fn leaving_another_output_keeps_the_active_position() {
        let a = output("DP-1", Vec2::ZERO, 1.);
        let b = output("DP-2", Vec2::new(1280., 0.), 1.);
        let mut tracking = Tracking::default();
        tracking.position(1, &a, 100, 200);
        tracking.position(2, &b, 40, 60);
        assert_eq!(tracking.global(), Some(Vec2::new(1320., 60.)));
        tracking.leave(1);
        assert_eq!(tracking.global(), Some(Vec2::new(1320., 60.)));
        tracking.leave(2);
        assert_eq!(tracking.global(), None);
    }

    #[test]
    fn new_output_position_wins_over_an_older_leave_in_either_order() {
        let a = output("DP-1", Vec2::ZERO, 1.);
        let b = output("DP-2", Vec2::new(1280., 0.), 1.5);
        let mut tracking = Tracking::default();
        tracking.position(1, &a, 100, 200);
        tracking.position(2, &b, 210, 300);
        tracking.leave(1);
        assert_eq!(tracking.global(), Some(Vec2::new(1420., 200.)));

        tracking.leave(2);
        tracking.position(1, &a, 100, 200);
        assert_eq!(tracking.global(), Some(Vec2::new(100., 200.)));
        tracking.leave(2);
        assert_eq!(tracking.global(), Some(Vec2::new(100., 200.)));
    }
}
