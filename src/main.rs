#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod acting;
#[cfg(target_os = "linux")]
mod appimage;
mod audio;
mod autostart;
mod brain;
mod calendar;
mod company;
mod contact;
mod desktop;
mod doodles;
mod effects;
mod foley;
mod gesture;
mod guide;
mod instance;
mod ledges;
mod lesson;
mod pet;
mod physics;
mod render;
#[cfg(target_os = "macos")]
mod reopen;
mod rig;
mod settings;
mod staging;
mod strings;
mod suspension;
mod tails;
#[cfg(test)]
mod tests;
mod text;
mod timing;
mod touch;
mod tray;
mod tutorial;
mod update;
mod voice;

use anyhow::{Context, Result};
use desktop::{Desktop, DisplayUse};
use glam::Vec2;
use guide::{Card, Guide};
use lesson::Lesson;
use pet::Pet;
use render::{Renderer, View};
use rig::Rig;
use settings::Settings;
use std::{
    rc::Rc,
    sync::Arc,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use strings::Language;
use tray::{Command, Proxy, Tray};
use tutorial::Tutorial;
use winit::{
    application::ApplicationHandler,
    dpi::{LogicalSize, PhysicalSize},
    event::{ElementState, MouseButton, WindowEvent},
    event_loop::{ActiveEventLoop, ControlFlow, EventLoop},
    keyboard::{Key, KeyCode, NamedKey},
    window::{Window, WindowId},
};

#[cfg(target_os = "linux")]
use std::cell::RefCell;

/// The native surface behind a pane: an ordinary winit window or the Wayland
/// layer-shell overlay that acts as the desktop window.
#[derive(Clone)]
enum PaneTarget {
    Window(Arc<Window>),
    #[cfg(target_os = "linux")]
    Layer(Rc<RefCell<desktop::wayland::Layer>>),
    /// The overlay it keeps on the next monitor.
    #[cfg(target_os = "linux")]
    Side(Rc<RefCell<desktop::wayland::Layer>>),
}
impl PaneTarget {
    fn size(&self) -> PhysicalSize<u32> {
        match self {
            Self::Window(window) => window.inner_size(),
            #[cfg(target_os = "linux")]
            Self::Layer(layer) => {
                let (width, height) = layer.borrow().physical_size();
                PhysicalSize::new(width, height)
            }
            #[cfg(target_os = "linux")]
            Self::Side(layer) => {
                let ((width, height), _) = layer.borrow().side_size();
                PhysicalSize::new(width, height)
            }
        }
    }
    fn scale_factor(&self) -> f64 {
        match self {
            Self::Window(window) => window.scale_factor(),
            #[cfg(target_os = "linux")]
            Self::Layer(layer) => layer.borrow().dpi(),
            #[cfg(target_os = "linux")]
            Self::Side(layer) => layer.borrow().side_size().1,
        }
    }
    fn create_surface(&self, instance: &wgpu::Instance) -> Result<wgpu::Surface<'static>> {
        match self {
            Self::Window(window) => Ok(instance.create_surface(window.clone())?),
            #[cfg(target_os = "linux")]
            Self::Layer(layer) => desktop::wayland::create_wgpu_surface(instance, layer, false),
            #[cfg(target_os = "linux")]
            Self::Side(layer) => desktop::wayland::create_wgpu_surface(instance, layer, true),
        }
    }
    fn request_redraw(&self) {
        if let Some(window) = self.winit_window() {
            window.request_redraw();
        }
    }
    fn set_visible(&self, visible: bool) {
        if let Some(window) = self.winit_window() {
            window.set_visible(visible);
        }
    }
    fn set_cursor_hittest(&self, hit: bool) -> Result<()> {
        if let Some(window) = self.winit_window() {
            window.set_cursor_hittest(hit)?;
        }
        Ok(())
    }
    fn window_id(&self) -> Option<WindowId> {
        match self {
            Self::Window(window) => Some(window.id()),
            #[cfg(target_os = "linux")]
            Self::Layer(_) | Self::Side(_) => None,
        }
    }
    fn winit_window(&self) -> Option<&Arc<Window>> {
        match self {
            Self::Window(window) => Some(window),
            #[cfg(target_os = "linux")]
            Self::Layer(_) | Self::Side(_) => None,
        }
    }
    fn is_layer(&self) -> bool {
        match self {
            Self::Window(_) => false,
            #[cfg(target_os = "linux")]
            Self::Layer(_) | Self::Side(_) => true,
        }
    }
}

fn surface_format(
    formats: &[wgpu::TextureFormat],
    transparent: bool,
) -> Option<wgpu::TextureFormat> {
    use wgpu::TextureFormat::*;

    // Mesa can list Rgba16Unorm before the 8-bit formats. Stick to blendable
    // formats supported by the default device, in the same order for both panes.
    [
        Bgra8Unorm,
        Rgba8Unorm,
        Bgra8UnormSrgb,
        Rgba8UnormSrgb,
        Rgba16Float,
        Rgb10a2Unorm, // Two alpha bits are only enough for an opaque window.
    ]
    .into_iter()
    .find(|&format| (!transparent || format != Rgb10a2Unorm) && formats.contains(&format))
}

// Only retry failures specific to the overlay. A broken model, device or
// ordinary window must still return the original error.
#[cfg(target_os = "linux")]
#[derive(Debug)]
struct OverlayUnavailable;

#[cfg(target_os = "linux")]
impl std::fmt::Display for OverlayUnavailable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Desktop overlay unavailable")
    }
}

#[cfg(target_os = "linux")]
fn with_window_fallback(result: Result<()>, windowed: impl FnOnce() -> Result<()>) -> Result<()> {
    match result {
        Err(error) if error.is::<OverlayUnavailable>() => {
            eprintln!("{error:#}. Opening in a window.");
            windowed().with_context(|| format!("Windowed startup also failed after {error:#}"))
        }
        other => other,
    }
}

#[cfg(target_os = "linux")]
fn isolated_surface_error(count: usize, error: &anyhow::Error) -> bool {
    // Outdated and lost surfaces are reconfigured by draw(). An output
    // disconnect (desktop::Lost) or an exhausted device affects the group.
    count > 1 && matches!(error.downcast_ref(), Some(wgpu::SurfaceError::Other))
}

/// A native surface and what it shows.
struct Pane {
    // The surface must drop before the Wayland layer it was created from.
    surface: wgpu::Surface<'static>,
    target: PaneTarget,
    config: wgpu::SurfaceConfiguration,
}
impl Pane {
    // wgpu reports configuration failures through the device error sink. Its
    // default handler panics, which turned a compositor/driver mismatch into
    // an application crash before we could choose another backend.
    fn configure(
        surface: &wgpu::Surface<'_>,
        device: &wgpu::Device,
        config: &wgpu::SurfaceConfiguration,
    ) -> Result<()> {
        device.push_error_scope(wgpu::ErrorFilter::Validation);
        surface.configure(device, config);
        if let Some(error) = pollster::block_on(device.pop_error_scope()) {
            anyhow::bail!("Could not configure the graphics surface: {error}");
        }
        Ok(())
    }

    fn new(
        target: PaneTarget,
        surface: wgpu::Surface<'static>,
        adapter: &wgpu::Adapter,
        device: &wgpu::Device,
        transparent: bool,
    ) -> Result<Self> {
        let size = target.size();
        let mut config = surface
            .get_default_config(adapter, size.width.max(1), size.height.max(1))
            .context("No supported window format")?;
        let capabilities = surface.get_capabilities(adapter);
        if transparent {
            use wgpu::CompositeAlphaMode::{PostMultiplied, PreMultiplied};
            // On X11, Vulkan can inherit the alpha channel from the
            // transparent 32-bit visual selected by winit.
            let alpha = [
                PreMultiplied,
                PostMultiplied,
                #[cfg(target_os = "linux")]
                wgpu::CompositeAlphaMode::Inherit,
            ]
            .into_iter()
            .find(|a| capabilities.alpha_modes.contains(a));
            #[cfg(target_os = "linux")]
            let alpha =
                alpha.or_else(|| desktop::x11_opaque_alpha(target.winit_window()?, adapter));
            config.alpha_mode = alpha.context("Transparent window unavailable. Try --windowed")?;
        }
        config.format = surface_format(&capabilities.formats, transparent)
            .context("No compatible window format")?;
        config.present_mode = wgpu::PresentMode::Fifo;
        // The overlay only draws when something changed. Waiting in line for
        // the screen would leave her a frame further behind a moving window.
        if target.is_layer()
            && capabilities
                .present_modes
                .contains(&wgpu::PresentMode::Mailbox)
        {
            config.present_mode = wgpu::PresentMode::Mailbox;
        }
        config.desired_maximum_frame_latency = 1;
        Self::configure(&surface, device, &config)?;
        Ok(Self {
            surface,
            target,
            config,
        })
    }
    fn size(&self) -> [u32; 2] {
        [self.config.width, self.config.height]
    }
    fn dpi(&self) -> f32 {
        self.target.scale_factor() as f32
    }
    fn scale_factor(&self) -> f64 {
        self.target.scale_factor()
    }
    /// Returns false while there is nothing to draw on.
    fn resize(&mut self, device: &wgpu::Device) -> bool {
        let size = self.target.size();
        if size.width == 0 || size.height == 0 {
            return false;
        }
        let old = self.config.clone();
        self.config.width = size.width;
        self.config.height = size.height;
        if let Err(error) = Self::configure(&self.surface, device, &self.config) {
            self.config = old;
            eprintln!("{error:#}");
            return false;
        }
        true
    }
    fn request_redraw(&self) {
        self.target.request_redraw();
    }
    fn set_visible(&self, visible: bool) {
        self.target.set_visible(visible);
    }
    fn window_id(&self) -> Option<WindowId> {
        self.target.window_id()
    }
    fn winit_window(&self) -> Option<&Arc<Window>> {
        self.target.winit_window()
    }
    fn is_layer(&self) -> bool {
        self.target.is_layer()
    }
}

// The tutorial window, once she has been lifted out of it.
struct Leaving {
    pane: Pane,
    view: View,
    tutorial: Tutorial,
    age: f32,
    hidden: bool,
}
// Both windows show her at the same place for a moment, so she never blinks
// while the system puts the new one on screen.
const OVERLAP: f32 = 0.12;
// Room for all of her past the edge of a monitor, in units of her world.
#[cfg(target_os = "linux")]
const SPILL: f32 = 3.;

/// The part of her that shows on the next monitor, on an overlay of its own.
#[cfg(target_os = "linux")]
struct Side {
    pane: Pane,
    // When it was last of use.
    used: Instant,
    blank: bool,
}

struct Stage {
    pane: Pane,
    #[cfg(target_os = "linux")]
    side: Option<Side>,
    // Overlays that are no longer of use, in step with those of the layer.
    #[cfg(target_os = "linux")]
    retired: Vec<Pane>,
    desktop: Option<Desktop>,
    // Her transparent desktop window, hidden while the tutorial is open.
    waiting: Option<(Pane, Desktop)>,
    leaving: Option<Leaving>,
    renderer: Renderer,
    view: View,
    // Each window needs its own drawing cache. The device and model are shared.
    instance: wgpu::Instance,
    adapter: wgpu::Adapter,
    rig: Rc<Rig>,
    pet: Pet,
    touch: touch::TouchInput,
    // When the mouse was last heard of.
    seen: f32,
    start: Instant,
    last: Instant,
    next: Instant,
    hidden: bool,
    settings: Settings,
    tutorial: Option<Tutorial>,
    output: Option<audio::Output>,
    retry_audio: Instant,
    // She last moved with a window or the hand between two drawings.
    slid: Option<Instant>,
    shown: [Vec2; 4],
    // Something other than her movement calls for a new picture.
    redraw: bool,
    // Fields drop in order. The graphics driver still talks to the overlay's
    // Wayland connection while it shuts down, so that has to go last.
    #[cfg(target_os = "linux")]
    _layer: Option<Rc<RefCell<desktop::wayland::Layer>>>,
}
impl Stage {
    /// On the desktop, `lesson` is the ordinary window for the tutorial.
    /// Without a desktop, everything happens in `window`.
    async fn new(
        window: Option<Arc<Window>>,
        mut desktop: Option<Desktop>,
        lesson: Option<Arc<Window>>,
        settings: Settings,
        santa: bool,
        language: Option<Language>,
        others: &[Stage],
    ) -> Result<Self> {
        #[cfg(target_os = "linux")]
        let layer = desktop.as_ref().and_then(Desktop::layer);
        let transparent = desktop.is_some();
        let instance = others.first().map_or_else(
            || desktop::instance(transparent),
            |first| first.instance.clone(),
        );
        let home = if let Some(window) = window {
            PaneTarget::Window(window)
        } else {
            #[cfg(target_os = "linux")]
            {
                let layer = desktop
                    .as_ref()
                    .and_then(Desktop::layer)
                    .context("Wayland desktop layer missing")?;
                PaneTarget::Layer(layer)
            }
            #[cfg(not(target_os = "linux"))]
            {
                anyhow::bail!("desktop window missing")
            }
        };
        if transparent {
            home.set_cursor_hittest(false)?;
        }
        let surface = home.create_surface(&instance)?;
        // A second launch may target a different output. Check presentation
        // support before sharing the first window's GPU with the new surface.
        #[cfg(windows)]
        let display = desktop.as_ref().and_then(desktop::DisplayGpu::for_desktop);
        #[cfg(windows)]
        let shared = others.iter().find(|s| {
            display.as_ref().is_none_or(|gpu| gpu.matches(&s.adapter))
                && s.adapter.is_surface_supported(&surface)
        });
        #[cfg(not(windows))]
        let shared = others.first();
        #[cfg(target_os = "linux")]
        let shared = shared.filter(|stage| stage.adapter.is_surface_supported(&surface));
        let (adapter, device, queue) = if let Some(first) = shared {
            (
                first.adapter.clone(),
                first.renderer.d.clone(),
                first.renderer.q.clone(),
            )
        } else {
            #[cfg(windows)]
            let adapter = desktop::display_adapter(&instance, &surface, display.as_ref()).await?;
            #[cfg(not(windows))]
            let adapter = render::adapter(&instance, Some(&surface)).await?;
            #[cfg(target_os = "linux")]
            let adapter = if transparent && !home.is_layer() {
                desktop::x11_adapter(&instance, &surface, adapter).context(OverlayUnavailable)?
            } else {
                adapter
            };
            let (device, queue) = adapter.request_device(&Default::default()).await?;
            (adapter, device, queue)
        };
        let rig = match others.first() {
            Some(stage) => stage.rig.clone(),
            None => Rc::new(Rig::for_christmas(santa)?),
        };
        // Both panes must work on the same device. In particular the lesson
        // can use an ordinary Wayland window while the desktop uses a layer.
        let open = |surface, adapter: &wgpu::Adapter, device: &wgpu::Device| -> Result<_> {
            let pane = Pane::new(home.clone(), surface, adapter, device, transparent)?;
            let Some(window) = &lesson else {
                return Ok((pane, None));
            };
            let target = PaneTarget::Window(window.clone());
            let surface = target.create_surface(&instance)?;
            let front = Pane::new(target, surface, adapter, device, false)?;
            anyhow::ensure!(
                front.config.format == pane.config.format,
                "The two windows need different formats"
            );
            Ok((front, Some(pane)))
        };
        let panes = open(surface, &adapter, &device);
        #[cfg(target_os = "linux")]
        let setup = match panes {
            // A driver can advertise Vulkan presentation support but reject
            // the queue when we configure the swapchain. Try EGL once.
            Err(error)
                if !home.is_layer() && adapter.get_info().backend == wgpu::Backend::Vulkan =>
            {
                let retry = async {
                    let surface = home.create_surface(&instance)?;
                    let gl = render::gl_adapter(&instance, &surface)
                        .context("No compatible OpenGL adapter")?;
                    let (device, queue) = gl.request_device(&Default::default()).await?;
                    let panes = open(surface, &gl, &device)?;
                    eprintln!("Vulkan could not configure the window ({error:#}). Using OpenGL.");
                    Ok::<_, anyhow::Error>((gl, device, queue, panes))
                };
                retry
                    .await
                    .with_context(|| format!("OpenGL fallback failed after {error:#}"))
            }
            other => other.map(|panes| (adapter, device, queue, panes)),
        };
        #[cfg(target_os = "linux")]
        let (adapter, device, queue, (pane, waiting)) = if transparent {
            setup.context(OverlayUnavailable)?
        } else {
            setup?
        };
        #[cfg(not(target_os = "linux"))]
        let (pane, waiting) = panes?;
        let waiting = waiting.and_then(|home| desktop.take().map(|desktop| (home, desktop)));
        #[cfg(target_os = "linux")]
        if std::env::var_os("MIGU_TRACE").is_some() {
            let info = adapter.get_info();
            eprintln!(
                "[migu] {} ({:?}, {}), overlay: {transparent}, alpha: {:?}",
                info.name,
                info.backend,
                info.driver,
                pane.surface.get_capabilities(&adapter).alpha_modes
            );
        }
        let card = language.map(|_| Card::new(pane.size(), pane.dpi()));
        let zoom = if language.is_some() {
            1.
        } else {
            settings.zoom()
        };
        let (view, limits) = stage(&pane, desktop.as_ref(), waiting.as_ref(), zoom);
        let mut pet = Pet::new(
            &rig,
            SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos() as u64,
            limits,
        );
        pet.set_mouse_shake_calls(settings.mouse_shake_calls);
        if let Some(home) = &desktop {
            let neighbors = others.iter().filter_map(|peer| {
                home.same_screen(peer.desktop.as_ref()?)
                    .then_some(peer.pet.brain.x)
            });
            pet.brain.x = company::arrival(pet.brain.edge(), neighbors);
            pet.pose(&rig);
        }
        let mut renderer = Renderer::new(device, queue, &rig, pane.config.format);
        renderer.frugal = adapter.get_info().device_type == wgpu::DeviceType::Cpu;
        #[cfg(windows)]
        if renderer.frugal {
            desktop::give_way();
        }
        let tutorial = language.zip(card).map(|(language, card)| {
            let guide = Guide::new(&renderer.d, pane.config.format, language);
            Tutorial::new(Lesson::new(&mut pet), guide, card)
        });
        let start = Instant::now();
        Ok(Self {
            pane,
            #[cfg(target_os = "linux")]
            side: None,
            #[cfg(target_os = "linux")]
            retired: Vec::new(),
            desktop,
            waiting,
            leaving: None,
            renderer,
            view,
            instance,
            adapter,
            rig,
            pet,
            touch: Default::default(),
            seen: 0.,
            start,
            last: start,
            next: start,
            hidden: false,
            settings,
            tutorial,
            output: None,
            retry_audio: start,
            slid: None,
            shown: [Vec2::ZERO; 4],
            redraw: false,
            #[cfg(target_os = "linux")]
            _layer: layer,
        })
    }
    fn resize(&mut self) {
        if !self.pane.resize(&self.renderer.d) {
            return;
        }
        // The desktop uses its monitor's work area as soon as we switch.
        // Native resize notifications can arrive a frame later.
        if self.desktop.is_none() {
            if let Some(tutorial) = &mut self.tutorial {
                tutorial.card = Card::new(self.pane.size(), self.pane.dpi());
            }
            self.reframe(1., None);
        } else if self.pane.is_layer() {
            self.reframe(1., None);
        }
        self.pane.request_redraw();
    }
    fn reframe(&mut self, units: f32, hand: Option<Vec2>) {
        // Keep the lesson's demonstration under the instructions even at 200%.
        let zoom = if self.tutorial.is_some() {
            1.
        } else {
            self.settings.zoom()
        };
        let (view, limits) = stage(
            &self.pane,
            self.desktop.as_ref(),
            self.waiting.as_ref(),
            zoom,
        );
        let ratio = self.view.scale * units / view.scale;
        self.pet.brain.limits = limits;
        reposition(&mut self.pet, &self.view, &view, ratio, hand);
        self.view = view;
        if let Some(desktop) = &self.desktop {
            desktop.update_surfaces(&mut self.pet.brain, &self.view, ratio);
        }
        self.pet.pose(&self.rig);
        self.seen = self.start.elapsed().as_secs_f32();
        self.pane.request_redraw();
    }
    fn apply_settings(&mut self, settings: Settings) {
        let old = std::mem::replace(&mut self.settings, settings);
        if settings.size_percent != old.size_percent && self.tutorial.is_none() {
            self.reframe(1., None);
        }
        if settings.sound != old.sound {
            self.sync_audio();
        }
        if settings.mouse_shake_calls != old.mouse_shake_calls {
            self.pet.set_mouse_shake_calls(settings.mouse_shake_calls);
        }
    }
    fn fullscreen(&self) -> bool {
        self.desktop.as_ref().is_some_and(|d| d.fullscreen)
    }
    // Swap the windows around her. Only the origin of her world changes, so
    // the hand keeps its grip while the tutorial disappears.
    fn graduate(&mut self) {
        self.settings.tutorial_done = true;
        let Some((home, mut desktop)) = self.waiting.take() else {
            // Without a desktop she stays in the window, and the words fade.
            if let Some(tutorial) = &mut self.tutorial {
                tutorial.dismiss();
            }
            return;
        };
        let now = Instant::now();
        let window = home.winit_window().map(AsRef::as_ref);
        desktop.refresh(window, now);
        let hand = self.pet.brain.pointer.unwrap_or_default();
        let at = self
            .pane
            .winit_window()
            .and_then(|lesson| desktop.locate(lesson, self.view.screen(hand)))
            .or_else(|| desktop.cursor_position());
        // A Wayland overlay needs a new surface for that. It follows the hand
        // on the next update.
        let at = at.map(|p| {
            window
                .and_then(|window| desktop.follow(Some(window), now, p, true))
                .unwrap_or(p)
        });
        home.set_visible(true);
        // An X11 window manager ignores the level of a window it has not seen.
        #[cfg(target_os = "linux")]
        if let Some(window) = home.winit_window() {
            window.set_window_level(winit::window::WindowLevel::AlwaysOnTop);
        }
        let pane = std::mem::replace(&mut self.pane, home);
        self.pane.resize(&self.renderer.d);
        let (view, limits) = stage(&self.pane, Some(&desktop), None, self.settings.zoom());
        let at = at.unwrap_or(view.origin);
        let (by, old) = desktop::hand_over(&self.view, &view, hand, at);
        self.pet.relocate(by);
        self.view = view;
        self.pet.brain.limits = limits;
        desktop.scan(now, false);
        desktop.update_surfaces(&mut self.pet.brain, &self.view, 1.);
        (desktop.pressed, desktop.carried) = (true, true);
        desktop.begin_handover();
        self.desktop = Some(desktop);
        self.hidden = false;
        self.leaving = self.tutorial.take().map(|tutorial| Leaving {
            pane,
            view: old,
            tutorial,
            age: 0.,
            hidden: false,
        });
    }
    fn teach(&mut self, dt: f32) {
        // On Wayland the tutorial surface owns the pointer grab until the
        // mouse button is released. Unmapping it early would lose that
        // release, so keep it around until the hand lets go.
        let held_grab = self
            .desktop
            .as_ref()
            .is_some_and(|d| d.carried && !d.uses_window());
        let mut hide = false;
        let mut done = false;
        if let Some(leaving) = &mut self.leaving {
            leaving.age += dt;
            hide = !leaving.hidden && leaving.age >= OVERLAP && !held_grab;
            done = leaving.age >= OVERLAP && !self.desktop.as_ref().is_some_and(|d| d.pressed);
        }
        if hide && let Some(leaving) = &mut self.leaving {
            leaving.pane.set_visible(false);
            leaving.hidden = true;
        }
        if done {
            // Leaving the Dock can take the focus with it. Wait until she
            // is put down, so the first lift is never cut short.
            if let Some(desktop) = &self.desktop {
                desktop.become_pet();
            }
            self.leaving = None;
        }
        let Some(tutorial) = &mut self.tutorial else {
            return;
        };
        if tutorial.open() {
            if tutorial.lesson.advance(&mut self.pet, dt) {
                self.graduate();
            }
        } else if tutorial.faded(dt) {
            self.tutorial = None;
            self.reframe(1., None);
        }
    }
    // Keep following the hand after the overlay changes windows or displays.
    fn carry(&mut self) {
        let Some(desktop) = self.desktop.as_mut().filter(|d| d.carried) else {
            return;
        };
        let t = self.start.elapsed().as_secs_f32();
        let (hand, held) = desktop.hand();
        if !held {
            (desktop.pressed, desktop.carried) = (false, false);
        }
        if let Some(pos) = hand {
            self.move_pointer(pos, t);
        }
        if !held {
            self.pet.button(&self.rig, false, t);
            // A finger stays with the window it touched, so it ends here.
            if !self.touch.accepts_mouse(t) {
                self.touch.cancel(&mut self.pet, t);
            }
        }
    }
    fn sync_audio(&self) {
        if let Some(output) = &self.output {
            output.set(audio::Mix::for_output(
                &self.pet,
                !self.settings.sound,
                self.hidden || self.fullscreen(),
            ));
        }
    }
    fn move_pointer(&mut self, pos: Vec2, t: f32) {
        let gap = t - std::mem::replace(&mut self.seen, t);
        if gap > 0.025
            && let Some(window) = self.pane.winit_window()
        {
            for (pos, age) in desktop::between(window, pos, gap) {
                let q = self.view.world(pos);
                self.pet.moved(&self.rig, q, t - age);
            }
        }
        let q = self.view.world(pos);
        if self.pet.brain.pointer != Some(q) {
            self.pet.moved(&self.rig, q, t);
        }
    }
    // Systems may report the mouse only to the focused window. The tutorial
    // has to notice the first wave even if it opened behind another app.
    fn watch_lesson(&mut self) {
        let Some((_, desktop)) = self.waiting.as_ref() else {
            return;
        };
        if !desktop.watches_lesson() {
            return;
        }
        let Some(window) = self.pane.winit_window() else {
            return;
        };
        if window.has_focus() {
            return;
        }
        let t = self.start.elapsed().as_secs_f32();
        if !self.touch.accepts_mouse(t) {
            return;
        }
        let [w, h] = self.pane.size();
        match desktop.cursor_in(window) {
            Some(pos) if pos.cmpge(Vec2::ZERO).all() && pos.x < w as f32 && pos.y < h as f32 => {
                self.move_pointer(pos, t);
            }
            _ if self.pet.brain.pointer.is_some() => self.touch.cancel(&mut self.pet, t),
            _ => {}
        }
    }
    // Native mouse events stop as soon as the surface passes clicks through.
    // Sample position only, so a wave in empty space can still summon Migu.
    fn poll_desktop(&mut self) -> Result<()> {
        let waiting = self.waiting.as_ref().map(|(_, desktop)| desktop);
        if let Some(desktop) = self.desktop.as_ref().or(waiting) {
            desktop.watch();
        }
        self.carry();
        self.watch_lesson();
        let Some(desktop) = &mut self.desktop else {
            return Ok(());
        };
        let t = self.start.elapsed().as_secs_f32();
        let tracking = self.touch.accepts_mouse(t) && !desktop.pressed;
        let cursor = if !tracking {
            None
        } else if self.pet.brain.act == brain::Action::Hang {
            desktop.cursor_position()
        } else {
            desktop.cursor().or_else(|| {
                // She can be called from any screen she could run to.
                desktop
                    .cursor_position()
                    .filter(|&pos| desktop.doorway(pos).is_some())
            })
        };
        let hit = cursor
            .is_some_and(|pos| desktop::on_pet(&self.pet.drawing, &self.rig, self.view.world(pos)));
        // Only layer-shell needs an input region. When we have a global
        // cursor, keep the overlay click-through until it reaches the pet.
        if self.pane.is_layer() {
            let click_through = tracking && !desktop.carried && desktop.has_global_cursor() && !hit;
            let regions = if click_through || desktop.fullscreen {
                None
            } else {
                pet_regions(&self.pet, &self.rig, &self.view, self.pane.dpi())
            };
            desktop.set_pointer_region(regions.as_deref());
        }
        if !tracking {
            return Ok(());
        }
        desktop.route(self.pane.winit_window().map(|w| w.as_ref()), hit)?;
        if let Some(pos) = cursor {
            self.move_pointer(pos, t);
        } else if let Some((target, delta)) = desktop.remote_motion() {
            if delta != Vec2::ZERO {
                self.pet
                    .moved_remote(&self.rig, self.view.world(target), delta, t);
            }
        } else if self.pet.brain.pointer.is_some() {
            self.touch.cancel(&mut self.pet, t);
        }
        Ok(())
    }
    // Wayland delivers pointer buttons through the compositor surface rather
    // than a winit window on the desktop overlay.
    fn pump_platform(&mut self, now: Instant) -> Result<()> {
        // Keep asynchronous cursor and window samples current before the
        // tutorial hands the pet over to the overlay.
        if let Some((_, desktop)) = &mut self.waiting
            && !desktop.uses_window()
        {
            if desktop
                .poll()
                .iter()
                .any(|e| matches!(e, desktop::Event::Closed))
            {
                return Err(desktop::Lost.into());
            }
            desktop.scan(now, false);
            return Ok(());
        }
        let events = self.desktop.as_mut().map(Desktop::poll).unwrap_or_default();
        for event in events {
            match event {
                desktop::Event::Resized => self.resize(),
                desktop::Event::PointerMoved(pos) => {
                    let t = self.start.elapsed().as_secs_f32();
                    if self.fullscreen() || !self.touch.accepts_mouse(t) {
                        continue;
                    }
                    if self.desktop.as_ref().is_some_and(|d| d.carried) {
                        continue;
                    }
                    self.move_pointer(pos, t);
                }
                desktop::Event::PointerLeft => {
                    let t = self.start.elapsed().as_secs_f32();
                    // A swing too fast for her shakes her off. But the edge
                    // of the screen holds her body back, and there the cursor
                    // may slip away on its way to the next monitor.
                    let reach = 1.2 * self.view.scale;
                    let near = |d: &Desktop, p: Vec2| {
                        [Vec2::ZERO, Vec2::X, -Vec2::X, Vec2::Y, -Vec2::Y]
                            .iter()
                            .any(|&way| d.beyond(p + way * reach))
                    };
                    let holds = |d: &Desktop| {
                        d.has_global_cursor()
                            && (self.pet.brain.act != brain::Action::Hang
                                || d.cursor_position().is_some_and(|p| near(d, p)))
                    };
                    if !self
                        .desktop
                        .as_ref()
                        .is_some_and(|d| d.pressed || d.carried || holds(d))
                    {
                        self.touch.cancel(&mut self.pet, t);
                    }
                }
                desktop::Event::Button(pressed) => {
                    // As with a window, a quick drag can end past the seam.
                    if !pressed && self.pet.brain.act == brain::Action::Hold {
                        self.update_windows(now)?;
                    }
                    let t = self.start.elapsed().as_secs_f32();
                    self.overlay_button(pressed, t);
                }
                desktop::Event::Closed => return Err(desktop::Lost.into()),
            }
        }
        Ok(())
    }
    fn overlay_button(&mut self, pressed: bool, t: f32) {
        if self.fullscreen() || !self.touch.accepts_mouse(t) {
            return;
        }
        if self.desktop.as_ref().is_none_or(|d| d.carried) {
            return;
        }
        // She can be picked up by the part of her on the next monitor.
        if pressed
            && let Some(pos) = self.desktop.as_ref().and_then(|d| {
                d.cursor()
                    .or_else(|| d.cursor_position().filter(|&p| d.beyond(p)))
            })
        {
            self.move_pointer(pos, t);
        }
        if let Some(desktop) = &mut self.desktop {
            desktop.pressed = pressed;
        }
        self.pet.button(&self.rig, pressed, t);
    }
    /// How far she may reach over to the monitors beside hers.
    #[cfg(target_os = "linux")]
    fn open_edges(&mut self, dt: f32) {
        let Some(layer) = self.desktop.as_ref().and_then(Desktop::layer) else {
            return;
        };
        let layer = layer.borrow();
        let (lo, hi) = self.pet.drawing.bounds();
        let height = self.view.screen((lo + hi) * 0.5).y;
        let brain = &mut self.pet.brain;
        // On her own she keeps off a seam where the other monitor is too high
        // or too low, since part of her would be missing.
        let guided =
            brain.chase_active || matches!(brain.act, brain::Action::Hold | brain::Action::Hang);
        for (i, side) in [-1., 1.].into_iter().enumerate() {
            let over = if side > 0. { hi.x } else { -lo.x } - brain.limits.x;
            brain.open[i] = match layer.beside(side, height) {
                Some((_, level)) if guided || level => SPILL,
                // Draw her back in, rather than have her jump.
                _ => (brain.open[i].min(over) - 3. * dt).max(0.),
            };
        }
    }
    /// Have an overlay ready on this monitor. If that fails, she stays here.
    #[cfg(target_os = "linux")]
    fn open_side(&mut self, output: &desktop::wayland::compositor::Output, now: Instant) -> bool {
        let Some(layer) = self.desktop.as_ref().and_then(Desktop::layer) else {
            return false;
        };
        if self.side.is_some() && layer.borrow().has_side(output) {
            return true;
        }
        self.close_side();
        let open = || {
            layer.borrow_mut().open_side(output)?;
            let target = PaneTarget::Side(layer.clone());
            let surface = target.create_surface(&self.instance)?;
            let pane = Pane::new(target, surface, &self.adapter, &self.renderer.d, true)?;
            anyhow::ensure!(
                pane.config.format == self.pane.config.format,
                "The other monitor needs a different format"
            );
            Ok(pane)
        };
        match open() {
            Ok(pane) => {
                self.side = Some(Side {
                    pane,
                    used: now,
                    blank: false,
                });
                self.redraw = true;
                true
            }
            Err(error) => {
                eprintln!("Could not reach {}: {error:#}", output.name);
                let mut layer = layer.borrow_mut();
                layer.refuse(output);
                // Nothing draws on it, so it can go at once.
                let index = self.retired.len();
                layer.close_side();
                if layer.retired() > index {
                    layer.forget(index);
                }
                false
            }
        }
    }
    #[cfg(target_os = "linux")]
    fn close_side(&mut self) {
        let Some(mut side) = self.side.take() else {
            return;
        };
        if !side.blank {
            self.paint_side(&mut side.pane, None);
        }
        if let Some(layer) = self.desktop.as_ref().and_then(Desktop::layer) {
            layer.borrow_mut().close_side();
        }
        self.retired.push(side.pane);
        self.renderer.detail = 0.;
    }
    /// Drop the overlays given up, except one that still has to hear the
    /// button being let go.
    #[cfg(target_os = "linux")]
    fn sweep(&mut self) {
        if self.retired.is_empty() {
            return;
        }
        let Some(layer) = self.desktop.as_ref().and_then(Desktop::layer) else {
            return;
        };
        let mut layer = layer.borrow_mut();
        let keep = layer.grabbed();
        for index in (0..self.retired.len()).rev() {
            if Some(index) != keep {
                self.retired.remove(index);
                layer.forget(index);
            }
        }
    }
    /// Show her on another overlay, or nothing. Returns false if it is gone.
    #[cfg(target_os = "linux")]
    fn paint_side(&mut self, pane: &mut Pane, view: Option<&View>) -> bool {
        let frame = match pane.surface.get_current_texture() {
            Ok(frame) => frame,
            Err(wgpu::SurfaceError::Outdated | wgpu::SurfaceError::Lost) => {
                self.redraw = true;
                return Pane::configure(&pane.surface, &self.renderer.d, &pane.config).is_ok();
            }
            Err(wgpu::SurfaceError::Timeout) => {
                self.redraw = true;
                return true;
            }
            Err(_) => return false,
        };
        let target = frame.texture.create_view(&Default::default());
        let mut enc = self.renderer.d.create_command_encoder(&Default::default());
        if let Some(view) = view {
            self.renderer
                .paint(&mut enc, &target, view, &self.pet.drawing);
        } else {
            render::pass(
                &mut enc,
                &target,
                wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
            );
        }
        self.renderer.submit(enc);
        frame.present();
        true
    }
    /// Keep an overlay on the monitor she is reaching over to.
    #[cfg(target_os = "linux")]
    fn mind_side(&mut self, now: Instant) {
        let Some(layer) = self.desktop.as_ref().and_then(Desktop::layer) else {
            return;
        };
        if self.fullscreen() {
            self.close_side();
            return;
        }
        let (lo, hi) = self.pet.drawing.bounds();
        let height = self.view.screen((lo + hi) * 0.5).y;
        let (side, over) = if hi.x > -lo.x {
            (1., hi.x)
        } else {
            (-1., -lo.x)
        };
        let brain = &self.pet.brain;
        // Open it a little early. That takes a few milliseconds.
        let near = brain.opens(side) && over > brain.limits.x - 0.7;
        let output = near
            .then(|| layer.borrow().beside(side, height))
            .flatten()
            .map(|(output, _)| output);
        if let Some(output) = output {
            if self.open_side(&output, now)
                && let Some(side) = &mut self.side
            {
                side.used = now;
            }
        } else if !self.desktop.as_ref().is_some_and(|d| d.pressed)
            && self
                .side
                .as_ref()
                .is_some_and(|side| now.duration_since(side.used) > Duration::from_millis(1500))
        {
            self.close_side();
        }
    }
    /// Draw the part of her that is on the next monitor.
    #[cfg(target_os = "linux")]
    fn draw_side(&mut self) {
        let Some(mut side) = self.side.take() else {
            return;
        };
        let view = self.desktop.as_ref().and_then(|desktop| {
            let view = desktop.layer()?.borrow().side_view(&self.view)?;
            let (lo, hi) = self.pet.drawing.bounds();
            // Leave room for the ink and the doodles around her.
            let (a, b) = (view.screen(lo).x, view.screen(hi).x);
            let pad = 0.6 * view.scale;
            (b + pad > 0.
                && a - pad < view.size[0] as f32
                && !desktop.busy_beside(&self.view, &view))
            .then_some(View {
                size: side.pane.size(),
                ..view
            })
        });
        self.renderer.detail = view
            .as_ref()
            .map_or(0., |view| view.scale.max(self.view.scale));
        if (view.is_some() || !side.blank) && !self.paint_side(&mut side.pane, view.as_ref()) {
            // Never mind that part of her. It is opened again when needed.
            self.side = Some(side);
            self.close_side();
            return;
        }
        side.blank = view.is_none();
        self.side = Some(side);
    }
    /// Go on from the next monitor once her hand, her seat or her feet have
    /// passed the seam. Nothing moves on screen.
    #[cfg(target_os = "linux")]
    fn cross_seam(&mut self, now: Instant) -> bool {
        let Some(desktop) = &self.desktop else {
            return false;
        };
        let Some(layer) = desktop.layer().filter(|_| !desktop.fullscreen) else {
            return false;
        };
        if self.pet.brain.chase_active
            && let Some(pos) = desktop.cursor_position()
            && desktop.doorway(pos).is_some()
        {
            self.pet.brain.run_on(2.);
        }
        let brain = &self.pet.brain;
        let held = matches!(brain.act, brain::Action::Hold | brain::Action::Hang);
        let (point, anchor) = if held {
            if !self.touch.accepts_mouse(self.start.elapsed().as_secs_f32()) {
                return false;
            }
            let Some(point) = desktop.cursor_position().zip(brain.pointer) else {
                return false;
            };
            point
        } else {
            let feet = Vec2::new(brain.x, brain.y);
            let at = desktop.contact(brain, &self.view);
            (at.unwrap_or_else(|| self.view.screen(feet)), feet)
        };
        let output = {
            let layer = layer.borrow();
            layer.destination(point).or_else(|| {
                // The floor there can be higher or lower than here.
                let side = if anchor.x > 0. { 1. } else { -1. };
                let past = !held && anchor.x.abs() > brain.limits.x && brain.opens(side);
                past.then(|| layer.beside(side, point.y))
                    .flatten()
                    .map(|(output, _)| output)
            })
        };
        let Some(output) = output else {
            return false;
        };
        if !self.open_side(&output, now) {
            return false;
        }
        let (Some(desktop), Some(side)) = (&mut self.desktop, &mut self.side) else {
            return false;
        };
        let density = desktop.pixels_per_unit();
        let Some(at) = layer.borrow_mut().swap(point) else {
            return false;
        };
        std::mem::swap(&mut self.pane, &mut side.pane);
        std::mem::swap(&mut self.pane.target, &mut side.pane.target);
        side.used = now;
        side.blank = false;
        desktop.look_again(now);
        if held {
            desktop.carried = desktop.pressed;
        }
        let ratio = desktop.pixels_per_unit() / density;
        let (view, limits) = stage(&self.pane, Some(desktop), None, self.settings.zoom());
        let ratio = self.view.scale * ratio / view.scale;
        self.pet.carry_over(view.world(at) - anchor);
        self.pet.brain.limits = limits;
        self.view = view;
        // Whatever she reached over from is beside her now.
        self.pet.brain.open = [SPILL; 2];
        self.open_edges(0.);
        if let Some(desktop) = &mut self.desktop {
            desktop.scan(now, true);
            desktop.update_surfaces(&mut self.pet.brain, &self.view, ratio);
        }
        self.pet.brain.run_on(11.);
        self.pet.brain.find_floor();
        if (ratio - 1.).abs() > 1e-3 {
            self.pet.pose(&self.rig);
        }
        self.seen = self.start.elapsed().as_secs_f32();
        self.redraw = true;
        true
    }
    /// How far the window under her has moved her.
    fn update_windows(&mut self, now: Instant) -> Result<Vec2> {
        let mut moved = Vec2::ZERO;
        let Some(desktop) = &mut self.desktop else {
            return Ok(moved);
        };
        let window = self.pane.winit_window().map(AsRef::as_ref);
        let fullscreen = desktop.fullscreen;
        let old_density = desktop.pixels_per_unit();
        let mut switched = desktop.refresh(window, now);
        #[cfg_attr(not(target_os = "linux"), allow(unused_mut))]
        let mut crossed = false;
        let mut hand = None;
        if matches!(
            self.pet.brain.act,
            brain::Action::Hold | brain::Action::Hang
        ) && self.touch.accepts_mouse(self.start.elapsed().as_secs_f32())
            && let Some(pos) = desktop.cursor_position()
        {
            hand = desktop.follow(window, now, pos, self.pet.brain.act == brain::Action::Hold);
            switched |= hand.is_some();
            if switched {
                desktop.carried = desktop.pressed;
                hand = Some(hand.unwrap_or(pos));
            }
        }
        let changed = desktop.scan(now, self.pet.brain.tracking_window());
        if changed
            && !switched
            && !desktop.fullscreen
            && let Some(pos) = desktop.contact(&self.pet.brain, &self.view)
            && desktop.follow(window, now, pos, false).is_some()
        {
            desktop.scan(now, true);
            switched = true;
        }
        #[cfg(target_os = "linux")]
        if self.pane.is_layer() {
            self.open_edges(now.duration_since(self.last).as_secs_f32().min(0.05));
            crossed = self.cross_seam(now);
        }
        let Some(desktop) = &mut self.desktop else {
            return Ok(moved);
        };
        let window = self.pane.winit_window().map(AsRef::as_ref);
        if fullscreen != desktop.fullscreen {
            (desktop.pressed, desktop.carried) = (false, false);
            desktop.route(window, false)?;
            desktop.set_pointer_region(None);
            self.touch
                .cancel(&mut self.pet, self.start.elapsed().as_secs_f32());
            self.last = now;
            self.pane.request_redraw();
        }
        if switched {
            let ratio = desktop.pixels_per_unit() / old_density;
            self.pane.resize(&self.renderer.d);
            self.reframe(ratio, hand);
        } else if changed && !crossed && !desktop.fullscreen {
            let before = self.pet.brain.seat();
            desktop.update_surfaces(&mut self.pet.brain, &self.view, 1.);
            if let (Some((old, from)), Some((new, to))) = (before, self.pet.brain.seat())
                && old == new
            {
                moved = to - from;
                self.pet.ride(moved);
            }
        }
        if fullscreen != self.fullscreen() {
            self.sync_audio();
        }
        Ok(moved)
    }

    // The rig can wake at 120 Hz. Reuse the drawing between exposures,
    // including when it slides or spins under the hand.
    fn update(&mut self, now: Instant, draw_inline: bool) -> Result<()> {
        self.pump_platform(now)?;
        #[cfg(target_os = "linux")]
        self.sweep();
        let mut slide = self.update_windows(now)?;
        if self.fullscreen() {
            if self.pane.is_layer() {
                #[cfg(target_os = "linux")]
                self.mind_side(now);
                self.draw()?;
            }
            self.next = now + Duration::from_millis(300);
            return Ok(());
        }
        let previous = self.pet.frame;
        let first = self.next == self.last;
        let elapsed = now.duration_since(self.last).as_secs_f32();
        self.last = now;
        self.pet
            .advance(&self.rig, elapsed, self.start.elapsed().as_secs_f32());
        self.teach(elapsed.min(0.21));
        if self.output.as_ref().is_some_and(audio::Output::failed) {
            self.output = None;
        }
        if self.output.is_none() && now >= self.retry_audio {
            self.retry_audio = now + Duration::from_secs(5);
            self.output = audio::Output::open().ok();
            self.last = Instant::now();
        }
        self.sync_audio();
        self.poll_desktop()?;
        slide += self.pet.stick();
        #[cfg(target_os = "linux")]
        self.mind_side(now);
        if slide.length() * self.view.scale > 0.25 {
            self.slid = Some(now);
        }
        // Stay close behind a moving window, and rest when it does.
        let chasing = self
            .slid
            .is_some_and(|t| now.duration_since(t) < Duration::from_millis(250));
        let interval = if self.desktop.is_some() || self.tutorial.is_some() {
            self.pet
                .until_next()
                .min(if chasing { 1. / 120. } else { 1. / 60. })
        } else {
            self.pet.until_next()
        };
        self.next = now + Duration::from_secs_f32(interval);
        if first
            || std::mem::take(&mut self.redraw)
            || previous != self.pet.frame
            || self.tutorial.is_some()
            || self.leaving.is_some()
            || self.pet.drawing.moved_since(self.shown, self.view.scale)
        {
            if self.pane.is_layer() || draw_inline {
                self.draw()?;
            } else {
                self.pane.request_redraw();
            }
        }
        Ok(())
    }
    fn draw(&mut self) -> Result<()> {
        if self.hidden {
            return Ok(());
        }
        let frame = match self.pane.surface.get_current_texture() {
            Ok(tex) => tex,
            Err(wgpu::SurfaceError::Outdated | wgpu::SurfaceError::Lost) => {
                self.resize();
                return Ok(());
            }
            Err(wgpu::SurfaceError::Timeout) => return Ok(()),
            Err(e) => return Err(e.into()),
        };
        let target = frame.texture.create_view(&Default::default());
        let mut enc = self.renderer.d.create_command_encoder(&Default::default());
        // Clear the overlay once and keep its event loop alive. Hiding the
        // native window can suppress the wake-up when fullscreen ends.
        if self.fullscreen() {
            render::pass(
                &mut enc,
                &target,
                wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
            );
            self.renderer.submit(enc);
            frame.present();
            return Ok(());
        }
        if let Some(tutorial) = &mut self.tutorial {
            let (guide, scene) = tutorial.scene(&self.pet);
            self.renderer.paint_lesson(
                &mut enc,
                &target,
                &self.view,
                &self.pet.drawing,
                guide,
                &scene,
            );
        } else {
            // Keep the scissor inside the surface during asynchronous X11 resizes.
            let view = View {
                size: self.pane.size(),
                ..self.view
            };
            self.renderer
                .paint(&mut enc, &target, &view, &self.pet.drawing);
        }
        self.renderer.submit(enc);
        frame.present();
        #[cfg(target_os = "linux")]
        self.draw_side();
        self.shown = self.pet.drawing.placement();
        // The old window is behind the new one by now. Skip a frame rather
        // than wait if the system has already put it away.
        if let Some(old) = self.leaving.as_mut().filter(|l| !l.hidden)
            && let Ok(frame) = old.pane.surface.get_current_texture()
        {
            let target = frame.texture.create_view(&Default::default());
            let mut enc = self.renderer.d.create_command_encoder(&Default::default());
            let (guide, scene) = old.tutorial.scene(&self.pet);
            self.renderer.paint_lesson(
                &mut enc,
                &target,
                &old.view,
                &self.pet.drawing,
                guide,
                &scene,
            );
            self.renderer.submit(enc);
            frame.present();
        }
        Ok(())
    }
    fn handle(&mut self, event: WindowEvent) -> Result<()> {
        let now = self.start.elapsed().as_secs_f32();
        if self.fullscreen()
            && matches!(
                event,
                WindowEvent::MouseInput { .. }
                    | WindowEvent::CursorMoved { .. }
                    | WindowEvent::Touch(_)
                    | WindowEvent::KeyboardInput { .. }
            )
        {
            return Ok(());
        }
        if !self.touch.accepts_mouse(now)
            && matches!(
                event,
                WindowEvent::CursorMoved { .. }
                    | WindowEvent::MouseInput { .. }
                    | WindowEvent::CursorLeft { .. }
            )
        {
            return Ok(());
        }
        // A quick drag can cross a seam and end between two animation ticks.
        // Move the hand into the new view before giving gravity the release.
        if self.pet.brain.act == brain::Action::Hold
            && matches!(
                event,
                WindowEvent::MouseInput {
                    button: MouseButton::Left,
                    state: ElementState::Released,
                    ..
                }
            )
        {
            self.update_windows(Instant::now())?;
        }
        if let Some(desktop) = &mut self.desktop {
            // The hand is followed directly until it lets go of her.
            if desktop.carried
                && matches!(
                    event,
                    WindowEvent::CursorMoved { .. }
                        | WindowEvent::MouseInput { .. }
                        | WindowEvent::Focused(_)
                        | WindowEvent::Occluded(true)
                        | WindowEvent::Touch(_)
                )
            {
                return Ok(());
            }
            match &event {
                WindowEvent::MouseInput {
                    state,
                    button: MouseButton::Left,
                    ..
                } => {
                    desktop.pressed = state.is_pressed();
                }
                WindowEvent::Focused(false) | WindowEvent::Occluded(true) => {
                    desktop.pressed = false
                }
                // Changing native click-through can itself deliver CursorLeft.
                WindowEvent::CursorLeft { .. } => return Ok(()),
                _ => {}
            }
        }
        match event {
            WindowEvent::ScaleFactorChanged {
                mut inner_size_writer,
                ..
            } => {
                if let Some(desktop) = &self.desktop {
                    let _ = inner_size_writer.request_inner_size(desktop.size());
                }
                self.resize();
            }
            WindowEvent::Resized(_) => self.resize(),
            WindowEvent::Occluded(hide) => {
                self.hidden = hide;
                self.sync_audio();
                self.last = Instant::now();
                self.next = self.last;
                if hide {
                    self.touch.cancel(&mut self.pet, now);
                }
            }
            WindowEvent::Focused(false) | WindowEvent::CursorLeft { .. } => {
                self.touch.cancel(&mut self.pet, now);
            }
            WindowEvent::Touch(finger) if !self.hidden => {
                self.touch.event(
                    finger,
                    now,
                    &self.view,
                    self.pane.scale_factor(),
                    &self.rig,
                    &mut self.pet,
                );
            }
            WindowEvent::CursorMoved { position, .. } => {
                self.move_pointer(Vec2::new(position.x as f32, position.y as f32), now);
            }
            WindowEvent::MouseInput {
                state,
                button: MouseButton::Left,
                ..
            } => {
                self.pet
                    .button(&self.rig, state == ElementState::Pressed, now);
            }
            WindowEvent::KeyboardInput { event, .. }
                if event.state.is_pressed() && !event.repeat =>
            {
                match event.logical_key {
                    Key::Named(NamedKey::Space)
                        if !self.pet.brain.act.direct() && self.pet.brain.tail_grip.is_none() =>
                    {
                        self.pet.voice.requested_hop = true;
                        self.pet.brain.enter(brain::Action::Hop)
                    }
                    _ => {}
                }
            }
            WindowEvent::RedrawRequested => self.draw()?,
            _ => {}
        }
        Ok(())
    }
    // The tutorial window still owns the pointer grab while the lifted hand
    // is held down, so its release and motion arrive there rather than on the
    // new desktop surface.
    fn handle_leaving(&mut self, event: WindowEvent) {
        let Some(leaving) = &self.leaving else {
            return;
        };
        match event {
            WindowEvent::MouseInput {
                state: ElementState::Released,
                button: MouseButton::Left,
                ..
            } => {
                if let Some(desktop) = &mut self.desktop {
                    desktop.end_handover();
                }
            }
            WindowEvent::CursorMoved { position, .. } => {
                let Some(window) = leaving.pane.winit_window().cloned() else {
                    return;
                };
                let Some(desktop) = &mut self.desktop else {
                    return;
                };
                if let Some(pos) =
                    desktop.locate(&window, Vec2::new(position.x as f32, position.y as f32))
                {
                    desktop.set_cursor_override(pos);
                }
            }
            _ => {}
        }
    }
}

/// The pet's clickable rectangles in overlay pixels. One box per mesh part
/// keeps clicks beside her hands, tails and feet going to the window below.
fn pet_regions(pet: &Pet, rig: &Rig, view: &View, dpi: f32) -> Option<Vec<(f32, f32, f32, f32)>> {
    let pad = 2. * dpi;
    let mut rects = Vec::new();
    for part in &rig.parts {
        let mut lo = Vec2::splat(f32::INFINITY);
        let mut hi = Vec2::splat(f32::NEG_INFINITY);
        for index in part.vertices.clone() {
            let Some(point) = pet.drawing.points.get(index) else {
                continue;
            };
            let screen = view.screen(pet.drawing.screen_point(point.truncate()));
            lo = lo.min(screen);
            hi = hi.max(screen);
        }
        if !lo.is_finite() || !hi.is_finite() {
            continue;
        }
        rects.push((lo.x - pad, lo.y - pad, hi.x + pad, hi.y + pad));
    }
    if rects.is_empty() {
        let (lo, hi) = pet.drawing.bounds();
        let a = view.screen(lo);
        let b = view.screen(hi);
        if !a.is_finite() || !b.is_finite() {
            return None;
        }
        rects.push((
            a.x.min(b.x) - pad,
            a.y.min(b.y) - pad,
            a.x.max(b.x) + pad,
            a.y.max(b.y) + pad,
        ));
    }
    Some(rects)
}
// Resizing around the pointer preserves a grip, including gesture history.
// Otherwise preserve the feet. A window contact is updated by set_ledges.
fn reposition(pet: &mut Pet, old: &View, new: &View, ratio: f32, hand: Option<Vec2>) {
    if matches!(pet.brain.act, brain::Action::Hold | brain::Action::Hang)
        && let Some(q) = pet.brain.pointer
    {
        let at = hand.unwrap_or_else(|| old.screen(q));
        pet.relocate(new.world(at) - q);
    } else {
        pet.brain.resize_floor(ratio);
    }
}

/// Her view of a window and how far she can go in it. Beside a waiting
/// desktop, the window is the tutorial's and shows her at her desktop size.
fn stage(
    pane: &Pane,
    desktop: Option<&Desktop>,
    waiting: Option<&(Pane, Desktop)>,
    zoom: f32,
) -> (View, Vec2) {
    let ([w, h], dpi) = (pane.size(), pane.dpi());
    if let Some((home, _)) = waiting {
        let card = Card::new([w, h], dpi);
        let [w, h] = home.size();
        let view = card.view(&desktop::view(w, h, dpi, 1.));
        let limits = card.limits(&view);
        return (view, limits);
    }
    let view = desktop.map_or_else(|| View::new(w, h, zoom), |d| d.view(zoom));
    let limits = view.limits();
    (view, limits)
}
struct App {
    stages: Vec<Stage>,
    santa: Option<bool>,
    next_calendar_check: Instant,
    // Also carry the group across a Wayland restart after losing an output.
    launch_count: usize,
    company: company::Company,
    tray: Option<Tray>,
    updates: update::Updates,
    start_on_login: bool,
    settings: Settings,
    // Shared launch preference, independent of each pet's current screen.
    display: Option<String>,
    proxy: Proxy,
    error: Option<anyhow::Error>,
}
impl App {
    fn check_calendar(&mut self, now: Instant, christmas: Option<i32>) {
        self.next_calendar_check = now + Duration::from_secs(1);
        let setting = self.settings.santa_for(christmas);
        // The item must disappear at midnight even if the outfit was already off.
        if self.santa != setting {
            self.santa = setting;
            self.sync_tray();
        }
        let santa = setting.unwrap_or(false);
        if self.stages.first().is_none_or(|s| s.rig.santa == santa)
            || self.stages.iter().any(|s| !s.pet.can_change_outfit())
        {
            return;
        }
        let rig = match Rig::for_christmas(santa) {
            Ok(rig) => Rc::new(rig),
            Err(e) => {
                eprintln!("Could not change Migu's outfit: {e:#}");
                self.next_calendar_check = now + Duration::from_secs(60);
                return;
            }
        };
        for stage in &mut self.stages {
            let renderer = &stage.renderer;
            let mut next = Renderer::new(
                renderer.d.clone(),
                renderer.q.clone(),
                &rig,
                stage.pane.config.format,
            );
            next.frugal = renderer.frugal;
            stage.renderer = next;
            stage.rig = rig.clone();
            stage.pet.change_outfit(&rig);
            stage.pane.request_redraw();
        }
    }

    fn sync_tray(&self) {
        if let Some(tray) = &self.tray {
            tray.set_state(
                self.settings,
                self.start_on_login,
                self.stages.len() > 1,
                self.updates.status(),
                self.santa,
            );
        }
    }

    fn save_settings(&mut self) {
        self.settings.save(self.display.as_deref());
        for stage in &mut self.stages {
            stage.apply_settings(self.settings);
        }
    }

    fn carried_to(&mut self, el: &ActiveEventLoop, usage: DisplayUse) -> Option<String> {
        let desktops = self.stages.iter_mut().filter_map(|s| s.desktop.as_mut());
        desktop::carried_to(el, desktops, usage)
    }

    fn remember_display(&mut self, el: &ActiveEventLoop, usage: DisplayUse) {
        if let Some(display) = self.carried_to(el, usage)
            && self.display.as_ref() != Some(&display)
        {
            self.display = Some(display);
            self.settings.save(self.display.as_deref());
        }
    }

    fn add(&mut self, el: &ActiveEventLoop) -> Result<()> {
        // Keep later launches in the same windowed session. A tutorial with
        // a hidden desktop pane is still an overlay session.
        #[cfg(target_os = "linux")]
        if self
            .stages
            .first()
            .is_some_and(|s| s.desktop.is_none() && s.waiting.is_none())
        {
            return self.add_stage(el, None);
        }
        let pending = self.carried_to(el, DisplayUse::Add);
        let desktop = Desktop::new(el, pending.as_deref().or(self.display.as_deref()));
        // A stage isn't registered until initialization succeeds. Drop the
        // failed surface and its Wayland connection before creating another.
        let result = self.add_stage(el, desktop);
        #[cfg(target_os = "linux")]
        let result = with_window_fallback(result, || self.add_stage(el, None));
        result
    }

    fn add_stage(&mut self, el: &ActiveEventLoop, desktop: Option<Desktop>) -> Result<()> {
        let first = self.stages.is_empty();
        let tutorial = first && !self.settings.tutorial_done;
        let attributes = Window::default_attributes().with_title(strings::PRODUCT);
        #[cfg(target_os = "linux")]
        let attributes = {
            use winit::platform::x11::WindowAttributesExtX11;
            // Wayland reads the same name as its application ID.
            attributes.with_name(strings::APP_ID, "migu")
        };
        #[cfg(windows)]
        let attributes = {
            use winit::platform::windows::{IconExtWindows, WindowAttributesExtWindows};
            use winit::window::Icon;
            attributes
                .with_window_icon(Icon::from_resource(1, Some((32, 32).into())).ok())
                .with_taskbar_icon(Icon::from_resource(1, Some((64, 64).into())).ok())
        };
        let (window, lesson) = if let Some(d) = &desktop {
            let home = if d.uses_window() {
                let home = d.attributes(attributes.clone()).with_visible(!tutorial);
                let home = el.create_window(home)?;
                #[cfg(target_os = "macos")]
                desktop::join_all_spaces(&home);
                #[cfg(windows)]
                desktop::brand(&home);
                Some(home)
            } else {
                None
            };
            let lesson = d.lesson(attributes, guide::SIZE);
            let lesson = tutorial.then(|| el.create_window(lesson)).transpose()?;
            (home, lesson)
        } else {
            let attributes = attributes
                .with_inner_size(LogicalSize::new(1024., 704.))
                .with_min_inner_size(LogicalSize::new(512., 400.));
            (Some(el.create_window(attributes)?), None)
        };
        // Use the same portrait for a running Dock tile and the bundle,
        // even for cargo run or when the Dock cached an earlier build.
        // The icon export test must also work before the first PNG exists.
        #[cfg(all(target_os = "macos", not(test)))]
        if first {
            use objc2::ClassType;
            use objc2_app_kit::{NSApplication, NSImage};
            use objc2_foundation::{MainThreadMarker, NSData};

            let data = NSData::with_bytes(include_bytes!("../assets/icons/icon.png"));
            if let Some(mtm) = MainThreadMarker::new()
                && let Some(icon) = NSImage::initWithData(NSImage::alloc(), &data)
            {
                let app = NSApplication::sharedApplication(mtm);
                // SAFETY: winit has initialized AppKit on this main thread.
                // The application retains the decoded image.
                unsafe { app.setApplicationIconImage(Some(&icon)) };
            }
        }
        let stage = pollster::block_on(Stage::new(
            window.map(Arc::new),
            desktop,
            lesson.map(Arc::new),
            self.settings,
            self.santa.unwrap_or(false),
            tutorial.then(Language::system),
            &self.stages,
        ))?;
        self.stages.push(stage);
        self.company.changed(self.stages.len(), Instant::now());
        Ok(())
    }

    fn stage_failed(&mut self, el: &ActiveEventLoop, index: usize, error: anyhow::Error) {
        #[cfg(target_os = "linux")]
        if isolated_surface_error(self.stages.len(), &error) {
            eprintln!(
                "Closing Migu {} after a presentation error: {error:#}",
                index + 1
            );
            self.remove(index);
            self.sync_tray();
            return;
        }
        #[cfg(not(target_os = "linux"))]
        let _ = index;
        self.error = Some(error);
        el.exit();
    }

    fn remove(&mut self, index: usize) {
        let closed_lesson = self.stages[index].waiting.is_some();
        self.stages.remove(index);
        if closed_lesson && let Some(desktop) = self.stages.iter().find_map(|s| s.desktop.as_ref())
        {
            desktop.become_pet();
        }
        self.company.changed(self.stages.len(), Instant::now());
    }
}
impl ApplicationHandler<Command> for App {
    fn user_event(&mut self, el: &ActiveEventLoop, command: Command) {
        if el.exiting() {
            return;
        }
        match command {
            Command::Add if self.stages.is_empty() => {
                // winit may deliver queued launches before the first resume.
                self.launch_count += 1;
                return;
            }
            Command::Add => {
                if let Err(e) = self.add(el) {
                    eprintln!("Could not add Migu: {e:#}");
                }
            }
            Command::Remove => {
                if self.stages.len() > 1 {
                    self.remove(self.stages.len() - 1);
                }
            }
            Command::ToggleSound => {
                self.settings.sound = !self.settings.sound;
                self.save_settings();
            }
            Command::ToggleMouseShake => {
                self.settings.mouse_shake_calls = !self.settings.mouse_shake_calls;
                self.save_settings();
            }
            Command::ToggleSanta => {
                // A native menu can stay open across midnight.
                let christmas = calendar::christmas_year();
                if let Some(year) = christmas {
                    self.settings.toggle_santa(year);
                    self.settings.save(self.display.as_deref());
                }
                return self.check_calendar(Instant::now(), christmas);
            }
            Command::SetSize(percent) => {
                if settings::SIZES.contains(&percent) && percent != self.settings.size_percent {
                    self.settings.size_percent = percent;
                    self.save_settings();
                }
            }
            Command::ToggleStartup => {
                if let Err(e) = autostart::set_enabled(!self.start_on_login) {
                    eprintln!("Could not update startup setting: {e:#}");
                }
                match autostart::enabled() {
                    Ok(enabled) => self.start_on_login = enabled,
                    Err(e) => eprintln!("Could not read startup setting: {e:#}"),
                }
            }
            Command::Update => self.updates.click(&self.proxy),
            Command::UpdateReady => {
                if self.updates.finish(self.stages.len()) {
                    return el.exit();
                }
            }
            // Only a new process can move from Wayland to Xwayland.
            #[cfg(target_os = "linux")]
            Command::ToDesktop => {
                self.error = Some(desktop::Lost.into());
                return el.exit();
            }
            Command::Quit => return el.exit(),
        }
        // Native checkboxes can uncheck themselves when clicked again.
        self.sync_tray();
    }
    fn resumed(&mut self, el: &ActiveEventLoop) {
        if !self.stages.is_empty() {
            return;
        }
        for _ in 0..self.launch_count {
            if let Err(e) = self.add(el) {
                if self.stages.is_empty() {
                    self.error = Some(e);
                    el.exit();
                    return;
                }
                eprintln!("Could not add Migu: {e:#}");
                break;
            }
        }
        // She can still play without a tray, such as on a bare X11 session.
        match Tray::new(
            Language::system(),
            self.settings,
            self.start_on_login,
            self.proxy.clone(),
        ) {
            Ok(tray) => {
                self.tray = Some(tray);
                self.updates.check(&self.proxy);
                self.sync_tray();
            }
            Err(e) => eprintln!("No tray icon: {e}"),
        }
    }
    fn window_event(&mut self, el: &ActiveEventLoop, id: WindowId, event: WindowEvent) {
        let Some(index) = self
            .stages
            .iter()
            .position(|s| s.pane.window_id() == Some(id))
        else {
            // A desktop window still waiting, or a tutorial already over.
            if let Some(s) = self.stages.iter_mut().find(|s| {
                s.leaving
                    .as_ref()
                    .is_some_and(|l| l.pane.window_id() == Some(id))
            }) {
                s.handle_leaving(event);
            }
            return;
        };
        if matches!(event, WindowEvent::CloseRequested | WindowEvent::Destroyed) {
            if self.stages.len() == 1 {
                el.exit();
            } else {
                self.remove(index);
                self.sync_tray();
            }
            return;
        }
        // Windowed sessions may have no system tray.
        if let WindowEvent::KeyboardInput { event, .. } = &event
            && event.state.is_pressed()
            && !event.repeat
        {
            if event.physical_key == KeyCode::KeyS
                || matches!(&event.logical_key, Key::Character(key) if key.eq_ignore_ascii_case("s"))
            {
                return self.user_event(el, Command::SetSize(self.settings.next_size()));
            }
            if matches!(&event.logical_key, Key::Character(key) if key.eq_ignore_ascii_case("m")) {
                return self.user_event(el, Command::ToggleSound);
            }
        }
        if let Err(e) = self.stages[index].handle(event) {
            self.stage_failed(el, index, e);
        }
    }
    fn exiting(&mut self, el: &ActiveEventLoop) {
        self.remember_display(el, DisplayUse::Quit(Instant::now()));
        // Drop the GPU surfaces before winit tears down the Wayland connection.
        if !self.stages.is_empty() {
            self.launch_count = self.stages.len();
        }
        self.stages.clear();
    }
    fn about_to_wait(&mut self, el: &ActiveEventLoop) {
        if el.exiting() {
            return;
        }
        let now = Instant::now();
        if now >= self.next_calendar_check {
            self.check_calendar(now, calendar::christmas_year());
        }
        if self.updates.due(now) {
            self.updates.check(&self.proxy);
            self.sync_tray();
        }
        let mut wake = self.next_calendar_check;
        if let Some(update) = self.updates.next_check() {
            wake = wake.min(update);
        }
        // On Windows, winit returns here after a single WM_PAINT. A moving
        // window can request another paint before its neighbors get theirs.
        // Draw each changed stage on its own tick when sharing the loop.
        let draw_inline = cfg!(windows) && self.stages.len() > 1;
        // Don't make the hand wait for every other pose and presentation.
        let first = if draw_inline {
            self.stages
                .iter()
                .position(|s| s.pet.brain.act == brain::Action::Hold)
                .unwrap_or(0)
        } else {
            0
        };
        for index in (first..self.stages.len()).chain(0..first) {
            let s = &mut self.stages[index];
            if now >= s.next {
                let result = if s.hidden {
                    // An unplugged display may leave its overlay occluded.
                    s.next = now + Duration::from_secs(1);
                    s.update_windows(now).map(|_| ())
                } else {
                    s.update(now, draw_inline)
                };
                if let Err(e) = result {
                    self.stage_failed(el, index, e);
                    if !el.exiting() {
                        el.set_control_flow(ControlFlow::Poll);
                    }
                    return;
                }
            }
            if !s.hidden || s.desktop.is_some() {
                wake = wake.min(s.next);
            }
        }
        if !self.settings.tutorial_done && self.stages.iter().any(|s| s.settings.tutorial_done) {
            self.settings.tutorial_done = true;
            self.save_settings();
        }
        self.remember_display(el, DisplayUse::Save(now));
        self.company.update(&mut self.stages, now);
        el.set_control_flow(ControlFlow::WaitUntil(wake));
    }
}
fn main() -> Result<()> {
    if std::env::args_os().any(|s| s == "--version") {
        println!("{} v{}", strings::PRODUCT, update::VERSION);
        return Ok(());
    }
    #[cfg(target_os = "linux")]
    if std::env::args_os().any(|s| s == "--check-input") {
        println!("{}", desktop::wayland::input::diagnose());
        return Ok(());
    }
    let Some(mut instance) = instance::acquire()? else {
        return Ok(());
    };
    #[cfg(windows)]
    desktop::identify();
    let (mut settings, display) = Settings::load();
    if std::env::args_os().any(|s| s == "--tutorial") {
        settings.tutorial_done = false;
    }
    let mut builder = EventLoop::<Command>::with_user_event();
    #[cfg(target_os = "macos")]
    {
        use winit::platform::macos::{ActivationPolicy, EventLoopBuilderExtMacOS};
        // The bundle starts as a menu bar app. Only a real window, or the
        // tutorial that looks like one, gets a Dock icon.
        let pet = desktop::requested() && settings.tutorial_done;
        builder
            .with_activate_ignoring_other_apps(!pet)
            .with_activation_policy(if pet {
                ActivationPolicy::Accessory
            } else {
                ActivationPolicy::Regular
            });
    }
    #[cfg(target_os = "linux")]
    if desktop::requested() && desktop::shell::get().is_some() {
        use winit::platform::x11::EventLoopBuilderExtX11;
        // Wayland has no way to place her or keep her on top. Xwayland does.
        builder.with_x11();
    }
    let event_loop = builder.build()?;
    #[cfg(target_os = "macos")]
    reopen::install(event_loop.create_proxy());
    instance.listen(event_loop.create_proxy());
    #[cfg(target_os = "linux")]
    if desktop::requested() {
        desktop::shell::wait_for_extension(event_loop.create_proxy());
    }
    let mut app = App {
        stages: Vec::new(),
        santa: settings.santa_for(calendar::christmas_year()),
        next_calendar_check: Instant::now(),
        launch_count: update::launch_count(),
        company: company::Company::default(),
        tray: None,
        updates: update::Updates::default(),
        start_on_login: autostart::enabled().unwrap_or_else(|e| {
            eprintln!("Could not read startup setting: {e:#}");
            false
        }),
        settings,
        display,
        proxy: event_loop.create_proxy(),
        error: None,
    };
    event_loop.run_app(&mut app)?;
    let error = app.error.take();
    #[cfg(target_os = "linux")]
    let count = app.launch_count;
    let restart = app.updates.restart.take();
    // Leave the desktop tidy before anything else happens.
    drop(app);
    drop(instance);
    // A replacement launched before the instance lock is released would
    // just ask this process for one more pet.
    if let Some(restart) = restart {
        return restart.launch();
    }
    match error {
        #[cfg(target_os = "linux")]
        Some(error) if error.is::<desktop::Lost>() => Err(desktop::start_over(count)),
        Some(error) => Err(error),
        None => Ok(()),
    }
}
