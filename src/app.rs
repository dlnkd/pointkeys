//! The keyboard: a layer-shell panel driven by the mouse. Text goes through
//! the Wayland input method when a text field is focused, uinput otherwise.

use std::time::{Duration, Instant};

use smithay_client_toolkit::{
    compositor::{CompositorHandler, CompositorState, FrameCallbackData},
    delegate_registry,
    dispatch2::Dispatch2,
    output::{OutputHandler, OutputState},
    reexports::{
        calloop::{
            EventLoop, LoopHandle, RegistrationToken,
            channel::{self, Channel},
            timer::{TimeoutAction, Timer},
        },
        calloop_wayland_source::WaylandSource,
        client::{
            Connection, QueueHandle,
            backend::ObjectData,
            globals::registry_queue_init,
            protocol::{wl_callback, wl_keyboard, wl_output, wl_pointer, wl_seat, wl_shm, wl_surface, wl_touch},
        },
        protocols::wp::cursor_shape::v1::client::wp_cursor_shape_device_v1::{Shape, WpCursorShapeDeviceV1},
    },
    registry::{ProvidesRegistryState, RegistryState},
    registry_handlers,
    seat::{
        Capability, SeatHandler, SeatState,
        keyboard::{KeyEvent, KeyboardHandler, Keymap, Keysym, Modifiers, RawModifiers},
        pointer::{AxisScroll, PointerEvent, PointerEventKind, PointerHandler, cursor_shape::CursorShapeManager},
        relative_pointer::{RelativeMotionEvent, RelativePointerHandler, RelativePointerState},
        touch::TouchHandler,
    },
    shell::{
        WaylandSurface,
        wlr_layer::{Anchor, KeyboardInteractivity, Layer, LayerShell, LayerShellHandler, LayerSurface, LayerSurfaceConfigure},
    },
    shm::{Shm, ShmHandler, slot::SlotPool},
};
use std::sync::Arc;
use tiny_skia::{Pixmap, PixmapMut};
use wayland_protocols::wp::fractional_scale::v1::client::{
    wp_fractional_scale_manager_v1::WpFractionalScaleManagerV1,
    wp_fractional_scale_v1::{self, WpFractionalScaleV1},
};
use wayland_protocols::wp::input_method::zv1::client::{
    zwp_input_method_context_v1::{self, ZwpInputMethodContextV1},
    zwp_input_method_v1::{self, ZwpInputMethodV1},
    zwp_input_panel_surface_v1::{self, ZwpInputPanelSurfaceV1},
    zwp_input_panel_v1::ZwpInputPanelV1,
};
use wayland_protocols::wp::relative_pointer::zv1::client::zwp_relative_pointer_v1::ZwpRelativePointerV1;
use wayland_protocols::wp::viewporter::client::{wp_viewport::WpViewport, wp_viewporter::WpViewporter};

use crate::config::{Config, ThemeChoice, data_dir};
use crate::keymap::SystemKeymap;
use crate::keys::Keys;
use crate::layout::{self, Key, Kind, Rect, SUGGESTION_SLOTS, Target};
use crate::modifiers::Latch;
use crate::predict::{self, Predictor};
use crate::render::{Picture, Renderer, Rgba, rgba_to_argb};
use crate::sink::{Notice, Sent, Sink};
use crate::theme::{DARK, LIGHT, Palette};
use crate::typing::{Output, Typing, Unconfirmed};
use crate::{Msg, ipc, kde, tray};
use wayland_protocols_plasma::fake_input::client::org_kde_kwin_fake_input::OrgKdeKwinFakeInput;

const BTN_LEFT: u32 = 0x110;
const BTN_RIGHT: u32 = 0x111;
const BTN_MIDDLE: u32 = 0x112;
const REPEAT_DELAY: Duration = Duration::from_millis(400);
const REPEAT_INTERVAL: Duration = Duration::from_millis(100);
/// Holding a modifier this long arms it (or locks it, or turns it off).
const LONG_PRESS: Duration = Duration::from_millis(500);
/// How long the keyboard waits after a text field loses focus before an
/// auto-hide, so moving to the next field doesn't make it flicker.
const AUTO_HIDE_DELAY: Duration = Duration::from_millis(300);
/// How long a text field has to keep focus before auto-show opens the keyboard.
const AUTO_SHOW_DELAY: Duration = Duration::from_millis(150);
/// The most of the screen's height the keyboard takes on the lock screen.
const LOCK_SCREEN_HEIGHT: f32 = 0.33;
const MIN_W: u32 = 420;
const MIN_H: u32 = 170;
/// Upper bound for a saved size, before any output is known to fit it to.
const MAX_SIDE: u32 = 8192;

enum Drag {
    /// Moved with relative pointer deltas (surface-local positions shift as it moves).
    Move { offset: (f64, f64), start_margin: (i32, i32) },
    /// Moved by absolute positions, for pointers that send no relative motion
    /// (tablets, touchscreens, VM pointers): `grab` is where the handle was
    /// taken, surface-local.
    MoveAbsolute { grab: (f64, f64) },
    /// Moves the bottom-right corner, where the grip is. The top-left corner
    /// stays put, so surface-local positions stay valid. Keeps square keys
    /// unless `free`.
    Resize { start_local: (f64, f64), start_size: (u32, u32), free: bool },
}

pub struct App {
    conn: Connection,
    qh: QueueHandle<App>,
    registry_state: RegistryState,
    seat_state: SeatState,
    output_state: OutputState,
    compositor: CompositorState,
    layer_shell: LayerShell,
    shm: Shm,
    cursor_shapes: Option<CursorShapeManager>,
    cursor_device: Option<WpCursorShapeDeviceV1>,
    loop_handle: LoopHandle<'static, App>,

    layer: Option<LayerSurface>,
    /// KWin shows only input-method panels over the lock screen, not layer
    /// surfaces. While the screen is locked the keyboard is drawn on one of
    /// these instead of the layer surface (only when KWin runs us as its
    /// input method, so it can type into the password field).
    input_panel: Option<ZwpInputPanelV1>,
    lock_panel: Option<(wl_surface::WlSurface, ZwpInputPanelSurfaceV1)>,
    /// The keyboard's size on the lock screen (smaller, so it doesn't cover
    /// the password field). The saved size is left alone.
    lock_size: (u32, u32),
    /// The screen is locked and the floating keyboard has stepped aside for
    /// the lock-screen panel (which may be missing for a moment, while its
    /// output is replaced).
    screen_locked: bool,
    /// The output the lock-screen panel was made for.
    lock_output: Option<wl_output::WlOutput>,
    /// Shared memory for frames, and the frame size in bytes it was made for
    /// (0 once a resize drag has drawn other sizes in it).
    pool: Option<(SlotPool, usize)>,
    configured: bool,
    scale: i32,
    /// Fractional scaling (wp_fractional_scale_v1 + wp_viewporter): KWin's
    /// preferred scale in 120ths, 0 until it says. With it the buffer is drawn
    /// at the exact output scale instead of rounded up and shrunk by KWin.
    fractional_manager: Option<WpFractionalScaleManagerV1>,
    viewporter: Option<WpViewporter>,
    fractional: Option<(WpFractionalScaleV1, WpViewport)>,
    scale120: u32,
    frame_pending: bool,
    dirty: bool,

    pointer: Option<wl_pointer::WlPointer>,
    touch: Option<wl_touch::WlTouch>,
    /// The finger whose press is being handled, if any. Another one that
    /// lands on a key takes over (see `TouchHandler::down`).
    finger: Option<i32>,
    /// Fingers still touching the panel after handing off their key press.
    /// Only modifiers keep acting, but every contact protects the controls.
    other_fingers: Vec<(i32, Option<u16>)>,
    /// The active finger's long press has fired, but is still cancelable.
    touch_cycle: Option<(u16, Latch)>,
    pointer_serial: u32,
    relative_state: RelativePointerState,
    relative_pointer: Option<ZwpRelativePointerV1>,
    /// When relative motion last arrived: a recent one means the pointer is a mouse.
    last_relative: Option<Instant>,
    /// The output the panel is on (from wl_surface.enter); its size bounds the panel.
    panel_output: Option<wl_output::WlOutput>,
    learned_save_pending: bool,
    /// Finished words waiting for their field to show them.
    unconfirmed: Unconfirmed,
    /// The config changed and is saved after the current events (not mid-drag).
    config_dirty: bool,
    /// Scrolling over the grip that hasn't added up to a percent of opacity yet.
    opacity_rest: f32,
    /// A margin change is in flight; positions until KWin confirms it may be stale.
    move_sync_pending: bool,
    keyboard: Option<wl_keyboard::WlKeyboard>,
    /// Where the event being handled is: the mouse's position or a finger's.
    pointer_pos: (f64, f64),
    /// Where the mouse rests on the keyboard, as far as we know.
    mouse_pos: (f64, f64),
    hover: Option<Target>,
    pressed: Option<Target>,
    drag: Option<Drag>,
    /// The held key's repeat timer, and the key's code.
    repeat: Option<(RegistrationToken, u16)>,
    /// A modifier being held: released before `LONG_PRESS` it's a click.
    hold: Option<(RegistrationToken, usize, usize)>,
    /// Shown because a text field got focus (auto-show), not by the user.
    auto_shown: bool,
    /// On the top layer, below the tray menu, until the pointer comes back.
    below_menu: bool,
    /// A pending auto-hide, after the text field lost focus.
    auto_hide: Option<RegistrationToken>,
    /// A pending auto-show, after a text field got focus.
    auto_show_pending: Option<RegistrationToken>,

    keymap: Option<SystemKeymap>,
    group: u32,
    sink: Sink,

    rows: [Vec<Key>; layout::ROWS],
    /// Modifiers, Caps, the word being typed: what a click types.
    typing: Typing,

    predictor: Predictor,
    /// One entry per strip slot; words keep their slot while you type.
    suggestions: Vec<Option<String>>,
    /// The strip as it was before a key that Backspace can undo (a misclicked
    /// digit or symbol), so undoing it brings back the same order.
    undo_slots: Option<Vec<Option<String>>>,

    /// Settings, and the panel's position and size (x, y, width, height).
    config: Config,
    tray: Option<ksni::blocking::Handle<tray::Tray>>,
    renderer: Renderer,
    /// The logo of Plasma's application launcher, which the Super key shows
    /// once `kde::find_launcher_logo` has found it. Until then, and if it
    /// finds none, the key says Super.
    launcher_logo: Option<Picture>,
    hits: Vec<(Rect, Target)>,
    /// Desktop prefers dark (from the portal); used when the theme follows the system.
    system_dark: bool,
    /// The desktop's KDE colour scheme, for the "Match system theme" option.
    system_colors: Option<Palette>,
    exit: bool,
}

// ---------------------------------------------------------------- input method

struct ImData;
struct ImContextData;

/// User data for protocol objects that send no events PointKeys needs.
struct ProtocolData;

impl Dispatch2<OrgKdeKwinFakeInput, App> for ProtocolData {
    fn event(
        &self,
        _: &mut App,
        _: &OrgKdeKwinFakeInput,
        _: <OrgKdeKwinFakeInput as wayland_client::Proxy>::Event,
        _: &Connection,
        _: &QueueHandle<App>,
    ) {
    }
}
impl Dispatch2<WpFractionalScaleManagerV1, App> for ProtocolData {
    fn event(
        &self,
        _: &mut App,
        _: &WpFractionalScaleManagerV1,
        _: <WpFractionalScaleManagerV1 as wayland_client::Proxy>::Event,
        _: &Connection,
        _: &QueueHandle<App>,
    ) {
    }
}
impl Dispatch2<ZwpInputPanelV1, App> for ProtocolData {
    fn event(
        &self,
        _: &mut App,
        _: &ZwpInputPanelV1,
        _: <ZwpInputPanelV1 as wayland_client::Proxy>::Event,
        _: &Connection,
        _: &QueueHandle<App>,
    ) {
    }
}
impl Dispatch2<ZwpInputPanelSurfaceV1, App> for ProtocolData {
    fn event(
        &self,
        _: &mut App,
        _: &ZwpInputPanelSurfaceV1,
        _: <ZwpInputPanelSurfaceV1 as wayland_client::Proxy>::Event,
        _: &Connection,
        _: &QueueHandle<App>,
    ) {
    }
}
impl Dispatch2<WpViewporter, App> for ProtocolData {
    fn event(
        &self,
        _: &mut App,
        _: &WpViewporter,
        _: <WpViewporter as wayland_client::Proxy>::Event,
        _: &Connection,
        _: &QueueHandle<App>,
    ) {
    }
}
impl Dispatch2<WpViewport, App> for ProtocolData {
    fn event(&self, _: &mut App, _: &WpViewport, _: <WpViewport as wayland_client::Proxy>::Event, _: &Connection, _: &QueueHandle<App>) {}
}
impl Dispatch2<WpFractionalScaleV1, App> for ProtocolData {
    fn event(&self, app: &mut App, _: &WpFractionalScaleV1, event: wp_fractional_scale_v1::Event, _: &Connection, _: &QueueHandle<App>) {
        if let wp_fractional_scale_v1::Event::PreferredScale { scale } = event
            && scale != app.scale120
        {
            app.scale120 = scale;
            app.pool = None;
            app.dirty = true;
        }
    }
}

/// A wl_display.sync after moving the panel: once done, KWin has applied the move.
struct MoveSync;

impl Dispatch2<wl_callback::WlCallback, App> for MoveSync {
    fn event(&self, app: &mut App, _: &wl_callback::WlCallback, _: wl_callback::Event, _: &Connection, _: &QueueHandle<App>) {
        app.move_sync_pending = false;
    }
}

impl Dispatch2<ZwpInputMethodV1, App> for ImData {
    fn event(&self, app: &mut App, _: &ZwpInputMethodV1, event: zwp_input_method_v1::Event, _: &Connection, _: &QueueHandle<App>) {
        match event {
            zwp_input_method_v1::Event::Activate { id } => {
                app.stop_repeat_of_old_field();
                app.sink.activate(id);
                app.typing.sensitive = false;
                app.reset_field();
                app.field_focused();
            }
            zwp_input_method_v1::Event::Deactivate { context } => {
                let was_active = app.sink.deactivate(&context);
                if was_active {
                    app.stop_repeat_of_old_field();
                    app.reset_field();
                    app.field_unfocused();
                }
            }
            _ => {}
        }
    }

    fn event_created_child(opcode: u16, qh: &QueueHandle<App>) -> Arc<dyn ObjectData> {
        match opcode {
            zwp_input_method_v1::EVT_ACTIVATE_OPCODE => qh.make_data::<ZwpInputMethodContextV1, _>(ImContextData),
            _ => panic!("unexpected child object for zwp_input_method_v1 opcode {opcode}"),
        }
    }
}

impl Dispatch2<ZwpInputMethodContextV1, App> for ImContextData {
    fn event(
        &self,
        app: &mut App,
        ctx: &ZwpInputMethodContextV1,
        event: zwp_input_method_context_v1::Event,
        _: &Connection,
        _: &QueueHandle<App>,
    ) {
        let was_uncertain = app.sink.text_uncertain();
        match app.sink.context_event(ctx, event) {
            // A suffix completion ("hel" + "lo ") is sent as plain text.
            // Drop it, along with any pending accent, when its prefix is gone.
            Notice::WordReset => {
                // A client can switch fields without replacing the context.
                // Ordinary cursor and surrounding-text reports are separate.
                app.stop_repeat_of_old_field();
                app.reset_field();
            }
            Notice::MovedElsewhere => app.reset_field(),
            Notice::Sensitive(sensitive) => {
                if sensitive != app.typing.sensitive {
                    app.stop_repeat_of_old_field();
                }
                app.typing.sensitive = sensitive;
                if sensitive {
                    // A password field: drop the word, which clears the strip now.
                    app.reset_field();
                } else {
                    app.update_suggestions();
                }
            }
            Notice::Reported => {
                app.dirty |= was_uncertain != app.sink.text_uncertain();
                app.confirm_learning(true);
            }
            Notice::Nothing => {}
        }
    }
}

// ---------------------------------------------------------------- setup

/// How the app runs: as the keyboard, or once to render a PNG.
pub enum Mode {
    Keyboard { force_visible: bool },
    Render { path: String, theme: ThemeChoice, word: String },
}

/// Render the keyboard with default settings to a PNG (no window, tray or uinput).
pub fn render_png(path: &str, theme: ThemeChoice, word: &str) -> bool {
    run(Mode::Render { path: path.to_string(), theme, word: word.to_string() })
}

/// Returns false if the keyboard couldn't start or a render failed.
pub fn run(mode: Mode) -> bool {
    let keyboard = matches!(mode, Mode::Keyboard { .. });
    let conn = match Connection::connect_to_env() {
        Ok(conn) => conn,
        Err(err) => {
            eprintln!("pointkeys: cannot connect to a Wayland compositor ({err}). It runs in a KDE Plasma Wayland session.");
            return false;
        }
    };
    let (globals, event_queue) = registry_queue_init::<App>(&conn).expect("registry");
    let qh = event_queue.handle();
    let mut event_loop: EventLoop<App> = EventLoop::try_new().expect("event loop");
    let loop_handle = event_loop.handle();
    WaylandSource::new(conn.clone(), event_queue).insert(loop_handle.clone()).expect("wayland source");

    let compositor = CompositorState::bind(&globals, &qh).expect("wl_compositor");
    let Ok(layer_shell) = LayerShell::bind(&globals, &qh) else {
        eprintln!("pointkeys: this compositor lacks layer-shell (zwlr_layer_shell_v1); KWin 6 has it.");
        return false;
    };
    let shm = Shm::bind(&globals, &qh).expect("wl_shm");
    let cursor_shapes = CursorShapeManager::bind(&globals, &qh).ok();
    let input_method = if keyboard { globals.bind::<ZwpInputMethodV1, App, ImData>(&qh, 1..=1, ImData).ok() } else { None };
    if keyboard {
        eprintln!(
            "pointkeys: input method {}",
            if input_method.is_some() { "available (launched by KWin)" } else { "not available; sending all text as key presses" }
        );
    }
    let input_panel =
        if input_method.is_some() { globals.bind::<ZwpInputPanelV1, App, ProtocolData>(&qh, 1..=1, ProtocolData).ok() } else { None };
    // Key presses through KWin, without /dev/uinput (see keys.rs).
    let fake_input = if keyboard { globals.bind::<OrgKdeKwinFakeInput, App, ProtocolData>(&qh, 4..=5, ProtocolData).ok() } else { None };
    if keyboard {
        eprintln!("pointkeys: key presses through {}", if fake_input.is_some() { "KWin fake input" } else { "/dev/uinput" });
    }

    let (tx, rx): (channel::Sender<Msg>, Channel<Msg>) = channel::channel();
    loop_handle
        .insert_source(rx, |event, _, app: &mut App| {
            if let channel::Event::Msg(msg) = event {
                app.handle_msg(msg);
            }
        })
        .expect("channel");
    let config = match &mode {
        Mode::Keyboard { .. } => {
            ipc::listen(tx.clone());
            kde::find_launcher_logo(tx.clone());
            kde::watch_layout(tx.clone());
            kde::watch_color_scheme(tx.clone());
            if input_panel.is_some() {
                kde::watch_screen_lock(tx.clone());
            }
            Config::load()
        }
        // Default settings, so the image doesn't depend on anyone's config.
        Mode::Render { theme, .. } => Config { theme: *theme, panel_opacity: 1.0, ..Config::default() },
    };
    // A hand-edited or damaged config can hold any size; a zero-sized
    // layer surface is never shown, and a huge one can't be allocated.
    let config = Config {
        width: config.width.clamp(MIN_W, MAX_SIDE),
        height: config.height.clamp(MIN_H, MAX_SIDE),
        x: config.x.max(0),
        y: config.y.max(0),
        ..config
    };
    let data_file = |name: &str| {
        [data_dir().join(name), std::path::PathBuf::from("/usr/share/pointkeys").join(name)]
            .into_iter()
            .chain(std::env::current_exe().ok().and_then(|exe| Some(exe.parent()?.join("../../data").join(name))))
            .find(|path| path.exists())
    };
    // Rendering uses the plain dictionary, never words learned from your typing.
    let learned = |name: &str| if keyboard { data_dir().join(name) } else { std::path::PathBuf::from("/dev/null") };
    let mut predictor = Predictor::new(predict::Paths {
        words: data_file("words.txt"),
        next: data_file("next.txt"),
        learned: learned("learned.txt"),
        learned_next: learned("learned_next.txt"),
    });
    // With suggestions off, the word lists would only take memory.
    if config.suggestions {
        predictor.load_dictionary();
    }
    predictor.set_use_learned(config.learning);
    let tray = if keyboard { tray::spawn(tx, &config, input_method.is_some()) } else { None };

    let mut app = App {
        conn: conn.clone(),
        qh: qh.clone(),
        registry_state: RegistryState::new(&globals),
        seat_state: SeatState::new(&globals, &qh),
        output_state: OutputState::new(&globals, &qh),
        compositor,
        layer_shell,
        shm,
        cursor_shapes,
        cursor_device: None,
        loop_handle,
        layer: None,
        input_panel,
        lock_panel: None,
        lock_size: (0, 0),
        screen_locked: false,
        lock_output: None,
        pool: None,
        configured: false,
        scale: 1,
        fractional_manager: globals.bind(&qh, 1..=1, ProtocolData).ok(),
        viewporter: globals.bind(&qh, 1..=1, ProtocolData).ok(),
        fractional: None,
        scale120: 0,
        frame_pending: false,
        dirty: false,
        pointer: None,
        touch: None,
        finger: None,
        other_fingers: Vec::new(),
        touch_cycle: None,
        pointer_serial: 0,
        relative_state: RelativePointerState::bind(&globals, &qh),
        relative_pointer: None,
        last_relative: None,
        panel_output: None,
        learned_save_pending: false,
        unconfirmed: Unconfirmed::default(),
        config_dirty: false,
        opacity_rest: 0.0,
        move_sync_pending: false,
        keyboard: None,
        pointer_pos: (0.0, 0.0),
        mouse_pos: (0.0, 0.0),
        hover: None,
        pressed: None,
        drag: None,
        repeat: None,
        hold: None,
        auto_shown: false,
        below_menu: false,
        auto_hide: None,
        auto_show_pending: None,
        keymap: None,
        group: 0,
        sink: Sink::new(if keyboard { Keys::new(fake_input) } else { Keys::disabled() }),
        rows: layout::rows(false, false),
        typing: Typing::new(),
        predictor,
        suggestions: vec![None; SUGGESTION_SLOTS],
        undo_slots: None,
        config,
        tray,
        renderer: Renderer::new(),
        // A picture for the README shows Plasma's own logo, whatever this
        // computer's launcher has.
        launcher_logo: if keyboard { None } else { kde::launcher_logo(false) },
        hits: Vec::new(),
        system_dark: true,
        system_colors: if matches!(mode, Mode::Render { theme: ThemeChoice::SystemColors, .. }) { kde::system_colors_now() } else { None },
        exit: false,
    };
    let force_visible = match mode {
        Mode::Keyboard { force_visible } => force_visible,
        Mode::Render { path, word, .. } => return render_to_file(&mut app, &mut event_loop, &path, &word),
    };
    if force_visible || app.config.start_visible {
        app.show();
    }
    if !app.sink.keys_available() {
        // KWin didn't offer fake input (an old KWin without the desktop-file
        // entry, or another compositor) and there's no udev rule. Text still
        // works through the input method, but Enter, Backspace and the rest
        // silently wouldn't, and the log is somewhere nobody looks.
        kde::alert(
            "PointKeys can't send key presses",
            "KWin didn't allow its fake-input protocol and /dev/uinput isn't accessible, so Enter, Backspace, arrows, Tab, Esc and shortcuts won't work. In the PointKeys folder, run: sudo ./install/install.sh --system. The keys work right after, without logging out.",
        );
    }

    while !app.exit {
        if let Err(err) = event_loop.dispatch(None, &mut app) {
            eprintln!("pointkeys: event loop error: {err}");
            break;
        }
        if app.config_dirty && app.drag.is_none() {
            app.config.save();
            app.config_dirty = false;
        }
        if app.dirty && !app.frame_pending {
            app.draw();
        }
        let _ = app.conn.flush();
    }
    app.predictor.save();
    app.config.save();
    true
}

fn render_to_file(app: &mut App, event_loop: &mut EventLoop<App>, path: &str, word: &str) -> bool {
    // Wait for the compositor to send the keymap (labels come from it).
    let deadline = Instant::now() + Duration::from_secs(3);
    while app.keymap.is_none() && Instant::now() < deadline {
        if event_loop.dispatch(Some(Duration::from_millis(50)), app).is_err() {
            break;
        }
    }
    if app.keymap.is_none() {
        eprintln!("pointkeys: no keymap received; can't render labels");
        return false;
    }
    app.config.width = 1000;
    app.config.height = layout::proportional_height(1000.0, app.config.function_row).round() as u32;
    app.typing.set_word(word);
    app.update_suggestions();
    let (pw, ph) = app.buffer_size(1.0);
    let Some(mut pixmap) = Pixmap::new(pw as u32, ph as u32) else { return false };
    app.paint(&mut pixmap.as_mut(), 1.0);
    match pixmap.save_png(path) {
        Ok(()) => {
            eprintln!("pointkeys: wrote {path} ({}x{})", app.config.width, app.config.height);
            true
        }
        Err(err) => {
            eprintln!("pointkeys: could not write {path}: {err}");
            false
        }
    }
}

// ---------------------------------------------------------------- behaviour

/// The shared memory one frame takes. SlotPool rounds its slots up to 64 bytes;
/// a pool even slightly smaller than that doubles for its first frame.
fn frame_bytes(width: i32, height: i32) -> usize {
    (width as usize * height as usize * 4).next_multiple_of(64)
}

impl App {
    fn handle_msg(&mut self, msg: Msg) {
        match msg {
            Msg::Toggle => {
                if self.layer.is_some() {
                    self.hide();
                } else {
                    self.show();
                }
            }
            Msg::Show => self.show(),
            Msg::Hide => self.hide(),
            Msg::Quit => self.exit = true,
            Msg::Suggestions(on) => {
                self.config.suggestions = on;
                self.config_dirty = true;
                // A word typed before the switch mustn't pair with one after it.
                self.reset_field();
                if on {
                    self.predictor.load_dictionary();
                } else {
                    self.predictor.unload_dictionary();
                }
                self.update_suggestions();
                self.update_tray();
            }
            Msg::Learning(on) => {
                self.config.learning = on;
                self.config_dirty = true;
                self.predictor.set_use_learned(on);
                // A word typed before the switch mustn't pair with one after it.
                self.reset_field();
                self.update_suggestions();
                self.update_tray();
            }
            Msg::ForgetLearned => {
                // A word typed before Forget must not return in a new pair.
                self.reset_field();
                if let Err(err) = self.predictor.forget() {
                    kde::alert(
                        "PointKeys couldn't forget everything",
                        format!("It couldn't clear {err}. It will try again the next time it saves."),
                    );
                }
                self.update_suggestions();
            }
            Msg::Theme(theme) => {
                self.config.theme = theme;
                self.config_dirty = true;
                self.dirty = true;
                self.update_tray();
            }
            Msg::SystemDark(dark) => {
                self.system_dark = dark;
                self.dirty = true;
            }
            Msg::SystemColors(palette) => {
                self.system_colors = palette;
                self.dirty = true;
            }
            Msg::LauncherLogo(logo) => {
                self.launcher_logo = Some(logo);
                self.dirty = true;
            }
            Msg::AutoShow(on) => {
                self.config.auto_show = on;
                self.config_dirty = true;
                if !on {
                    // Keep the keyboard where it is; it's the user's now.
                    self.auto_shown = false;
                    self.cancel_auto_hide();
                    self.cancel_auto_show();
                }
                self.update_tray();
            }
            Msg::ScreenLocked(true) => self.show_on_lock_screen(),
            Msg::ScreenLocked(false) => self.leave_lock_screen(),
            Msg::FunctionRow(on) => {
                self.config.function_row = on;
                self.config_dirty = true;
                self.hover = None;
                self.pressed = None;
                self.stop_repeat();
                self.dirty = true;
                self.update_tray();
            }
            // The overlay layer keeps the keyboard above Kickoff and
            // fullscreen windows, but also above the tray menu. Drop it to
            // the top layer while the menu is open; ksni doesn't say when the
            // menu closes, so it goes back up on the next click or tap on it.
            // Not on hover: KWin doesn't grab the pointer for the menu, so
            // passing over the keyboard would cover the open menu again.
            Msg::TrayMenuOpened => {
                if let Some(layer) = &self.layer {
                    layer.set_layer(Layer::Top);
                    layer.commit();
                    self.below_menu = true;
                }
            }
            Msg::Group(group) => {
                self.group = group;
                if let Some(km) = self.keymap.as_mut() {
                    km.set_group(group);
                }
                self.refresh_rows();
                self.dirty = true;
            }
        }
    }

    /// Rebuilds the rows for the active layout: with the ISO key left of Z
    /// and right Alt only when that layout needs them.
    fn refresh_rows(&mut self) {
        let iso = self.keymap.as_mut().is_some_and(|km| km.needs_iso_key());
        let altgr = self.keymap.as_ref().is_some_and(|km| km.level3_code() == Some(layout::MOD_ALT_R));
        let rows = layout::rows(iso, altgr);
        if rows.iter().zip(&self.rows).any(|(a, b)| a.len() != b.len()) {
            // Cancel before dropping modifiers that the new layout lacks.
            self.touch_cancel();
            self.rows = rows;
            self.hover = None;
            self.pressed = None;
            self.stop_repeat();
            self.dirty = true;
        }
        // A modifier whose key just disappeared would stay held with no way
        // to turn it off (AltGr locked on German, then a switch to US).
        let rows = &self.rows;
        self.typing.drop_mods(|code| rows.iter().flatten().any(|k| k.code == code));
    }

    /// The surface the keyboard is drawn on: the floating layer surface, or
    /// the lock-screen panel while the screen is locked.
    fn surface(&self) -> Option<wl_surface::WlSurface> {
        match &self.lock_panel {
            Some((surface, _)) => Some(surface.clone()),
            None => self.layer.as_ref().map(|l| l.wl_surface().clone()),
        }
    }

    fn locked(&self) -> bool {
        self.screen_locked
    }

    /// The size the keyboard is drawn at, in surface units.
    fn size(&self) -> (u32, u32) {
        if self.locked() { self.lock_size } else { (self.config.width, self.config.height) }
    }

    /// The lock screen's password field sits a little below the middle, and
    /// KWin puts the keyboard at the bottom: keep it to the bottom third of
    /// the screen, with the same shape.
    fn size_for_lock_screen(&self, output: &wl_output::WlOutput) -> (u32, u32) {
        let (w, h) = (self.config.width as f32, self.config.height as f32);
        let Some((ow, oh)) = self.output_state.info(output).and_then(|i| i.logical_size) else {
            return (self.config.width, self.config.height);
        };
        let f = (ow as f32 / w).min(oh as f32 * LOCK_SCREEN_HEIGHT / h).min(1.0);
        (((w * f).floor() as u32).max(MIN_W), ((h * f).floor() as u32).max(MIN_H))
    }

    /// The screen locked: hide the floating keyboard and offer the keyboard
    /// to KWin as an input-method panel, which it shows over the lock screen
    /// when the password field asks for it (a touch, or the lock screen's
    /// Virtual Keyboard button). KWin places it at the bottom, centred.
    /// Whether the floating keyboard comes back afterwards is
    /// `config.start_visible`, which nothing here changes.
    fn show_on_lock_screen(&mut self) {
        if self.input_panel.is_none() || self.locked() {
            return;
        }
        // Read before hide(), which forgets the panel's output.
        let Some(output) = self.panel_output.clone().or_else(|| self.output_state.outputs().next()) else { return };
        let start_visible = self.config.start_visible;
        self.hide();
        self.config.start_visible = start_visible;
        self.screen_locked = true;
        self.create_lock_panel(output);
    }

    fn create_lock_panel(&mut self, output: wl_output::WlOutput) {
        let Some(input_panel) = self.input_panel.clone() else { return };
        self.lock_size = self.size_for_lock_screen(&output);
        let surface = self.create_surface();
        let panel = input_panel.get_input_panel_surface(&surface, &self.qh, ProtocolData);
        panel.set_toplevel(&output, zwp_input_panel_surface_v1::Position::CenterBottom as u32);
        self.lock_panel = Some((surface, panel));
        self.lock_output = Some(output);
        // An input panel gets no configure: its size is ours to choose.
        self.configured = true;
        self.frame_pending = false;
        self.dirty = true;
    }

    fn drop_lock_panel(&mut self) {
        self.lock_output = None;
        let Some((surface, _panel)) = self.lock_panel.take() else { return };
        self.touch_cancel();
        self.stop_repeat();
        self.drag = None;
        self.pressed = None;
        self.hover = None;
        self.drop_fractional();
        // input_panel_surface has no destructor; destroying the surface ends it.
        surface.destroy();
        self.panel_output = None;
        self.pool = None;
        self.configured = false;
        self.frame_pending = false;
    }

    /// The screen unlocked: remove the lock-screen panel and bring the
    /// floating keyboard back if it was showing, or if auto-show is on and a
    /// text field already has focus (its activate can arrive before the
    /// unlock does, and was ignored while locked).
    fn leave_lock_screen(&mut self) {
        if !self.locked() {
            return;
        }
        self.drop_lock_panel();
        self.screen_locked = false;
        let start_visible = self.config.start_visible;
        if start_visible {
            self.show();
        } else if self.config.auto_show && self.sink.in_field() {
            self.show();
            self.auto_shown = true;
        }
        self.config.start_visible = start_visible;
    }

    fn show(&mut self) {
        if self.locked() {
            // Shown once the screen unlocks.
            self.config.start_visible = true;
            self.config_dirty = true;
            return;
        }
        // Opened on purpose, so it stays open when the field loses focus,
        // even if a text field opened it first. Auto-show marks its own
        // opens as auto-shown after this.
        self.auto_shown = false;
        self.cancel_auto_hide();
        if self.layer.is_some() {
            if !self.config.start_visible {
                self.config.start_visible = true;
                self.config_dirty = true;
            }
            return;
        }
        self.fit_to_output();
        let surface = self.create_surface();
        let layer = self.layer_shell.create_layer_surface(&self.qh, surface, Layer::Overlay, Some("pointkeys"), None);
        layer.set_anchor(Anchor::TOP | Anchor::LEFT);
        layer.set_exclusive_zone(-1);
        layer.set_keyboard_interactivity(KeyboardInteractivity::None);
        layer.set_margin(self.config.y, 0, 0, self.config.x);
        layer.set_size(self.config.width, self.config.height);
        layer.commit();
        self.layer = Some(layer);
        self.below_menu = false;
        self.configured = false;
        self.frame_pending = false;
        // Saved right after this event: at logout KWin terminates the process,
        // and a hide followed by a show would leave the saved config saying hidden.
        self.config.start_visible = true;
        self.config_dirty = true;
        self.update_tray();
    }

    /// Back on the overlay layer after the tray menu (see `Msg::TrayMenuOpened`).
    fn above_menu_again(&mut self) {
        if std::mem::take(&mut self.below_menu)
            && let Some(layer) = &self.layer
        {
            layer.set_layer(Layer::Overlay);
            layer.commit();
        }
    }

    /// A surface to draw the keyboard on, at 100% until KWin says otherwise.
    /// KWin reports a new surface's scale only if it isn't 100%. Without
    /// starting over, a keyboard last shown on a TV at 200% was still drawn at
    /// 200% on a monitor at 100%, with four times the memory.
    fn create_surface(&mut self) -> wl_surface::WlSurface {
        let surface = self.compositor.create_surface(&self.qh);
        self.scale = 1;
        self.scale120 = 0;
        if let (Some(manager), Some(viewporter)) = (&self.fractional_manager, &self.viewporter) {
            self.fractional = Some((
                manager.get_fractional_scale(&surface, &self.qh, ProtocolData),
                viewporter.get_viewport(&surface, &self.qh, ProtocolData),
            ));
        }
        surface
    }

    /// Destroy the per-surface scaling objects (before the surface goes).
    fn drop_fractional(&mut self) {
        if let Some((fractional, viewport)) = self.fractional.take() {
            fractional.destroy();
            viewport.destroy();
        }
    }

    fn hide(&mut self) {
        self.auto_shown = false;
        self.cancel_auto_hide();
        self.cancel_auto_show();
        if self.locked() {
            // Stays hidden once the screen unlocks.
            self.config.start_visible = false;
            self.config_dirty = true;
            return;
        }
        if self.layer.is_none() {
            return;
        }
        self.touch_cancel();
        self.stop_repeat();
        self.drag = None;
        self.pressed = None;
        self.hover = None;
        self.drop_fractional();
        self.layer = None;
        self.panel_output = None;
        self.pool = None;
        self.configured = false;
        self.frame_pending = false;
        self.config.start_visible = false;
        self.config_dirty = true;
        self.predictor.save();
        self.update_tray();
        // Most of the time it's hidden: don't hold on to what typing freed.
        predict::release_free_memory();
    }

    /// A text field got focus. With auto-show on, show the keyboard if it's hidden.
    /// A field that loses focus and another that gains it right after (moving
    /// between fields, or inside Kickoff) cancel the pending hide.
    fn field_focused(&mut self) {
        if !self.config.auto_show || self.locked() {
            return;
        }
        self.cancel_auto_hide();
        if self.layer.is_some() || self.auto_show_pending.is_some() {
            return;
        }
        // Wait a moment: some apps report a field as focused and then, a few
        // milliseconds later, not (System Monitor when its window gets focus
        // back), which would flash the keyboard.
        let timer = Timer::from_duration(AUTO_SHOW_DELAY);
        self.auto_show_pending = self
            .loop_handle
            .insert_source(timer, |_, _, app: &mut App| {
                app.auto_show_pending = None;
                if app.config.auto_show && !app.locked() && app.layer.is_none() && app.sink.in_field() {
                    // Auto-show doesn't change whether the keyboard shows at login.
                    let start_visible = app.config.start_visible;
                    app.show();
                    app.config.start_visible = start_visible;
                    app.auto_shown = true;
                }
                TimeoutAction::Drop
            })
            .ok();
    }

    fn cancel_auto_show(&mut self) {
        if let Some(token) = self.auto_show_pending.take() {
            self.loop_handle.remove(token);
        }
    }

    /// A text field lost focus: hide the keyboard soon, if auto-show opened it.
    fn field_unfocused(&mut self) {
        self.cancel_auto_show();
        if !self.auto_shown || self.auto_hide.is_some() {
            return;
        }
        let timer = Timer::from_duration(AUTO_HIDE_DELAY);
        self.auto_hide = self
            .loop_handle
            .insert_source(timer, |_, _, app: &mut App| {
                app.auto_hide = None;
                if app.auto_shown && !app.sink.in_field() {
                    let start_visible = app.config.start_visible;
                    app.hide();
                    app.config.start_visible = start_visible;
                }
                TimeoutAction::Drop
            })
            .ok();
    }

    fn cancel_auto_hide(&mut self) {
        if let Some(token) = self.auto_hide.take() {
            self.loop_handle.remove(token);
        }
    }

    fn update_tray(&self) {
        if let Some(tray) = &self.tray {
            let (visible, suggestions, learning, function_row, auto_show, theme) = (
                self.layer.is_some(),
                self.config.suggestions,
                self.config.learning,
                self.config.function_row,
                self.config.auto_show,
                self.config.theme,
            );
            // ksni's blocking update() waits for the D-Bus round-trip; don't
            // stall the Wayland event loop on it.
            let tray = tray.clone();
            std::thread::spawn(move || {
                tray.update(move |t| {
                    t.visible = visible;
                    t.suggestions = suggestions;
                    t.learning = learning;
                    t.function_row = function_row;
                    t.auto_show = auto_show;
                    t.theme = theme;
                });
            });
        }
    }

    /// The focused field changed under us: drop the word and any pending dead key.
    fn reset_field(&mut self) {
        self.unconfirmed.clear();
        let out = self.typing.field_reset(self.keymap.as_mut());
        self.send(out);
    }

    /// Whether to record a finished word. Only while suggestions and
    /// learning are both on (an empty strip shouldn't keep recording), and
    /// only in a text field that said what kind it is and reports its text:
    /// anywhere else a password can't be told apart, such as one typed at a
    /// terminal's sudo prompt. Never on the lock screen.
    fn recording(&self) -> bool {
        self.config.suggestions && self.config.learning && self.sink.field_learnable() && !self.locked()
    }

    /// Send what a click typed, then refresh the suggestions.
    fn send(&mut self, outputs: Vec<Output>) {
        for output in outputs {
            match output {
                Output::Learn(_) | Output::LearnPair(..) => {
                    if self.recording() {
                        self.unconfirmed.hold(output);
                        // Before anything sent after it.
                        self.confirm_learning(false);
                    }
                }
                output => {
                    if self.sink.send(output, self.keymap.as_mut()) == Sent::Cancelled {
                        // The cursor moved off the word the suggestion was
                        // for: start afresh where it is now.
                        let out = self.typing.field_reset(self.keymap.as_mut());
                        self.send(out);
                        return;
                    }
                }
            }
        }
        self.update_suggestions();
    }

    /// Learn the finished words that their field shows right before the
    /// cursor: in its last report, with what we committed since, if that
    /// report showed the complete word (see `sink::field_shows`).
    /// A replacement, or a next word accepted with nothing typed, waits for a
    /// later report. Held learning is dropped when the field changes or
    /// another word is finished. `reported`: the field just reported its text.
    fn confirm_learning(&mut self, reported: bool) {
        if self.sink.text_uncertain() {
            return;
        }
        if !self.recording() {
            self.unconfirmed.clear();
            return;
        }
        for learning in self.unconfirmed.confirmed(|words| self.sink.shows_words(words, reported)) {
            match learning {
                Output::Learn(word) => self.predictor.learn(&word),
                Output::LearnPair(previous, word) => self.predictor.learn_pair(&previous, &word),
                _ => continue,
            }
            self.schedule_learned_save();
        }
    }

    /// Save learned words a few seconds after a change. They used to be saved
    /// only on hide and on a clean exit, so words learned before the process
    /// was terminated (as KWin does at logout) were lost.
    fn schedule_learned_save(&mut self) {
        if self.learned_save_pending {
            return;
        }
        self.learned_save_pending = true;
        let timer = Timer::from_duration(Duration::from_secs(3));
        let _ = self.loop_handle.insert_source(timer, |_, _, app: &mut App| {
            app.learned_save_pending = false;
            app.predictor.save();
            TimeoutAction::Drop
        });
    }

    fn update_suggestions(&mut self) {
        let word = self.typing.word();
        self.suggestions = if !self.config.suggestions || self.typing.sensitive || self.locked() {
            vec![None; SUGGESTION_SLOTS]
        } else if !word.is_empty() {
            self.predictor.arrange(word, self.typing.previous(), &self.suggestions)
        } else if let Some(previous) = self.typing.previous() {
            let mut next: Vec<Option<String>> = self.predictor.next_words(previous, SUGGESTION_SLOTS).into_iter().map(Some).collect();
            next.resize(SUGGESTION_SLOTS, None);
            next
        } else {
            vec![None; SUGGESTION_SLOTS]
        };
        self.dirty = true;
    }

    /// Paint and accept the same slots. Keep the ordering while waiting
    /// for the next report to confirm which line has the cursor.
    fn visible_suggestion(&self, index: usize) -> Option<&String> {
        if self.sink.text_uncertain() {
            return None;
        }
        self.suggestions.get(index)?.as_ref()
    }

    fn accept_suggestion(&mut self, index: usize) {
        let Some(suggestion) = self.visible_suggestion(index).cloned() else { return };
        let out = self.typing.accept(&suggestion);
        self.send(out);
    }

    fn perform_key(&mut self, row: usize, index: usize, right_click: bool) {
        let key = self.rows[row][index];
        let shown = self.suggestions.clone();
        let out = self.typing.key(key, right_click, self.keymap.as_mut());
        if self.typing.undid() {
            // Arranging from the old slots keeps every word where it was.
            if let Some(slots) = self.undo_slots.take() {
                self.suggestions = slots;
            }
        } else {
            self.undo_slots = self.typing.can_undo().then_some(shown);
        }
        self.send(out);
    }

    /// A modifier was pressed: a long press if still held after `LONG_PRESS`,
    /// otherwise a click when released (see `on_release`).
    fn start_hold(&mut self, row: usize, index: usize) {
        self.stop_repeat();
        let timer = Timer::from_duration(LONG_PRESS);
        let token = self.loop_handle.insert_source(timer, move |_, _, app: &mut App| {
            app.hold = None;
            let code = app.rows[row][index].code;
            if app.finger.is_some() {
                app.touch_cycle = Some((code, app.typing.mods().latch(code)));
            }
            app.typing.long_press(code);
            app.dirty = true;
            TimeoutAction::Drop
        });
        if let Ok(token) = token {
            self.hold = Some((token, row, index));
        }
    }

    fn start_repeat(&mut self, row: usize, index: usize) {
        self.stop_repeat();
        let code = self.rows[row][index].code;
        let timer = Timer::from_duration(REPEAT_DELAY);
        self.repeat = self
            .loop_handle
            .insert_source(timer, move |_, _, app: &mut App| {
                app.perform_key(row, index, false);
                TimeoutAction::ToDuration(REPEAT_INTERVAL)
            })
            .ok()
            .map(|token| (token, code));
    }

    /// Stop key repeat, and drop a modifier hold without acting on it.
    /// Another field got focus, or this one lost it: a key held in the old
    /// field must not go on in the new one, and neither must a modifier's
    /// long press. Except Tab: going from field to field is what it does.
    fn stop_repeat_of_old_field(&mut self) {
        if !matches!(self.repeat, Some((_, layout::KEY_TAB))) {
            self.stop_repeat();
        }
    }

    fn stop_repeat(&mut self) {
        if let Some((token, _)) = self.repeat.take() {
            self.loop_handle.remove(token);
        }
        if let Some((token, ..)) = self.hold.take() {
            self.loop_handle.remove(token);
        }
    }

    // ------------------------------------------------------------ geometry

    fn layout_hits(&mut self) {
        let (w, h) = self.size();
        let (w, h) = (w as f32, h as f32);
        self.hits = layout::targets(w, h, self.config.function_row, &self.rows);
        // On the lock screen KWin places the keyboard and shows or hides it,
        // so the grip, × and the resize corner aren't drawn.
        if self.locked() {
            self.hits.retain(|&(_, target)| !matches!(target, Target::Move | Target::Hide | Target::Resize));
        }
    }

    fn hit(&self, (px, py): (f64, f64)) -> Option<Target> {
        self.hits.iter().find(|(r, _)| r.contains(px as f32, py as f32)).map(|hit| hit.1)
    }

    fn set_cursor(&self, target: Option<Target>) {
        if let Some(device) = &self.cursor_device {
            let shape = match target {
                // Empty space moves the keyboard, like the grip.
                Some(Target::Move) | None => Shape::Move,
                Some(Target::Resize) => Shape::NwseResize,
                _ => Shape::Default,
            };
            device.set_shape(self.pointer_serial, shape);
        }
    }

    /// Keeps the panel on the output. After a resolution or scale change, or on
    /// a smaller monitor, the saved position (or size) may no longer fit, and a
    /// panel whose move handle is off-screen can't be dragged back.
    fn fit_to_output(&mut self) {
        if self.locked() {
            // The screen's size can arrive after the lock-screen panel is made
            // (when KWin starts us while the screen is locked): size it again.
            if let Some(output) = self.lock_output.clone() {
                let size = self.size_for_lock_screen(&output);
                if size != self.lock_size {
                    self.lock_size = size;
                    self.pool = None;
                    self.dirty = true;
                }
            }
            return;
        }
        if let Some((ow, oh)) = self.output_size() {
            self.fit_to(ow, oh);
        }
    }

    fn fit_to(&mut self, ow: i32, oh: i32) {
        if self.drag.is_some() || self.locked() || ow <= 0 || oh <= 0 {
            return;
        }
        let (mut w, mut h) = (self.config.width, self.config.height);
        if w as i32 > ow || h as i32 > oh {
            // Shrink, keeping the panel's shape.
            let f = (ow as f32 / w as f32).min(oh as f32 / h as f32);
            w = ((w as f32 * f).floor() as u32).max(MIN_W.min(ow as u32));
            h = ((h as f32 * f).floor() as u32).max(MIN_H.min(oh as u32));
        }
        let x = self.config.x.clamp(0, (ow - w as i32).max(0));
        let y = self.config.y.clamp(0, (oh - h as i32).max(0));
        if (w, h, x, y) == (self.config.width, self.config.height, self.config.x, self.config.y) {
            return;
        }
        self.record_position(x, y);
        (self.config.width, self.config.height) = (w, h);
        if let Some(layer) = &self.layer {
            layer.set_size(w, h);
            layer.set_margin(y, 0, 0, x);
            layer.commit();
        }
        self.config_dirty = true;
        self.dirty = true;
    }

    /// Logical size of the output the panel is on. Before the compositor has
    /// placed it, only a lone output is a safe guess: with several, the panel
    /// may land on any of them.
    fn output_size(&self) -> Option<(i32, i32)> {
        let output = match &self.panel_output {
            Some(o) => o.clone(),
            None => {
                let mut all = self.output_state.outputs();
                let first = all.next()?;
                if all.next().is_some() {
                    return None;
                }
                first
            }
        };
        self.output_state.info(&output)?.logical_size
    }

    /// The compositor closes the panel when its output goes away. Unless the
    /// user hid it, bring it back on whichever output is left.
    /// With several outputs the panel is fitted once the compositor says which
    /// one it is on (wl_surface.enter). A panel placed entirely off-screen
    /// never gets that, so if it hasn't arrived shortly after mapping, fit to
    /// the smallest output: a position valid there is valid on all of them.
    fn schedule_offscreen_check(&mut self) {
        let timer = Timer::from_duration(Duration::from_millis(500));
        let _ = self.loop_handle.insert_source(timer, |_, _, app: &mut App| {
            if app.layer.is_some() && app.panel_output.is_none() {
                let smallest = app
                    .output_state
                    .outputs()
                    .filter_map(|o| app.output_state.info(&o)?.logical_size)
                    .min_by_key(|&(w, h)| w as i64 * h as i64);
                if let Some((w, h)) = smallest {
                    app.fit_to(w, h);
                }
            }
            TimeoutAction::Drop
        });
    }

    fn schedule_reshow(&mut self) {
        let timer = Timer::from_duration(Duration::from_millis(300));
        let _ = self.loop_handle.insert_source(timer, |_, _, app: &mut App| {
            if app.layer.is_none() && app.config.start_visible && app.output_state.outputs().next().is_some() {
                app.show();
            }
            TimeoutAction::Drop
        });
    }

    // ------------------------------------------------------------ drawing

    fn palette(&self) -> Palette {
        let by_preference = if self.system_dark { DARK } else { LIGHT };
        match self.config.theme {
            ThemeChoice::Dark => DARK,
            ThemeChoice::Light => LIGHT,
            ThemeChoice::SystemColors => self.system_colors.unwrap_or(by_preference),
        }
    }

    fn draw(&mut self) {
        let Some(surface) = self.surface() else { return };
        if !self.configured {
            return;
        }
        let fractional = self.fractional.is_some() && self.scale120 > 0;
        let f = if fractional { self.scale120 as f32 / 120.0 } else { self.scale.max(1) as f32 };
        let (pw, ph) = self.buffer_size(f);
        if pw <= 0 || ph <= 0 {
            return;
        }
        // Draw straight into the shared buffer: no second full-size image,
        // which matters on a 4K screen at 200% (four times the pixels).
        // A pool only grows, so a resize drag leaves it larger than the frames
        // need. Keep it during the drag, then start a new one of the right size.
        let frame = frame_bytes(pw, ph);
        let resizing = matches!(self.drag, Some(Drag::Resize { .. }));
        let (mut pool, made_for) = match self.pool.take().filter(|&(_, made_for)| resizing || made_for == frame) {
            Some((pool, made_for)) => (pool, if made_for == frame { frame } else { 0 }),
            None => match SlotPool::new(frame, &self.shm) {
                Ok(pool) => (pool, frame),
                Err(err) => {
                    eprintln!("pointkeys: shm pool: {err}");
                    return;
                }
            },
        };
        let Ok((buffer, canvas)) = pool.create_buffer(pw, ph, pw * 4, wl_shm::Format::Argb8888) else {
            self.pool = Some((pool, made_for));
            return;
        };
        canvas.fill(0); // a reused slot still holds an older frame
        let Some(mut pixmap) = PixmapMut::from_bytes(canvas, pw as u32, ph as u32) else {
            self.pool = Some((pool, made_for));
            return;
        };
        self.paint(&mut pixmap, f);
        rgba_to_argb(canvas);
        self.pool = Some((pool, made_for));
        match &self.fractional {
            Some((_, viewport)) if fractional => {
                surface.set_buffer_scale(1);
                let (w, h) = self.size();
                viewport.set_destination(w as i32, h as i32);
            }
            _ => surface.set_buffer_scale(self.scale.max(1)),
        }
        surface.damage_buffer(0, 0, pw, ph);
        surface.frame(&self.qh, FrameCallbackData(surface.clone()));
        if buffer.attach_to(&surface).is_err() {
            return;
        }
        surface.commit();
        self.frame_pending = true;
        self.dirty = false;
    }

    /// Buffer size in pixels at scale `f` (buffer pixels per surface unit).
    fn buffer_size(&self, f: f32) -> (i32, i32) {
        let (w, h) = self.size();
        ((w as f32 * f).round() as i32, (h as f32 * f).round() as i32)
    }

    /// Paint the whole keyboard, at scale `f`, into a cleared `pixmap`.
    fn paint(&mut self, pixmap: &mut PixmapMut, f: f32) {
        self.layout_hits();
        let p = self.palette();
        let (pw, ph) = (pixmap.width() as i32, pixmap.height() as i32);

        let key_alpha = (self.config.key_opacity * 255.0) as u8;
        let panel_alpha = (self.config.key_opacity * self.config.panel_opacity * 255.0) as u8;
        let bg = Rgba(p.bg.0, p.bg.1, p.bg.2, panel_alpha);
        self.renderer.fill_round_rect(pixmap, 0.0, 0.0, pw as f32, ph as f32, 12.0 * f, bg);

        // Size text from a main-row key, not the shorter function row.
        let unit_h = self.hits.iter().find(|h| h.1 == Target::Key(1, 0)).map_or(40.0, |h| h.0.h);
        let font_px = (unit_h * 0.42).clamp(9.0, 30.0) * f;
        let shift = self.typing.shift_active();
        let caps = self.typing.caps();
        let altgr = self.typing.mods().is_active(layout::MOD_ALT_R);
        let layout_name = self.keymap.as_ref().map(|km| km.layout_name()).unwrap_or_default();

        for &(rect, target) in &self.hits.clone() {
            let (x, y, w, h) = (rect.x * f, rect.y * f, rect.w * f, rect.h * f);
            let hovered = self.hover == Some(target);
            let pressed = self.pressed == Some(target);
            let mut text_color = p.text;
            let mut small = false;
            let mut locked_outline = false;
            // An armed or locked modifier keeps its colour while held or
            // hovered, so a long press shows its result at once.
            let mut keep_fill = false;
            let mut logo = None;
            let (mut fill, label): (Rgba, String) = match target {
                Target::Key(r, i) => {
                    let key = self.rows[r][i];
                    if key.code == layout::MOD_SUPER_L {
                        logo = self.launcher_logo.as_ref();
                    }
                    match key.kind {
                        Kind::Resize => continue,
                        Kind::Char => {
                            let label = self.keymap.as_mut().and_then(|km| km.label(key.code, shift, caps, altgr)).unwrap_or_default();
                            (p.key, label)
                        }
                        Kind::Space => {
                            small = true;
                            text_color = p.text_dim;
                            (p.key, layout_name.clone())
                        }
                        Kind::Special(label) => {
                            let label = if label == "⌫" && !self.renderer.has_glyph('⌫') { "Bksp" } else { label };
                            small = label.chars().count() > 1;
                            (p.key_special, label.to_string())
                        }
                        Kind::Modifier(label) => {
                            small = true;
                            // The ring promises the key stays on after release.
                            locked_outline = self.typing.mods().is_locked(key.code)
                                && !self.other_fingers.iter().any(|&(_, held)| held == Some(key.code));
                            let active = self.typing.mods().is_active(key.code);
                            keep_fill = active;
                            if active {
                                text_color = p.on_accent;
                            }
                            let fill = if !active {
                                p.key_special
                            } else if layout::is_shift(key.code) {
                                p.accent
                            } else {
                                p.command
                            };
                            (fill, label.to_string())
                        }
                        Kind::Caps => {
                            small = true;
                            if caps {
                                text_color = p.on_accent;
                            }
                            (if caps { p.accent } else { p.key_special }, "Caps".to_string())
                        }
                    }
                }
                Target::Suggestion(i) => {
                    small = true;
                    (p.suggestion, self.visible_suggestion(i).cloned().unwrap_or_default())
                }
                Target::Esc => {
                    small = true;
                    (p.key_special, "Esc".to_string())
                }
                Target::Move => (p.suggestion, "@move".to_string()),
                Target::Resize => (p.suggestion, "@resize".to_string()),
                Target::Hide => {
                    text_color = p.text_dim;
                    (p.suggestion, "×".to_string())
                }
            };
            let empty_suggestion = matches!(target, Target::Suggestion(_)) && label.is_empty();
            if pressed && !keep_fill {
                fill = p.key_pressed;
            } else if hovered && !empty_suggestion && !keep_fill {
                fill = p.key_hover;
            }
            // The key fades, but its label stays solid, to be readable.
            self.renderer.replace_round_rect(pixmap, x, y, w, h, 6.0 * f, Rgba(fill.0, fill.1, fill.2, key_alpha));
            if locked_outline {
                // Locked modifier: a bright ring inside the key.
                let inset = 2.0 * f;
                self.renderer.stroke_round_rect(
                    pixmap,
                    x + inset,
                    y + inset,
                    w - 2.0 * inset,
                    h - 2.0 * inset,
                    5.0 * f,
                    2.0 * f,
                    p.on_accent,
                );
            }
            if hovered && !empty_suggestion {
                self.renderer.stroke_round_rect(pixmap, x + 0.5, y + 0.5, w - 1.0, h - 1.0, 6.0 * f, 1.0 * f, p.accent);
            }
            // AltGr can type literal arrows. Only controls get navigation icons.
            let character = matches!(target, Target::Key(r, i) if self.rows[r][i].kind == Kind::Char);
            if !character && self.draw_icon(pixmap, &label, x, y, w, h, f) {
                continue;
            }
            if let Some(logo) = logo {
                // An icon has a margin of its own inside its square. At this
                // size, Plasma's logo is about as wide as "Ctrl" beside it.
                logo.draw(pixmap, x + w / 2.0, y + h / 2.0, font_px * 1.5, text_color);
                continue;
            }
            if !label.is_empty() {
                let px = if small { font_px * 0.72 } else { font_px };
                self.renderer.text_centered(pixmap, &label, x + w / 2.0, y + h / 2.0, w - 6.0 * f, px, text_color);
            }
        }
    }

    /// Vector icons for labels the UI font may not have. True if drawn.
    #[allow(clippy::too_many_arguments)]
    fn draw_icon(&self, pixmap: &mut PixmapMut, label: &str, x: f32, y: f32, w: f32, h: f32, f: f32) -> bool {
        let (cx, cy) = (x + w / 2.0, y + h / 2.0);
        let r = (w.min(h) * 0.18).max(4.0 * f);
        let p = self.palette();
        let color = p.text;
        let dim = p.text_dim;
        match label {
            "↑" => self.renderer.fill_polygon(pixmap, &[(cx, cy - r), (cx + r, cy + r * 0.6), (cx - r, cy + r * 0.6)], color),
            "↓" => self.renderer.fill_polygon(pixmap, &[(cx, cy + r), (cx + r, cy - r * 0.6), (cx - r, cy - r * 0.6)], color),
            "←" => self.renderer.fill_polygon(pixmap, &[(cx - r, cy), (cx + r * 0.6, cy - r), (cx + r * 0.6, cy + r)], color),
            "→" => self.renderer.fill_polygon(pixmap, &[(cx + r, cy), (cx - r * 0.6, cy - r), (cx - r * 0.6, cy + r)], color),
            "@move" => {
                // 2x3 grip dots
                for dx in [-0.45, 0.45] {
                    for dy in [-0.9, 0.0, 0.9] {
                        let (px, py) = (cx + dx * r, cy + dy * r);
                        self.renderer.fill_round_rect(pixmap, px - 1.6 * f, py - 1.6 * f, 3.2 * f, 3.2 * f, 1.6 * f, dim);
                    }
                }
            }
            "@resize" => {
                // Two-headed diagonal arrow (top-left to bottom-right), matching
                // the resize cursor and the corner the grip moves.
                let s = std::f32::consts::FRAC_1_SQRT_2;
                let (head_len, head_half) = (r * 0.75, r * 0.45);
                for sign in [-1.0f32, 1.0] {
                    let (dx, dy) = (sign * s, sign * s); // direction toward this tip
                    let tip = (cx + sign * r, cy + sign * r);
                    let base = (tip.0 - dx * head_len, tip.1 - dy * head_len);
                    let (px, py) = (-dy, dx); // perpendicular
                    self.renderer.fill_polygon(
                        pixmap,
                        &[tip, (base.0 + px * head_half, base.1 + py * head_half), (base.0 - px * head_half, base.1 - py * head_half)],
                        dim,
                    );
                }
                let inset = head_len * s * 0.9;
                self.renderer.line(pixmap, (cx - r + inset, cy - r + inset), (cx + r - inset, cy + r - inset), 1.6 * f, dim);
            }
            _ => return false,
        }
        true
    }

    // ------------------------------------------------------------ pointer

    fn on_press(&mut self, button: u32) {
        // A middle-drag anywhere, or a left-drag on empty space (the border
        // and the gaps between keys), moves the keyboard like the grip does.
        if button == BTN_MIDDLE {
            if !self.locked() {
                self.start_move();
            }
            return;
        }
        let Some(target) = self.hit(self.pointer_pos) else {
            if button == BTN_LEFT && !self.locked() {
                self.start_move();
            }
            return;
        };
        // On the lock screen KWin places the keyboard and shows or hides it:
        // the grip, the resize corner and × do nothing there.
        if self.locked() && matches!(target, Target::Move | Target::Resize | Target::Hide) {
            return;
        }
        self.pressed = Some(target);
        self.dirty = true;
        match target {
            Target::Key(r, i) => {
                let right = button == BTN_RIGHT;
                let kind = self.rows[r][i].kind;
                // A modifier acts on release (a click) or once held (a long
                // press). A right click is a long press without the wait.
                if matches!(kind, Kind::Modifier(_)) {
                    if right {
                        self.typing.long_press(self.rows[r][i].code);
                    } else {
                        self.start_hold(r, i);
                    }
                    return;
                }
                // Right-click means Shift on a character.
                if right && kind != Kind::Char {
                    return;
                }
                // Check before perform_key consumes one-shot modifiers.
                // A held Ctrl+C must not turn into a stream of plain c's.
                let repeat = !right && !self.typing.mods().has_one_shot() && matches!(kind, Kind::Char | Kind::Space | Kind::Special(_));
                self.perform_key(r, i, right);
                if repeat {
                    self.start_repeat(r, i);
                }
            }
            Target::Suggestion(i) if button == BTN_LEFT => self.accept_suggestion(i),
            Target::Esc if button == BTN_LEFT => {
                let out = self.typing.key(layout::ESC, false, self.keymap.as_mut());
                self.send(out);
            }
            Target::Move if button == BTN_LEFT => self.start_move(),
            Target::Resize => {
                // Free resize with a right-drag. On-screen modifiers are for typing
                // and don't change what the grip does.
                self.drag = Some(Drag::Resize {
                    start_local: self.pointer_pos,
                    start_size: (self.config.width, self.config.height),
                    free: button == BTN_RIGHT,
                });
            }
            Target::Hide if button == BTN_LEFT => {
                self.pressed = None;
                self.hide();
            }
            _ => {}
        }
    }

    fn start_move(&mut self) {
        self.stop_repeat();
        // A finger sends no relative motion, even if the mouse moved a moment ago.
        self.drag = Some(if self.finger.is_none() && self.pointer_is_mouse() {
            Drag::Move { offset: (0.0, 0.0), start_margin: (self.config.x, self.config.y) }
        } else {
            Drag::MoveAbsolute { grab: self.pointer_pos }
        });
    }

    fn on_release(&mut self) {
        // An actual release or handoff commits this finger's action.
        self.touch_cycle = None;
        // A modifier let go before its long press fired: a click.
        if let Some((token, r, i)) = self.hold.take() {
            self.loop_handle.remove(token);
            self.perform_key(r, i, false);
        }
        self.stop_repeat();
        if self.drag.take().is_some() {
            self.config_dirty = true;
        }
        self.pressed = None;
        self.dirty = true;
    }

    /// The mouse went away mid-press (unplugged, or a suspend): no release
    /// will come, so stop Backspace repeating and drop a pending long press
    /// without the click a release would make. A finger's press is left alone.
    fn pointer_cancel(&mut self) {
        if self.finger.is_some() {
            return;
        }
        if let Some((token, ..)) = self.hold.take() {
            self.loop_handle.remove(token);
        }
        self.stop_repeat();
        if self.drag.take().is_some() {
            self.config_dirty = true;
        }
        self.pressed = None;
        self.hover = None;
        self.dirty = true;
    }

    /// Another finger landed on a key: typing with two thumbs, the next one
    /// often lands before the last one lifts. End the last press as if it had
    /// lifted. But a modifier stays on until its finger really lifts, as on
    /// other keyboards.
    fn next_finger(&mut self) {
        let Some(finger) = self.finger.take() else { return };
        let mut held = None;
        if let Some(Target::Key(r, i)) = self.pressed
            && let Key { code, kind: Kind::Modifier(_), .. } = self.rows[r][i]
        {
            let mods = self.typing.mods();
            // A quick chord also takes over an existing one-shot. Keep
            // deliberate locks and a long press that turned a lock off.
            let turns_on = !mods.is_locked(code) && (self.hold.is_some() || mods.is_active(code));
            self.stop_repeat();
            if turns_on {
                self.typing.hold_modifier(code);
                held = Some(code);
            }
        }
        self.other_fingers.push((finger, held));
        self.on_release();
    }

    /// End an earlier contact, or all of them on cancellation.
    fn release_other_fingers(&mut self, finger: Option<i32>) {
        self.other_fingers.retain(|&(id, code)| {
            if finger.is_some_and(|finger| finger != id) {
                return true;
            }
            if let Some(code) = code {
                self.typing.release_modifier(code);
                self.dirty = true;
                // A held Ctrl+C must not turn into a stream of plain c's.
                if let Some((token, _)) = self.repeat.take() {
                    self.loop_handle.remove(token);
                }
            }
            false
        });
    }

    /// End a finger's press without the click a release would make.
    fn touch_cancel(&mut self) {
        if let Some((code, prior)) = self.touch_cycle.take() {
            self.typing.cancel_long_press(code, prior);
            self.dirty = true;
        }
        self.release_other_fingers(None);
        if self.finger.take().is_none() {
            return;
        }
        if let Some((token, ..)) = self.hold.take() {
            self.loop_handle.remove(token);
        }
        self.stop_repeat();
        if self.drag.take().is_some() {
            self.config_dirty = true;
        }
        self.pressed = None;
        self.dirty = true;
    }

    /// Scrolling over the move grip changes the opacity: up for more, 5% for
    /// each notch of the wheel.
    fn on_scroll(&mut self, scroll: &AxisScroll) {
        if self.hover != Some(Target::Move) || self.drag.is_some() {
            return;
        }
        let notches = if scroll.value120 != 0 {
            scroll.value120 as f32 / 120.0
        } else if scroll.discrete != 0 {
            scroll.discrete as f32
        } else {
            // A touchpad. KWin sends 15 for a wheel's notch.
            scroll.absolute as f32 / 15.0
        };
        // Scrolling down is positive. With natural scrolling that is the wheel
        // turning up, but a level should follow the wheel.
        let up = if scroll.relative_direction == Some(wl_pointer::AxisRelativeDirection::Inverted) { notches } else { -notches };
        let before = self.config.key_opacity;
        self.opacity_rest = self.config.change_opacity(self.opacity_rest + up * 5.0);
        if self.config.key_opacity != before {
            self.config_dirty = true;
            self.dirty = true;
        }
    }

    fn on_motion(&mut self) {
        if let Some(&Drag::Resize { start_local, start_size, free }) = self.drag.as_ref() {
            let target = (
                start_size.0 as f32 + (self.pointer_pos.0 - start_local.0) as f32,
                start_size.1 as f32 + (self.pointer_pos.1 - start_local.1) as f32,
            );
            self.resize_to(target, free);
            return;
        }
        if let Some(&Drag::MoveAbsolute { grab }) = self.drag.as_ref() {
            // Positions are relative to where the surface was when KWin sent them,
            // so only trust them once the last margin change is confirmed.
            if !self.move_sync_pending {
                let x = self.config.x + (self.pointer_pos.0 - grab.0).round() as i32;
                let y = self.config.y + (self.pointer_pos.1 - grab.1).round() as i32;
                if self.set_position(x, y) {
                    self.conn.display().sync(&self.qh, MoveSync);
                    self.move_sync_pending = true;
                }
            }
            return;
        }
        // No hover for a finger: it's only there while pressing.
        if self.drag.is_some() || self.finger.is_some() {
            return;
        }
        let hover = self.hit(self.pointer_pos);
        if hover != self.hover {
            self.hover = hover;
            self.set_cursor(hover);
            self.dirty = true;
        }
    }

    fn on_relative_motion(&mut self, delta: (f64, f64)) {
        self.last_relative = Some(Instant::now());
        let Some(Drag::Move { offset, start_margin }) = self.drag.as_mut() else { return };
        offset.0 += delta.0;
        offset.1 += delta.1;
        let x = start_margin.0 + offset.0.round() as i32;
        let y = start_margin.1 + offset.1.round() as i32;
        self.set_position(x, y);
    }

    /// A recent relative motion means the pointer is a mouse.
    fn pointer_is_mouse(&self) -> bool {
        self.last_relative.is_some_and(|t| t.elapsed() < Duration::from_millis(500))
    }

    /// During a resize drag: ask for the size that puts the bottom-right
    /// corner at `target` (width, height), kept on the output.
    fn resize_to(&mut self, target: (f32, f32), free: bool) {
        let (ow, oh) = self.output_size().unwrap_or((MAX_SIDE as i32, MAX_SIDE as i32));
        let room = |output: i32, at: i32| (output - at).min(MAX_SIDE as i32) as f32;
        let max = (room(ow, self.config.x), room(oh, self.config.y));
        let min = (MIN_W as f32, MIN_H as f32);
        let (w, h) = layout::resize(target, free, self.config.function_row, min, max);
        if (w, h) != (self.config.width, self.config.height)
            && let Some(layer) = &self.layer
        {
            layer.set_size(w, h);
            layer.commit();
        }
    }

    // Moving the surface changes where a stationary mouse is on it. This
    // happens both when fitting a smaller screen and when dragging, e.g.
    // with a finger. The next button event brings no coordinates.
    fn record_position(&mut self, x: i32, y: i32) {
        self.mouse_pos.0 -= f64::from(x) - f64::from(self.config.x);
        self.mouse_pos.1 -= f64::from(y) - f64::from(self.config.y);
        self.hover = None;
        (self.config.x, self.config.y) = (x, y);
    }

    /// Moves the panel (clamped to the output); returns whether it moved.
    fn set_position(&mut self, mut x: i32, mut y: i32) -> bool {
        if let Some((ow, oh)) = self.output_size() {
            x = x.clamp(0, (ow - self.config.width as i32).max(0));
            y = y.clamp(0, (oh - self.config.height as i32).max(0));
        }
        if (x, y) == (self.config.x, self.config.y) {
            return false;
        }
        self.record_position(x, y);
        if let Some(layer) = &self.layer {
            layer.set_margin(y, 0, 0, x);
            layer.commit();
        }
        true
    }
}

// ---------------------------------------------------------------- Wayland handlers

impl CompositorHandler for App {
    fn scale_factor_changed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_surface::WlSurface, factor: i32) {
        if factor != self.scale {
            self.scale = factor;
            self.pool = None;
            self.dirty = true;
        }
    }
    fn transform_changed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_surface::WlSurface, _: wl_output::Transform) {}
    fn frame(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_surface::WlSurface, _: u32) {
        self.frame_pending = false;
    }
    fn surface_enter(&mut self, _: &Connection, _: &QueueHandle<Self>, surface: &wl_surface::WlSurface, output: &wl_output::WlOutput) {
        if self.surface().is_some_and(|s| s == *surface) {
            self.panel_output = Some(output.clone());
            self.fit_to_output();
        }
    }
    fn surface_leave(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_surface::WlSurface, output: &wl_output::WlOutput) {
        if self.panel_output.as_ref() == Some(output) {
            self.panel_output = None;
        }
    }
}

impl OutputHandler for App {
    fn output_state(&mut self) -> &mut OutputState {
        &mut self.output_state
    }
    fn new_output(&mut self, _: &Connection, _: &QueueHandle<Self>, output: wl_output::WlOutput) {
        if self.locked() && self.lock_panel.is_none() {
            self.create_lock_panel(output);
            return;
        }
        self.fit_to_output();
    }
    fn update_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {
        self.fit_to_output();
    }
    fn output_destroyed(&mut self, _: &Connection, _: &QueueHandle<Self>, output: wl_output::WlOutput) {
        if self.panel_output.as_ref() == Some(&output) {
            self.panel_output = None;
        }
        // The lock-screen panel's output went away (a dock unplugged while
        // locked): make it again on an output that's left.
        if self.locked() && self.lock_output.as_ref() == Some(&output) {
            self.drop_lock_panel();
            if let Some(other) = self.output_state.outputs().find(|o| *o != output) {
                self.create_lock_panel(other);
            }
        }
    }
}

impl LayerShellHandler for App {
    fn closed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &LayerSurface) {
        self.touch_cancel();
        self.drop_fractional();
        self.layer = None;
        self.panel_output = None;
        self.drag = None;
        self.pressed = None;
        self.hover = None;
        self.stop_repeat();
        self.pool = None;
        self.configured = false;
        self.frame_pending = false;
        self.update_tray();
        self.schedule_reshow();
    }

    fn configure(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &LayerSurface, configure: LayerSurfaceConfigure, _: u32) {
        if configure.new_size.0 > 0 {
            self.config.width = configure.new_size.0;
        }
        if configure.new_size.1 > 0 {
            self.config.height = configure.new_size.1;
        }
        if !self.configured {
            self.schedule_offscreen_check();
        }
        self.configured = true;
        self.frame_pending = false;
        self.dirty = true;
    }
}

impl SeatHandler for App {
    fn seat_state(&mut self) -> &mut SeatState {
        &mut self.seat_state
    }
    fn new_seat(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_seat::WlSeat) {}
    fn new_capability(&mut self, _: &Connection, qh: &QueueHandle<Self>, seat: wl_seat::WlSeat, capability: Capability) {
        if capability == Capability::Keyboard && self.keyboard.is_none() {
            // Only used to receive the system keymap; this surface never takes focus.
            self.keyboard = self.seat_state.get_keyboard(qh, &seat, None).ok();
        }
        if capability == Capability::Pointer
            && self.pointer.is_none()
            && let Ok(pointer) = self.seat_state.get_pointer(qh, &seat)
        {
            self.cursor_device = self.cursor_shapes.as_ref().map(|m| m.get_shape_device(&pointer, qh));
            self.relative_pointer = self.relative_state.get_relative_pointer(&pointer, qh).ok();
            self.pointer = Some(pointer);
        }
        if capability == Capability::Touch && self.touch.is_none() {
            self.touch = self.seat_state.get_touch(qh, &seat).ok();
        }
    }
    fn remove_capability(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_seat::WlSeat, capability: Capability) {
        if capability == Capability::Keyboard
            && let Some(kb) = self.keyboard.take()
        {
            kb.release();
        }
        if capability == Capability::Pointer {
            if let Some(pointer) = self.pointer.take() {
                pointer.release();
            }
            // Dropping a proxy doesn't destroy it: without these, KWin keeps
            // sending to the old objects, and after a suspend or VT switch
            // every relative motion arrives once more (the panel outruns the
            // cursor when dragged).
            if let Some(device) = self.cursor_device.take() {
                device.destroy();
            }
            if let Some(relative) = self.relative_pointer.take() {
                relative.destroy();
            }
            self.pointer_cancel();
        }
        if capability == Capability::Touch {
            if let Some(touch) = self.touch.take() {
                touch.release();
            }
            self.touch_cancel();
        }
    }
    fn remove_seat(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_seat::WlSeat) {}
}

impl KeyboardHandler for App {
    fn enter(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_keyboard::WlKeyboard,
        _: &wl_surface::WlSurface,
        _: u32,
        _: &[u32],
        _: &[Keysym],
    ) {
    }
    fn leave(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_keyboard::WlKeyboard, _: &wl_surface::WlSurface, _: u32) {}
    fn press_key(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_keyboard::WlKeyboard, _: u32, _: KeyEvent) {}
    fn repeat_key(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_keyboard::WlKeyboard, _: u32, _: KeyEvent) {}
    fn release_key(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_keyboard::WlKeyboard, _: u32, _: KeyEvent) {}
    fn update_modifiers(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_keyboard::WlKeyboard,
        _: u32,
        _: Modifiers,
        _: RawModifiers,
        _: u32,
    ) {
    }
    fn update_keymap(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_keyboard::WlKeyboard, keymap: Keymap<'_>) {
        match SystemKeymap::from_string(keymap.as_string(), layout::common_codes()) {
            Some(mut km) => {
                km.set_group(self.group);
                self.keymap = Some(km);
                self.refresh_rows();
            }
            None => eprintln!("pointkeys: could not parse the system keymap"),
        }
        self.dirty = true;
    }
}

impl PointerHandler for App {
    fn pointer_frame(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_pointer::WlPointer, events: &[PointerEvent]) {
        let Some(surface) = self.surface() else { return };
        for event in events {
            if event.surface != surface {
                continue;
            }
            // Only these two bring a position. With the others the toolkit
            // repeats the last one, which may be from before we moved.
            if matches!(event.kind, PointerEventKind::Enter { .. } | PointerEventKind::Motion { .. }) {
                self.mouse_pos = event.position;
            }
            self.pointer_pos = self.mouse_pos;
            match event.kind {
                PointerEventKind::Enter { serial } => {
                    self.pointer_serial = serial;
                    self.on_motion();
                    self.set_cursor(self.hover);
                }
                PointerEventKind::Leave { .. } => {
                    // Firefox can report exactly the same line and cursor for
                    // a click outside the panel as for our last correction.
                    // End only that correction's chain on the way out. Do not
                    // wait for a text report: it may be missing or identical.
                    if self.drag.is_none() && self.finger.is_none() && self.sink.in_field() && self.typing.after_correction() {
                        self.reset_field();
                    }
                    if self.drag.is_none() {
                        self.hover = None;
                        self.dirty = true;
                    }
                }
                PointerEventKind::Motion { .. } => self.on_motion(),
                PointerEventKind::Press { button, .. } => {
                    self.above_menu_again();
                    self.on_press(button);
                }
                PointerEventKind::Release { .. } => self.on_release(),
                PointerEventKind::Axis { vertical, .. } => self.on_scroll(&vertical),
            }
        }
    }
}

/// A finger works like the left mouse button: a tap is a click, a long press
/// is a long press, and dragging the grip or empty space moves the keyboard.
impl TouchHandler for App {
    fn down(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_touch::WlTouch,
        _: u32,
        _: u32,
        surface: wl_surface::WlSurface,
        id: i32,
        position: (f64, f64),
    ) {
        let ours = self.surface().is_some_and(|s| s == surface);
        if !ours || self.drag.is_some() || (self.finger.is_none() && self.pressed.is_some()) {
            return;
        }
        if self.finger.is_some() || !self.other_fingers.is_empty() {
            // Only on what types: a thumb that slips onto a gap, the grip or ×
            // must not move or hide the keyboard.
            if !matches!(self.hit(position), Some(Target::Key(..) | Target::Suggestion(_) | Target::Esc)) {
                return;
            }
            self.next_finger();
        }
        self.finger = Some(id);
        self.above_menu_again();
        self.hover = None;
        self.pointer_pos = position;
        self.on_press(BTN_LEFT);
    }

    fn up(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_touch::WlTouch, _: u32, _: u32, id: i32) {
        if self.finger == Some(id) {
            self.on_release();
            self.finger = None;
        }
        self.release_other_fingers(Some(id));
    }

    fn motion(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_touch::WlTouch, _: u32, id: i32, position: (f64, f64)) {
        if self.finger == Some(id) {
            self.pointer_pos = position;
            self.on_motion();
        }
    }

    fn shape(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_touch::WlTouch, _: i32, _: f64, _: f64) {}

    fn orientation(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_touch::WlTouch, _: i32, _: f64) {}

    /// KWin took the touch (a gesture, say): end the press without typing.
    fn cancel(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_touch::WlTouch) {
        self.touch_cancel();
    }
}

impl RelativePointerHandler for App {
    fn relative_pointer_motion(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &ZwpRelativePointerV1,
        _: &wl_pointer::WlPointer,
        event: RelativeMotionEvent,
    ) {
        self.on_relative_motion(event.delta);
    }
}

impl ShmHandler for App {
    fn shm_state(&mut self) -> &mut Shm {
        &mut self.shm
    }
}

impl ProvidesRegistryState for App {
    fn registry(&mut self) -> &mut RegistryState {
        &mut self.registry_state
    }
    registry_handlers![OutputState, SeatState];
}

delegate_registry!(App);
smithay_client_toolkit::delegate_dispatch2!(App);
