//! Click-safe global cursor tracking on niri. The compositor reports the
//! pointer position and hotspot through an `ext-image-copy-capture` cursor
//! session for each output, without capturing frames or taking input from
//! other surfaces.
use super::{State, compositor::Output};
use glam::Vec2;
use wayland_client::{Connection, Dispatch, QueueHandle};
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
    info: Output,
    session: ExtImageCopyCaptureCursorSessionV1,
    source: ExtImageCaptureSourceV1,
}

impl Drop for OutputSession {
    fn drop(&mut self) {
        self.session.destroy();
        self.source.destroy();
    }
}

/// Convert a cursor session position, in the output's display-oriented
/// physical pixels, into global logical desktop coordinates.
fn output_global(output: &Output, x: i32, y: i32) -> Option<Vec2> {
    if output.scale <= 0. || !output.scale.is_finite() {
        return None;
    }
    Some(output.origin + Vec2::new(x as f32, y as f32) / output.scale as f32)
}

pub(super) struct CursorCapture {
    outputs: Vec<OutputSession>,
    // Keep the local sample. The output can move or change scale without
    // the compositor sending another position event.
    last: Option<(u32, i32, i32)>,
}

impl State {
    pub(super) fn sync_capture(&mut self, qh: &QueueHandle<Self>, layout: &[Output]) {
        // Registry and IPC updates can arrive in either order. Use relative
        // input until every active output has a named Wayland binding.
        if layout.is_empty() || layout.len() != self.outputs.len() {
            self.capture = None;
            return;
        }
        // Removal invalidates the sessions in the registry handler, even
        // if a new output immediately takes the same name.
        if let Some(capture) = &mut self.capture
            && capture.update_layout(layout)
        {
            return;
        }
        self.capture = CursorCapture::connect(self, qh, layout);
    }
}

impl CursorCapture {
    fn update_layout(&mut self, layout: &[Output]) -> bool {
        if self.outputs.len() != layout.len() {
            return false;
        }
        for entry in &mut self.outputs {
            let Some(info) = layout.iter().find(|o| o.name == entry.info.name) else {
                return false;
            };
            if entry.info != *info {
                entry.info.clone_from(info);
            }
        }
        true
    }

    fn connect(state: &State, qh: &QueueHandle<State>, layout: &[Output]) -> Option<Self> {
        let registry = state.registry.as_ref()?;
        let pointer = state.pointer.as_ref()?;
        let global = |interface: &str| {
            state
                .globals
                .iter()
                .find(|(_, name, _)| name == interface)
                .map(|t| t.0)
        };
        let capture_name = global("ext_image_copy_capture_manager_v1")?;
        let source_name = global("ext_output_image_capture_source_manager_v1")?;
        // Validate the entire layout before creating any protocol objects.
        let bindings = layout
            .iter()
            .map(|info| {
                let binding = state
                    .outputs
                    .iter()
                    .find(|o| o.name.as_deref() == Some(info.name.as_str()))?;
                Some((binding, info))
            })
            .collect::<Option<Vec<_>>>()?;
        let manager = registry.bind::<ExtImageCopyCaptureManagerV1, _, _>(capture_name, 1, qh, ());
        let source_manager =
            registry.bind::<ExtOutputImageCaptureSourceManagerV1, _, _>(source_name, 1, qh, ());
        let mut outputs = Vec::new();
        for (binding, info) in bindings {
            let source = source_manager.create_source(&binding.proxy, qh, ());
            let session =
                manager.create_pointer_cursor_session(&source, pointer, qh, binding.global);
            outputs.push(OutputSession {
                global: binding.global,
                info: info.clone(),
                session,
                source,
            });
        }
        source_manager.destroy();
        manager.destroy();
        trace(&format!(
            "cursor capture active on {} output(s)",
            outputs.len()
        ));
        Some(Self {
            outputs,
            last: None,
        })
    }

    pub(super) fn global(&self) -> Option<Vec2> {
        let (global, x, y) = self.last?;
        let entry = self.outputs.iter().find(|s| s.global == global)?;
        output_global(&entry.info, x, y)
    }
}

impl Dispatch<ExtImageCopyCaptureCursorSessionV1, u32> for State {
    fn event(
        state: &mut Self,
        session: &ExtImageCopyCaptureCursorSessionV1,
        event: ext_image_copy_capture_cursor_session_v1::Event,
        output: &u32,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let Some(capture) = &mut state.capture else {
            return;
        };
        // A queued event from an earlier layout must not affect a new session.
        if !capture
            .outputs
            .iter()
            .any(|entry| &entry.session == session)
        {
            return;
        }
        match event {
            ext_image_copy_capture_cursor_session_v1::Event::Position { x, y } => {
                capture.last = Some((*output, x, y));
            }
            ext_image_copy_capture_cursor_session_v1::Event::Leave
                if capture.last.is_some_and(|(id, _, _)| id == *output) =>
            {
                capture.last = None;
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
    use ext_image_copy_capture_cursor_session_v1::Event as CursorEvent;
    use std::os::unix::net::UnixStream;
    use wayland_client::protocol::{wl_output, wl_registry, wl_seat};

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

    // Use real client proxies but drive registry and cursor events ourselves.
    // No compositor, screen contents or input devices are required.
    struct Display {
        conn: Connection,
        _server: UnixStream,
        qh: QueueHandle<State>,
        state: State,
    }

    impl Display {
        fn new() -> Self {
            let (client, server) = UnixStream::pair().unwrap();
            let conn = Connection::from_socket(client).unwrap();
            let qh = conn.new_event_queue::<State>().handle();
            let registry = conn.display().get_registry(&qh, ());
            let seat = registry.bind::<wl_seat::WlSeat, _, _>(1, 7, &qh, ());
            let state = State {
                pointer: Some(seat.get_pointer(&qh, ())),
                registry: Some(registry),
                globals: vec![
                    (3, "ext_image_copy_capture_manager_v1".into(), 1),
                    (4, "ext_output_image_capture_source_manager_v1".into(), 1),
                ],
                ..State::default()
            };
            Self {
                conn,
                _server: server,
                qh,
                state,
            }
        }

        fn registry(&mut self, event: wl_registry::Event) {
            let registry = self.state.registry.clone().unwrap();
            State::event(&mut self.state, &registry, event, &(), &self.conn, &self.qh);
        }

        fn add(&mut self, id: u32, name: &str) {
            self.registry(wl_registry::Event::Global {
                name: id,
                interface: "wl_output".into(),
                version: 4,
            });
            let proxy = self.state.outputs.last().unwrap().proxy.clone();
            State::event(
                &mut self.state,
                &proxy,
                wl_output::Event::Name { name: name.into() },
                &id,
                &self.conn,
                &self.qh,
            );
        }

        fn sync(&mut self, layout: &[Output]) {
            self.state.sync_capture(&self.qh, layout);
        }

        fn cursor(&mut self, id: u32, event: CursorEvent) {
            let proxy = self
                .state
                .capture
                .as_ref()
                .unwrap()
                .outputs
                .iter()
                .find(|o| o.global == id)
                .unwrap()
                .session
                .clone();
            State::event(&mut self.state, &proxy, event, &id, &self.conn, &self.qh);
        }

        fn global(&self) -> Option<Vec2> {
            self.state.capture.as_ref()?.global()
        }
    }

    #[test]
    fn unsupported_protocol_and_partial_bindings_keep_relative_input() {
        let mut display = Display::new();
        let a = output("DP-1", Vec2::ZERO, 1.);
        let b = output("DP-2", Vec2::new(1280., 0.), 1.);
        display.add(2, "DP-1");
        display.sync(&[a.clone(), b.clone()]);
        assert!(display.state.capture.is_none());
        display.sync(&[b]);
        assert!(display.state.capture.is_none());
        display.state.globals.clear();
        display.sync(&[a]);
        assert!(display.state.capture.is_none());
    }

    #[test]
    fn stationary_cursor_follows_origin_and_scale_changes() {
        let mut display = Display::new();
        display.add(2, "DP-1");
        display.sync(&[output("DP-1", Vec2::ZERO, 1.)]);
        display.cursor(2, CursorEvent::Position { x: 140, y: 420 });
        let origin = Vec2::new(1280., 0.);
        display.sync(&[output("DP-1", origin, 1.)]);
        assert_eq!(display.global(), Some(Vec2::new(1420., 420.)));
        display.sync(&[output("DP-1", origin, 2.)]);
        assert_eq!(display.global(), Some(Vec2::new(1350., 210.)));
    }

    #[test]
    fn hotplug_rebinds_sessions_and_ignores_a_late_leave_from_another_output() {
        let mut display = Display::new();
        let a = output("DP-1", Vec2::ZERO, 1.);
        let b = output("DP-2", Vec2::new(1280., 0.), 1.5);
        display.add(2, "DP-1");
        display.sync(std::slice::from_ref(&a));
        display.cursor(2, CursorEvent::Position { x: 100, y: 200 });
        assert_eq!(display.global(), Some(Vec2::new(100., 200.)));

        display.add(5, "DP-2");
        display.sync(std::slice::from_ref(&a));
        assert!(display.state.capture.is_none());
        let both = [a.clone(), b];
        display.sync(&both);
        display.cursor(2, CursorEvent::Position { x: 100, y: 200 });
        display.cursor(5, CursorEvent::Position { x: 210, y: 300 });
        display.cursor(2, CursorEvent::Leave);
        assert_eq!(display.global(), Some(Vec2::new(1420., 200.)));

        display.registry(wl_registry::Event::GlobalRemove { name: 5 });
        assert_eq!(display.global(), None);
        display.sync(std::slice::from_ref(&a));
        display.sync(&both);
        assert!(display.state.capture.is_none());
        display.add(6, "DP-2");
        display.sync(&both);
        display.cursor(6, CursorEvent::Position { x: 60, y: 90 });
        assert_eq!(display.global(), Some(Vec2::new(1320., 60.)));
        display.cursor(6, CursorEvent::Leave);
        display.cursor(2, CursorEvent::Position { x: 17, y: 100 });
        assert_eq!(display.global(), Some(Vec2::new(17., 100.)));
    }
}
