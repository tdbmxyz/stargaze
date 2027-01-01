//! The launcher: host list, host editor, settings, and the connecting
//! overlay, run in a loop from `main` between sessions.
//!
//! Split in two layers: a pure [`Model`] that consumes [`NavEvent`]s
//! and emits [`Effect`]s (unit-testable, no SDL), and [`run_launcher`]
//! which owns the SDL window/canvas/event pump, draws the model every
//! frame, and executes effects (saving the config, spawning the async
//! connect, returning to `main`).

use std::path::Path;
use std::time::Duration;

use anyhow::anyhow;
use sdl2::rect::Rect;
use stargaze_core::config::{self, ClientConfig, Codec, HostEntry, Resolution};
use stargaze_core::status::ServerStatus;
use tracing::{info, warn};

use super::InputMapper;
use super::controllers::{ControllerPage, InputTest};
use super::font::TextRenderer;
use super::status::{HostStatus, HostStatuses};
use super::widgets::{self, FocusList, NavEvent, Ui, palette};
use crate::transport::{self, ConnectedSession};

/// Extra rows below the hosts on the main screen.
const HOST_LIST_EXTRA: usize = 3; // Add host, Settings, Quit

/// Fields on the host-edit screen.
const EDIT_FIELDS: usize = 9; // name, address, port, resolution, fps, bitrate, codec, save, cancel

/// Rows on the settings screen.
const SETTINGS_ROWS: usize = 7; // 5 toggles, controllers, back

/// Row geometry shared by all screens.
const ROW_TOP: i32 = 150;
const ROW_HEIGHT: u32 = 56;
const ROW_GAP: u32 = 10;
const ROW_MARGIN: i32 = 80;

/// What `main` should do when the launcher returns.
pub enum LauncherOutcome {
    /// Start a session on this established connection; `cfg` is the
    /// snapshot (toggles + quality) the session must run with.
    Connect {
        /// Config snapshot for the session (host quality merged in).
        cfg: Box<ClientConfig>,
        /// The established connection.
        conn: Box<ConnectedSession>,
    },
    /// Exit the client.
    Quit,
}

/// The launcher screen being shown.
enum Screen {
    /// Main screen: saved hosts + add/settings/quit rows.
    HostList {
        focus: FocusList,
    },
    /// Add or edit a host.
    HostEdit {
        /// `None` = adding a new host.
        index: Option<usize>,
        draft: HostEntry,
        /// Port edited as text (digits only).
        port_text: String,
        /// Resolution edited as free-form text ("`WIDTHxHEIGHT`").
        resolution_text: String,
        /// Framerate edited as free-form text (digits only).
        fps_text: String,
        /// Bitrate in Mbps edited as free-form text (digits only, 0 = server default).
        bitrate_text: String,
        focus: FocusList,
        /// A text field is in editing mode.
        editing: bool,
    },
    /// Global toggles.
    Settings {
        focus: FocusList,
    },
    Controllers(ControllerPage),
}

/// Side effects the SDL loop executes for the model.
#[derive(Debug, PartialEq, Eq)]
enum Effect {
    None,
    /// Persist the config to disk.
    Save,
    /// Open a connection to `hosts[index]`.
    Connect(usize),
    /// Exit the launcher (and the client).
    Quit,
    /// A text field entered/left editing mode (drives SDL text input).
    EditingChanged(bool),
}

/// Pure launcher state: the config being edited plus the screen stack.
struct Model {
    cfg: ClientConfig,
    screen: Screen,
    error: Option<String>,
}

impl Model {
    fn new(mut cfg: ClientConfig, error: Option<String>) -> Self {
        // Migrate a legacy server_address-only config into the host
        // list; persisted on the first save.
        cfg.hosts = config::effective_hosts(&cfg);
        let count = cfg.hosts.len() + HOST_LIST_EXTRA;
        Self {
            cfg,
            screen: Screen::HostList {
                focus: FocusList::new(count),
            },
            error,
        }
    }

    fn host_list_rects(&self) -> Vec<Rect> {
        widgets::layout_rows(
            self.cfg.hosts.len() + HOST_LIST_EXTRA,
            ROW_TOP,
            ROW_HEIGHT,
            ROW_GAP,
            ROW_MARGIN,
        )
    }

    fn screen_rects(&self) -> Vec<Rect> {
        let count = match &self.screen {
            Screen::HostList { .. } => self.cfg.hosts.len() + HOST_LIST_EXTRA,
            Screen::HostEdit { .. } => EDIT_FIELDS,
            Screen::Settings { .. } => SETTINGS_ROWS,
            Screen::Controllers(page) => page.focus.count,
        };
        widgets::layout_rows(count, ROW_TOP, ROW_HEIGHT, ROW_GAP, ROW_MARGIN)
    }

    /// Feeds one navigation event through the state machine.
    fn update(&mut self, event: &NavEvent) -> Effect {
        // Any interaction dismisses a stale error banner.
        if !matches!(event, NavEvent::PointerMove(..)) {
            self.error = None;
        }
        match &mut self.screen {
            Screen::HostList { .. } => self.update_host_list(event),
            Screen::HostEdit { .. } => self.update_host_edit(event),
            Screen::Settings { .. } => self.update_settings(event),
            Screen::Controllers(page) => {
                let rects = widgets::layout_rows(
                    page.focus.count,
                    ROW_TOP,
                    ROW_HEIGHT,
                    ROW_GAP,
                    ROW_MARGIN,
                );
                if page.update(event, &rects, &mut self.cfg) {
                    return Effect::Save;
                }
                if page.close {
                    self.screen = Screen::Settings {
                        focus: FocusList {
                            count: SETTINGS_ROWS,
                            focus: 5,
                        },
                    };
                }
                Effect::None
            }
        }
    }

    fn update_host_list(&mut self, event: &NavEvent) -> Effect {
        let hosts = self.cfg.hosts.len();
        let rects = self.host_list_rects();
        let Screen::HostList { focus } = &mut self.screen else {
            unreachable!()
        };
        let row_add = hosts;
        let row_settings = hosts + 1;
        let row_quit = hosts + 2;
        match event {
            NavEvent::Up => focus.up(),
            NavEvent::Down => focus.down(),
            NavEvent::PointerMove(x, y) => {
                focus.focus_at(&rects, *x, *y);
            }
            NavEvent::PointerClick(x, y) => {
                if focus.focus_at(&rects, *x, *y).is_some() {
                    return self.update_host_list(&NavEvent::Activate);
                }
            }
            NavEvent::Activate => {
                let row = focus.focus;
                if row < hosts {
                    return Effect::Connect(row);
                } else if row == row_add {
                    self.screen = new_host_edit(None, HostEntry::default());
                } else if row == row_settings {
                    self.screen = Screen::Settings {
                        focus: FocusList::new(SETTINGS_ROWS),
                    };
                } else if row == row_quit {
                    return Effect::Quit;
                }
            }
            NavEvent::ConnectShortcut => {
                let row = focus.focus;
                if row < hosts {
                    return Effect::Connect(row);
                } else if hosts > 0 {
                    return Effect::Connect(0);
                }
            }
            NavEvent::Edit => {
                let row = focus.focus;
                if row < hosts {
                    self.screen = new_host_edit(Some(row), self.cfg.hosts[row].clone());
                }
            }
            NavEvent::Delete => {
                let row = focus.focus;
                if row < hosts {
                    self.cfg.hosts.remove(row);
                    focus.resize(self.cfg.hosts.len() + HOST_LIST_EXTRA);
                    return Effect::Save;
                }
            }
            NavEvent::Back => return Effect::Quit,
            _ => {}
        }
        Effect::None
    }

    #[expect(
        clippy::too_many_lines,
        reason = "Keep navigation and validation for the host form together"
    )]
    fn update_host_edit(&mut self, event: &NavEvent) -> Effect {
        const FIELD_NAME: usize = 0;
        const FIELD_ADDRESS: usize = 1;
        const FIELD_PORT: usize = 2;
        const FIELD_RESOLUTION: usize = 3;
        const FIELD_FPS: usize = 4;
        const FIELD_BITRATE: usize = 5;
        const FIELD_CODEC: usize = 6;
        const FIELD_SAVE: usize = 7;
        const FIELD_CANCEL: usize = 8;

        let rects = self.screen_rects();
        let hosts = self.cfg.hosts.len();
        let Screen::HostEdit {
            index,
            draft,
            port_text,
            resolution_text,
            fps_text,
            bitrate_text,
            focus,
            editing,
        } = &mut self.screen
        else {
            unreachable!()
        };
        if *editing {
            // A text field owns the input until Activate/Back.
            match event {
                NavEvent::Text(s) => {
                    let target = match focus.focus {
                        FIELD_NAME => &mut draft.name,
                        FIELD_ADDRESS => &mut draft.address,
                        FIELD_PORT => port_text,
                        FIELD_RESOLUTION => resolution_text,
                        FIELD_FPS => fps_text,
                        FIELD_BITRATE => bitrate_text,
                        _ => unreachable!("editing a non-text field"),
                    };
                    for ch in s.chars() {
                        let ch = if ch == 'X' { 'x' } else { ch };
                        let ok = match focus.focus {
                            FIELD_PORT => ch.is_ascii_digit() && target.len() < 5,
                            FIELD_FPS | FIELD_BITRATE => ch.is_ascii_digit() && target.len() < 4,
                            FIELD_RESOLUTION => {
                                (ch.is_ascii_digit() || ch == 'x') && target.len() < 10
                            }
                            // Addresses/names: printable ASCII is plenty.
                            _ => !ch.is_control() && target.len() < 64,
                        };
                        if ok {
                            target.push(ch);
                        }
                    }
                }
                NavEvent::Backspace => {
                    let target = match focus.focus {
                        FIELD_NAME => &mut draft.name,
                        FIELD_ADDRESS => &mut draft.address,
                        FIELD_PORT => port_text,
                        FIELD_RESOLUTION => resolution_text,
                        FIELD_FPS => fps_text,
                        FIELD_BITRATE => bitrate_text,
                        _ => unreachable!("editing a non-text field"),
                    };
                    target.pop();
                }
                NavEvent::Activate | NavEvent::Back | NavEvent::Up | NavEvent::Down => {
                    *editing = false;
                    match event {
                        NavEvent::Up => focus.up(),
                        NavEvent::Down => focus.down(),
                        _ => {}
                    }
                    return Effect::EditingChanged(false);
                }
                _ => {}
            }
            return Effect::None;
        }

        match event {
            NavEvent::Up => focus.up(),
            NavEvent::Down => focus.down(),
            NavEvent::PointerMove(x, y) => {
                focus.focus_at(&rects, *x, *y);
            }
            NavEvent::PointerClick(x, y) => {
                if focus.focus_at(&rects, *x, *y).is_some() {
                    return self.update_host_edit(&NavEvent::Activate);
                }
            }
            NavEvent::Left | NavEvent::Right => {
                let forward = matches!(event, NavEvent::Right);
                if focus.focus == FIELD_CODEC {
                    cycle_codec(&mut draft.codec, forward);
                }
            }
            NavEvent::Activate => match focus.focus {
                FIELD_NAME | FIELD_ADDRESS | FIELD_PORT | FIELD_RESOLUTION | FIELD_FPS
                | FIELD_BITRATE => {
                    *editing = true;
                    return Effect::EditingChanged(true);
                }
                FIELD_CODEC => cycle_codec(&mut draft.codec, true),
                FIELD_SAVE => {
                    if draft.address.is_empty() {
                        self.error = Some("Host address must not be empty".to_string());
                        return Effect::None;
                    }
                    let Ok(port) = port_text.parse::<u16>() else {
                        self.error = Some(format!("Invalid port: {port_text}"));
                        return Effect::None;
                    };
                    let Ok(resolution) = resolution_text.parse::<Resolution>() else {
                        self.error = Some(format!(
                            "Invalid resolution: {resolution_text} (expected WIDTHxHEIGHT, \
                             e.g. 1920x1080)"
                        ));
                        return Effect::None;
                    };
                    if resolution.width < 16
                        || resolution.height < 16
                        || resolution.width > 16384
                        || resolution.height > 16384
                    {
                        self.error = Some(format!("Resolution out of range: {resolution}"));
                        return Effect::None;
                    }
                    let fps = match fps_text.parse::<u32>() {
                        Ok(fps) if (1..=1000).contains(&fps) => fps,
                        _ => {
                            self.error = Some(format!("Invalid framerate: {fps_text}"));
                            return Effect::None;
                        }
                    };
                    // Empty = 0 = server default.
                    let bitrate = match bitrate_text.parse::<u32>() {
                        _ if bitrate_text.is_empty() => 0,
                        Ok(mbps) if mbps <= 500 => mbps,
                        _ => {
                            self.error = Some(format!(
                                "Invalid bitrate: {bitrate_text} (Mbps, 0 = server default)"
                            ));
                            return Effect::None;
                        }
                    };
                    draft.port = port;
                    draft.resolution = resolution;
                    draft.framerate = fps;
                    draft.bitrate = bitrate;
                    let committed = draft.clone();
                    let index = *index;
                    match index {
                        Some(i) => self.cfg.hosts[i] = committed,
                        None => self.cfg.hosts.push(committed),
                    }
                    self.show_host_list(index.unwrap_or(hosts));
                    return Effect::Save;
                }
                FIELD_CANCEL => {
                    let row = index.unwrap_or(hosts);
                    self.show_host_list(row);
                }
                _ => {}
            },
            NavEvent::Back => {
                let row = index.unwrap_or(hosts);
                self.show_host_list(row);
            }
            _ => {}
        }
        Effect::None
    }

    fn update_settings(&mut self, event: &NavEvent) -> Effect {
        let rects = self.screen_rects();
        let Screen::Settings { focus } = &mut self.screen else {
            unreachable!()
        };
        match event {
            NavEvent::Up => focus.up(),
            NavEvent::Down => focus.down(),
            NavEvent::PointerMove(x, y) => {
                focus.focus_at(&rects, *x, *y);
            }
            NavEvent::PointerClick(x, y) => {
                if focus.focus_at(&rects, *x, *y).is_some() {
                    return self.update_settings(&NavEvent::Activate);
                }
            }
            NavEvent::Activate | NavEvent::Left | NavEvent::Right => {
                let toggled = match focus.focus {
                    0 => {
                        self.cfg.fullscreen = !self.cfg.fullscreen;
                        true
                    }
                    1 => {
                        self.cfg.gamepad_passthrough = !self.cfg.gamepad_passthrough;
                        true
                    }
                    2 => {
                        self.cfg.usb_forward = !self.cfg.usb_forward;
                        true
                    }
                    3 => {
                        self.cfg.mic_forward.enabled = !self.cfg.mic_forward.enabled;
                        true
                    }
                    4 => {
                        self.cfg.forward_builtin_controller = !self.cfg.forward_builtin_controller;
                        true
                    }
                    _ => false,
                };
                if toggled {
                    return Effect::Save;
                }
                if matches!(event, NavEvent::Activate) {
                    if focus.focus == 5 {
                        self.screen = Screen::Controllers(ControllerPage::default());
                    } else {
                        self.show_host_list(0);
                    }
                }
            }
            NavEvent::Back => self.show_host_list(0),
            _ => {}
        }
        Effect::None
    }

    fn show_host_list(&mut self, focus_row: usize) {
        let mut focus = FocusList::new(self.cfg.hosts.len() + HOST_LIST_EXTRA);
        focus.focus = focus_row.min(focus.count.saturating_sub(1));
        self.screen = Screen::HostList { focus };
    }
}

fn new_host_edit(index: Option<usize>, draft: HostEntry) -> Screen {
    let port_text = draft.port.to_string();
    let resolution_text = draft.resolution.to_string();
    let fps_text = draft.framerate.to_string();
    let bitrate_text = draft.bitrate.to_string();
    Screen::HostEdit {
        index,
        draft,
        port_text,
        resolution_text,
        fps_text,
        bitrate_text,
        focus: FocusList::new(EDIT_FIELDS),
        editing: false,
    }
}

fn cycle_codec(codec: &mut Codec, forward: bool) {
    let _ = forward; // two entries: either direction flips
    *codec = match codec {
        Codec::H265 => Codec::Av1,
        Codec::Av1 => Codec::H265,
    };
}

// --- Drawing ---

fn draw(
    model: &Model,
    statuses: &HostStatuses,
    connecting: Option<&str>,
    pads: &[sdl2::controller::GameController],
    test: &InputTest,
    ui: &mut Ui,
) {
    ui.canvas.set_draw_color(palette::BACKGROUND);
    ui.canvas.clear();

    ui.text("Stargaze", ROW_MARGIN, 48, 40, palette::TEXT);

    match &model.screen {
        Screen::HostList { focus } => draw_host_list(model, statuses, focus, ui),
        Screen::HostEdit {
            index,
            draft,
            port_text,
            resolution_text,
            fps_text,
            bitrate_text,
            focus,
            editing,
        } => {
            let texts = EditTexts {
                port: port_text,
                resolution: resolution_text,
                fps: fps_text,
                bitrate: bitrate_text,
            };
            draw_host_edit(*index, draft, &texts, focus, *editing, ui);
        }
        Screen::Settings { focus } => draw_settings(model, focus, ui),
        Screen::Controllers(page) => page.draw(&model.cfg, &model.screen_rects(), pads, test, ui),
    }

    if let Some(host) = connecting {
        ui.banner(
            &format!("Connecting to {host}…  (B / Esc to cancel)"),
            palette::WIDGET_FOCUS,
            palette::TEXT,
        );
    } else if let Some(error) = &model.error {
        ui.error_banner(error);
    }

    ui.canvas.present();
}

fn draw_host_list(model: &Model, statuses: &HostStatuses, focus: &FocusList, ui: &mut Ui) {
    let rects = model.host_list_rects();
    let hosts = &model.cfg.hosts;
    ui.text("Hosts", ROW_MARGIN, ROW_TOP - 40, 18, palette::TEXT_DIM);
    for (i, host) in hosts.iter().enumerate() {
        let rect = rects[i];
        let focused = focus.focus == i;
        ui.widget_box(rect, focused);
        let y = ui.centered_text_y(rect, 22);
        let status = statuses.get(host);
        let color = match status {
            HostStatus::Checking => palette::TEXT_DIM,
            HostStatus::Unreachable => sdl2::pixels::Color::RGB(215, 110, 110),
            HostStatus::Responding(ServerStatus::Starting) => {
                sdl2::pixels::Color::RGB(235, 195, 90)
            }
            HostStatus::Responding(ServerStatus::Started) => palette::ACCENT,
            HostStatus::Responding(ServerStatus::Stopping) => {
                sdl2::pixels::Color::RGB(235, 150, 90)
            }
        };
        ui.text("●", rect.x() + 14, y, 22, color);
        ui.text(
            host.display_name(),
            rect.x() + 42,
            rect.y() + 4,
            22,
            palette::TEXT,
        );
        ui.text(status.label(), rect.x() + 42, rect.y() + 32, 14, color);
        let details = format!(
            "{}:{}   {} @ {}fps {}",
            host.address, host.port, host.resolution, host.framerate, host.codec
        );
        ui.text_right(&details, rect.right() - 16, y, 18, palette::TEXT_DIM);
    }
    ui.button(rects[hosts.len()], "Add host…", focus.focus == hosts.len());
    ui.button(
        rects[hosts.len() + 1],
        "Settings",
        focus.focus == hosts.len() + 1,
    );
    ui.button(
        rects[hosts.len() + 2],
        "Quit",
        focus.focus == hosts.len() + 2,
    );
    ui.hint_bar("A/Enter connect   X/E edit   Y/Del delete   B/Esc quit");
}

/// The free-form text buffers of the host-edit screen.
struct EditTexts<'a> {
    port: &'a str,
    resolution: &'a str,
    fps: &'a str,
    bitrate: &'a str,
}

fn draw_host_edit(
    index: Option<usize>,
    draft: &HostEntry,
    texts: &EditTexts,
    focus: &FocusList,
    editing: bool,
    ui: &mut Ui,
) {
    let rects = widgets::layout_rows(EDIT_FIELDS, ROW_TOP, ROW_HEIGHT, ROW_GAP, ROW_MARGIN);
    let title = if index.is_some() {
        "Edit host"
    } else {
        "Add host"
    };
    ui.text(title, ROW_MARGIN, ROW_TOP - 40, 18, palette::TEXT_DIM);
    let f = focus.focus;
    ui.text_field(rects[0], "Name", &draft.name, f == 0, editing && f == 0);
    ui.text_field(
        rects[1],
        "Address",
        &draft.address,
        f == 1,
        editing && f == 1,
    );
    ui.text_field(rects[2], "Port", texts.port, f == 2, editing && f == 2);
    ui.text_field(
        rects[3],
        "Resolution (WIDTHxHEIGHT)",
        texts.resolution,
        f == 3,
        editing && f == 3,
    );
    ui.text_field(
        rects[4],
        "Framerate (fps)",
        texts.fps,
        f == 4,
        editing && f == 4,
    );
    ui.text_field(
        rects[5],
        "Bitrate (Mbps, 0 = server default)",
        texts.bitrate,
        f == 5,
        editing && f == 5,
    );
    ui.choice(rects[6], "Codec", &draft.codec.to_string(), f == 6);
    ui.button(rects[7], "Save", f == 7);
    ui.button(rects[8], "Cancel", f == 8);
    ui.hint_bar("A/Enter edit or apply   ◄ ► change codec   B/Esc back");
}

fn draw_settings(model: &Model, focus: &FocusList, ui: &mut Ui) {
    let rects = widgets::layout_rows(SETTINGS_ROWS, ROW_TOP, ROW_HEIGHT, ROW_GAP, ROW_MARGIN);
    ui.text("Settings", ROW_MARGIN, ROW_TOP - 40, 18, palette::TEXT_DIM);
    let cfg = &model.cfg;
    let f = focus.focus;
    ui.toggle(rects[0], "Fullscreen", cfg.fullscreen, f == 0);
    ui.toggle(
        rects[1],
        "Gamepad pass-through",
        cfg.gamepad_passthrough,
        f == 1,
    );
    ui.toggle(
        rects[2],
        "USB forward (Valve hardware)",
        cfg.usb_forward,
        f == 2,
    );
    ui.toggle(
        rects[3],
        "Microphone forward",
        cfg.mic_forward.enabled,
        f == 3,
    );
    ui.toggle(
        rects[4],
        "Handoff built-in controller (Deck; needs usbip setup)",
        cfg.forward_builtin_controller,
        f == 4,
    );
    ui.button(rects[5], "Controllers", f == 5);
    ui.button(rects[6], "Back", f == 6);
    ui.hint_bar("A/Enter toggle   B/Esc back");
}

// --- SDL loop ---

/// Builds the per-session config snapshot for a host: global toggles
/// from `cfg`, address and quality from the host entry.
fn session_config(cfg: &ClientConfig, host: &HostEntry) -> ClientConfig {
    let mut session = cfg.clone();
    session.server_address.clone_from(&host.address);
    session.port = host.port;
    session.resolution = host.resolution;
    session.framerate = host.framerate;
    session.bitrate = host.bitrate;
    session.codec = host.codec;
    session
}

/// Runs the launcher until the user connects or quits.
///
/// Owns every SDL resource it creates (window, canvas, event pump,
/// controller handles); all are dropped before this returns, because
/// the session's render loop creates its own (SDL allows only one
/// event pump).
///
/// # Errors
///
/// Returns an error if SDL setup fails; user-facing problems
/// (connection failures, bad input) stay inside the launcher as
/// banners.
#[expect(
    clippy::too_many_lines,
    reason = "SDL event handling and launcher effects share the main-thread window lifetime"
)]
pub fn run_launcher(
    sdl: &sdl2::Sdl,
    rt: &tokio::runtime::Handle,
    cfg: &mut ClientConfig,
    config_path: &Path,
    last_error: Option<String>,
) -> anyhow::Result<LauncherOutcome> {
    // In-flight connection attempt: result receiver, abort handle, the
    // session config snapshot it was started with, and a display name.
    struct Connecting {
        rx: std::sync::mpsc::Receiver<
            Result<ConnectedSession, stargaze_core::transport::TransportError>,
        >,
        task: tokio::task::JoinHandle<()>,
        session_cfg: ClientConfig,
        host_name: String,
    }

    let video = sdl.video().map_err(|e| anyhow!("SDL video: {e}"))?;
    // The driver matters for diagnosing "runs but nothing on screen":
    // gamescope only displays XWayland clients, so "wayland" here in
    // gaming mode means an invisible window.
    info!(
        driver = video.current_video_driver(),
        "Launcher video subsystem ready"
    );
    let controllers = sdl
        .game_controller()
        .map_err(|e| anyhow!("SDL game controller: {e}"))?;
    let mut event_pump = sdl
        .event_pump()
        .map_err(|e| anyhow!("SDL event pump: {e}"))?;

    let mut builder = video.window("Stargaze", widgets::UI_WIDTH, widgets::UI_HEIGHT);
    builder.position_centered();
    if cfg.fullscreen {
        builder.fullscreen_desktop();
    }
    let window = builder.build()?;
    // No SDL logical scaling: layout stays in 1280x800 logical space,
    // but drawing maps through a ViewTransform and rasterizes text at
    // the physical pixel size — GPU-upscaling a 1280x800 canvas made
    // the text visibly blurry on larger displays.
    let mut canvas = window.into_canvas().accelerated().present_vsync().build()?;
    let texture_creator = canvas.texture_creator();
    let mut text = TextRenderer::new()?;

    // Text input off until a field enters editing mode (keeps the Deck
    // OSK from popping up over the list screens).
    video.text_input().stop();

    let mut model = Model::new(cfg.clone(), last_error);
    let mut monitor = InputTest::default();
    // Owns and cancels all probe tasks on every launcher exit path.
    let mut statuses = HostStatuses::default();
    let mut mapper = InputMapper::new();
    let mut pads: Vec<sdl2::controller::GameController> = Vec::new();
    // SDL announces already-present controllers only once per subsystem
    // init, and a previous launcher pass or session has consumed those
    // events — enumerate instead. Duplicate ControllerDeviceAdded events
    // on the very first pass are deduped by instance id below.
    if let Ok(count) = controllers.num_joysticks() {
        for index in 0..count {
            if controllers.is_game_controller(index)
                && let Ok(pad) = controllers.open(index)
                && !pads.iter().any(|p| p.instance_id() == pad.instance_id())
            {
                info!("Launcher: controller connected: {}", pad.name());
                pads.push(pad);
            }
        }
    }
    let mut connecting: Option<Connecting> = None;

    loop {
        // Drawing maps logical → drawable pixels; pointer events arrive
        // in window coordinates, which can differ from the drawable on
        // hidpi, so they get their own transform.
        let (out_w, out_h) = canvas
            .output_size()
            .unwrap_or((widgets::UI_WIDTH, widgets::UI_HEIGHT));
        let view = widgets::ViewTransform::for_output(out_w, out_h);
        let (win_w, win_h) = canvas.window().size();
        let pointer_view = widgets::ViewTransform::for_output(win_w, win_h);

        let mut events: Vec<NavEvent> = Vec::new();
        for event in event_pump.poll_iter() {
            match &event {
                sdl2::event::Event::Quit { .. } => {
                    // Also covers SIGTERM (e.g. Steam's "Stop" button):
                    // SDL converts it into a Quit event.
                    info!("Launcher: quit (window close or SIGTERM)");
                    // Tear down any in-flight connection attempt so it does
                    // not outlive the launcher: the connect task and an
                    // already-arrived session each hold a live QUIC
                    // connection that would otherwise linger to the server's
                    // idle timeout.
                    if let Some(attempt) = connecting.take() {
                        attempt.task.abort();
                        if let Ok(Ok(conn)) = attempt.rx.try_recv() {
                            conn.usb_connection.close(0u32.into(), b"cancelled");
                            conn.transport.abort();
                        }
                    }
                    save(cfg, &model, config_path);
                    return Ok(LauncherOutcome::Quit);
                }
                sdl2::event::Event::ControllerDeviceAdded { which, .. } => {
                    if let Ok(pad) = controllers.open(*which)
                        && !pads.iter().any(|p| p.instance_id() == pad.instance_id())
                    {
                        info!("Launcher: controller connected: {}", pad.name());
                        pads.push(pad);
                    }
                }
                sdl2::event::Event::ControllerDeviceRemoved { which, .. } => {
                    pads.retain(|p| p.instance_id() != *which);
                }
                _ => {}
            }
            if let Some(nav) = mapper.map(&event) {
                events.push(to_logical(nav, pointer_view));
            }
        }
        if let Some(nav) = mapper.tick() {
            events.push(nav);
        }

        if let Some(attempt) = connecting.take() {
            // While connecting: only allow cancel; poll the attempt.
            let cancelled = events.iter().any(|e| matches!(e, NavEvent::Back));
            match attempt.rx.try_recv() {
                Ok(Ok(conn)) if !cancelled => {
                    save(cfg, &model, config_path);
                    return Ok(LauncherOutcome::Connect {
                        cfg: Box::new(attempt.session_cfg),
                        conn: Box::new(conn),
                    });
                }
                Ok(Ok(conn)) => {
                    // Cancelled at the same moment it succeeded: close
                    // the session outright (the receive task holds its
                    // own connection handle, so dropping isn't enough).
                    conn.usb_connection.close(0u32.into(), b"cancelled");
                    conn.transport.abort();
                }
                Ok(Err(e)) => {
                    // A cancel racing the failure should read as the
                    // cancel the user asked for, not a surprise error.
                    model.error = if cancelled {
                        Some("Connection cancelled".to_string())
                    } else {
                        Some(format!("Connection failed: {e}"))
                    };
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {
                    if cancelled {
                        attempt.task.abort();
                        model.error = Some("Connection cancelled".to_string());
                    } else {
                        connecting = Some(attempt);
                    }
                }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    model.error = Some("Connection task died".to_string());
                }
            }
        } else {
            for nav in &events {
                match model.update(nav) {
                    Effect::None => {}
                    Effect::Save => save(cfg, &model, config_path),
                    Effect::Quit => {
                        info!("Launcher: quit (user input)");
                        save(cfg, &model, config_path);
                        return Ok(LauncherOutcome::Quit);
                    }
                    Effect::EditingChanged(editing) => {
                        if editing {
                            video.text_input().start();
                        } else {
                            video.text_input().stop();
                        }
                    }
                    Effect::Connect(row) => {
                        let host = model.cfg.hosts[row].clone();
                        let session_cfg = session_config(&model.cfg, &host);
                        let request = transport::SessionRequest {
                            width: host.resolution.width,
                            height: host.resolution.height,
                            framerate: host.framerate,
                            codec: host.codec,
                            bitrate_mbps: host.bitrate,
                        };
                        let (tx, rx) = std::sync::mpsc::channel();
                        let connect_cfg = session_cfg.clone();
                        let task = rt.spawn(async move {
                            let result = transport::connect(&connect_cfg, request).await;
                            let _ = tx.send(result);
                        });
                        connecting = Some(Connecting {
                            rx,
                            task,
                            session_cfg,
                            host_name: host.display_name().to_string(),
                        });
                        // Drop the rest of this frame's events: a second
                        // Activate must not spawn a competing connect
                        // and leak the first attempt.
                        break;
                    }
                }
            }
        }

        statuses.tick(&model.cfg.hosts, rt);
        let connecting_label = connecting.as_ref().map(|c| c.host_name.clone());
        let mut ui = Ui {
            canvas: &mut canvas,
            textures: &texture_creator,
            text: &mut text,
            view,
        };
        let testing = if let Screen::Controllers(page) = &mut model.screen {
            page.refresh();
            page.testing
        } else {
            false
        };
        monitor.tick(testing, &model.cfg, rt);
        draw(
            &model,
            &statuses,
            connecting_label.as_deref(),
            &pads,
            &monitor,
            &mut ui,
        );

        // present_vsync paces us; the sleep only matters on drivers
        // that ignore vsync for occluded windows.
        std::thread::sleep(Duration::from_millis(4));
    }
}

/// Maps pointer coordinates from window space to logical UI space;
/// other events pass through untouched.
fn to_logical(nav: NavEvent, view: widgets::ViewTransform) -> NavEvent {
    match nav {
        NavEvent::PointerMove(x, y) => {
            let (lx, ly) = view.pointer_to_logical(x, y);
            NavEvent::PointerMove(lx, ly)
        }
        NavEvent::PointerClick(x, y) => {
            let (lx, ly) = view.pointer_to_logical(x, y);
            NavEvent::PointerClick(lx, ly)
        }
        other => other,
    }
}

/// Persists the model's config, keeping `cfg` (main's copy) in sync.
fn save(cfg: &mut ClientConfig, model: &Model, config_path: &Path) {
    *cfg = model.cfg.clone();
    if let Err(e) = config::save_config(config_path, cfg) {
        warn!("Could not save config: {e}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn model_with_hosts(n: usize) -> Model {
        let cfg = ClientConfig {
            hosts: (0..n)
                .map(|i| HostEntry {
                    name: format!("host{i}"),
                    address: format!("10.0.0.{i}"),
                    ..HostEntry::default()
                })
                .collect(),
            ..ClientConfig::default()
        };
        Model::new(cfg, None)
    }

    #[test]
    fn activate_host_row_connects() {
        let mut model = model_with_hosts(2);
        model.update(&NavEvent::Down);
        assert_eq!(model.update(&NavEvent::Activate), Effect::Connect(1));
    }

    #[test]
    fn activate_quit_row_quits() {
        let mut model = model_with_hosts(1);
        for _ in 0..3 {
            model.update(&NavEvent::Down);
        }
        assert_eq!(model.update(&NavEvent::Activate), Effect::Quit);
    }

    #[test]
    fn delete_removes_host_and_saves() {
        let mut model = model_with_hosts(2);
        assert_eq!(model.update(&NavEvent::Delete), Effect::Save);
        assert_eq!(model.cfg.hosts.len(), 1);
        assert_eq!(model.cfg.hosts[0].name, "host1");
    }

    #[test]
    fn add_edit_save_flow() {
        let mut model = model_with_hosts(0);
        // Focus starts on "Add host…" when there are no hosts.
        assert_eq!(model.update(&NavEvent::Activate), Effect::None);
        assert!(matches!(model.screen, Screen::HostEdit { .. }));

        // Down to Address, enter editing, type an address.
        model.update(&NavEvent::Down);
        assert_eq!(
            model.update(&NavEvent::Activate),
            Effect::EditingChanged(true)
        );
        model.update(&NavEvent::Text("zeus.lan".to_string()));
        assert_eq!(
            model.update(&NavEvent::Activate),
            Effect::EditingChanged(false)
        );

        // Down to Save (address=1 → save=7).
        for _ in 0..6 {
            model.update(&NavEvent::Down);
        }
        assert_eq!(model.update(&NavEvent::Activate), Effect::Save);
        assert_eq!(model.cfg.hosts.len(), 1);
        assert_eq!(model.cfg.hosts[0].address, "zeus.lan");
        assert!(matches!(model.screen, Screen::HostList { .. }));
    }

    #[test]
    fn save_with_empty_address_shows_error() {
        let mut model = model_with_hosts(0);
        model.update(&NavEvent::Activate); // open Add host
        for _ in 0..7 {
            model.update(&NavEvent::Down);
        }
        assert_eq!(model.update(&NavEvent::Activate), Effect::None);
        assert!(model.error.is_some());
        assert!(matches!(model.screen, Screen::HostEdit { .. }));
    }

    #[test]
    fn edit_existing_host_updates_in_place() {
        let mut model = model_with_hosts(2);
        model.update(&NavEvent::Down);
        model.update(&NavEvent::Edit);
        assert!(matches!(
            model.screen,
            Screen::HostEdit { index: Some(1), .. }
        ));
        // Cycle codec (field 6) then save.
        for _ in 0..6 {
            model.update(&NavEvent::Down);
        }
        model.update(&NavEvent::Right);
        model.update(&NavEvent::Down);
        assert_eq!(model.update(&NavEvent::Activate), Effect::Save);
        assert_eq!(model.cfg.hosts[1].codec, Codec::Av1);
        assert_eq!(model.cfg.hosts.len(), 2);
    }

    #[test]
    fn controller_settings_and_test_are_pad_navigable() {
        let mut model = model_with_hosts(0);
        model.update(&NavEvent::Down);
        model.update(&NavEvent::Activate);
        for _ in 0..5 {
            model.update(&NavEvent::Down);
        }
        model.update(&NavEvent::Activate);
        assert_eq!(model.update(&NavEvent::Activate), Effect::Save);
        assert!(model.cfg.joycon2_ble);
        model.update(&NavEvent::Down);
        assert_eq!(model.update(&NavEvent::Right), Effect::Save);
        assert!(model.cfg.split_joycons);
        model.update(&NavEvent::Down);
        model.update(&NavEvent::Activate);
        assert!(matches!(&model.screen, Screen::Controllers(page) if page.testing));
        assert_eq!(model.update(&NavEvent::Activate), Effect::None);
        model.update(&NavEvent::Back);
        model.update(&NavEvent::Back);
        assert!(matches!(model.screen, Screen::Settings { .. }));
    }

    #[test]
    fn settings_toggle_saves() {
        let mut model = model_with_hosts(1);
        model.update(&NavEvent::Down); // Add host
        model.update(&NavEvent::Down); // Settings
        model.update(&NavEvent::Activate);
        assert!(matches!(model.screen, Screen::Settings { .. }));
        assert!(model.cfg.fullscreen);
        assert_eq!(model.update(&NavEvent::Activate), Effect::Save);
        assert!(!model.cfg.fullscreen);
        // Back returns to the host list.
        model.update(&NavEvent::Back);
        assert!(matches!(model.screen, Screen::HostList { .. }));
    }

    #[test]
    fn back_on_host_list_quits() {
        let mut model = model_with_hosts(1);
        assert_eq!(model.update(&NavEvent::Back), Effect::Quit);
    }

    #[test]
    fn port_field_accepts_digits_only() {
        let mut model = model_with_hosts(0);
        model.update(&NavEvent::Activate); // Add host
        model.update(&NavEvent::Down);
        model.update(&NavEvent::Down); // Port
        model.update(&NavEvent::Activate); // edit
        // Clear the default port.
        for _ in 0..5 {
            model.update(&NavEvent::Backspace);
        }
        model.update(&NavEvent::Text("9a1x".to_string()));
        let Screen::HostEdit { port_text, .. } = &model.screen else {
            panic!("expected host edit screen");
        };
        assert_eq!(port_text, "91");
    }

    #[test]
    fn resolution_and_fps_accept_free_form_text() {
        let mut model = model_with_hosts(1);
        model.update(&NavEvent::Edit); // edit host 0

        // Resolution (field 3): replace with a non-preset value.
        for _ in 0..3 {
            model.update(&NavEvent::Down);
        }
        model.update(&NavEvent::Activate);
        for _ in 0..10 {
            model.update(&NavEvent::Backspace);
        }
        // 'X' is normalized to 'x', letters are dropped.
        model.update(&NavEvent::Text("2256X1504abc".to_string()));
        model.update(&NavEvent::Activate); // leave editing

        // Framerate (field 4): a value no preset list would offer.
        model.update(&NavEvent::Down);
        model.update(&NavEvent::Activate);
        for _ in 0..4 {
            model.update(&NavEvent::Backspace);
        }
        model.update(&NavEvent::Text("144".to_string()));
        model.update(&NavEvent::Activate);

        // Save (field 7).
        model.update(&NavEvent::Down);
        model.update(&NavEvent::Down);
        model.update(&NavEvent::Down);
        assert_eq!(model.update(&NavEvent::Activate), Effect::Save);
        assert_eq!(
            model.cfg.hosts[0].resolution,
            Resolution {
                width: 2256,
                height: 1504
            }
        );
        assert_eq!(model.cfg.hosts[0].framerate, 144);
    }

    #[test]
    fn bitrate_field_saves_and_rejects_out_of_range() {
        let mut model = model_with_hosts(1);
        model.update(&NavEvent::Edit);

        // Bitrate (field 5): set 25 Mbps.
        for _ in 0..5 {
            model.update(&NavEvent::Down);
        }
        model.update(&NavEvent::Activate);
        model.update(&NavEvent::Backspace); // clear the default "0"
        model.update(&NavEvent::Text("25".to_string()));
        model.update(&NavEvent::Activate);

        // Save (field 7).
        model.update(&NavEvent::Down);
        model.update(&NavEvent::Down);
        assert_eq!(model.update(&NavEvent::Activate), Effect::Save);
        assert_eq!(model.cfg.hosts[0].bitrate, 25);

        // Out of range (>500) blocks the save.
        model.update(&NavEvent::Edit);
        for _ in 0..5 {
            model.update(&NavEvent::Down);
        }
        model.update(&NavEvent::Activate);
        for _ in 0..4 {
            model.update(&NavEvent::Backspace);
        }
        model.update(&NavEvent::Text("501".to_string()));
        model.update(&NavEvent::Activate);
        model.update(&NavEvent::Down);
        model.update(&NavEvent::Down);
        assert_eq!(model.update(&NavEvent::Activate), Effect::None);
        assert!(model.error.is_some());
    }

    #[test]
    fn invalid_resolution_or_fps_blocks_save() {
        let mut model = model_with_hosts(1);
        model.update(&NavEvent::Edit);

        // Corrupt the resolution text.
        for _ in 0..3 {
            model.update(&NavEvent::Down);
        }
        model.update(&NavEvent::Activate);
        for _ in 0..10 {
            model.update(&NavEvent::Backspace);
        }
        model.update(&NavEvent::Text("1920x".to_string()));
        model.update(&NavEvent::Activate);

        // Jump to Save.
        for _ in 0..4 {
            model.update(&NavEvent::Down);
        }
        assert_eq!(model.update(&NavEvent::Activate), Effect::None);
        assert!(model.error.is_some());
        assert!(matches!(model.screen, Screen::HostEdit { .. }));

        // Fix the resolution but break the fps.
        for _ in 0..4 {
            model.update(&NavEvent::Up);
        }
        model.update(&NavEvent::Activate);
        model.update(&NavEvent::Text("1080".to_string()));
        model.update(&NavEvent::Activate);
        model.update(&NavEvent::Down);
        model.update(&NavEvent::Activate);
        for _ in 0..4 {
            model.update(&NavEvent::Backspace);
        }
        model.update(&NavEvent::Text("0".to_string()));
        model.update(&NavEvent::Activate);
        model.update(&NavEvent::Down);
        model.update(&NavEvent::Down);
        model.update(&NavEvent::Down);
        assert_eq!(model.update(&NavEvent::Activate), Effect::None);
        assert!(model.error.is_some());
    }

    #[test]
    fn legacy_config_migrates_to_host_row() {
        let cfg = ClientConfig {
            server_address: "100.64.0.3".to_string(),
            port: 9000,
            ..ClientConfig::default()
        };
        let model = Model::new(cfg, None);
        assert_eq!(model.cfg.hosts.len(), 1);
        assert_eq!(model.cfg.hosts[0].address, "100.64.0.3");
    }

    #[test]
    fn session_config_merges_host_into_toggles() {
        let cfg = ClientConfig {
            fullscreen: false,
            usb_forward: false,
            ..ClientConfig::default()
        };
        let host = HostEntry {
            name: "zeus".to_string(),
            address: "zeus.lan".to_string(),
            port: 9100,
            resolution: Resolution {
                width: 2560,
                height: 1440,
            },
            framerate: 90,
            bitrate: 30,
            codec: Codec::Av1,
        };
        let session = session_config(&cfg, &host);
        assert_eq!(session.server_address, "zeus.lan");
        assert_eq!(session.port, 9100);
        assert_eq!(session.framerate, 90);
        assert_eq!(session.codec, Codec::Av1);
        assert!(!session.fullscreen);
        assert!(!session.usb_forward);
    }
}
