use std::path::PathBuf;

use anyhow::{anyhow, bail};
use clap::Parser;
use stargaze_core::config::{self, ClientConfig, Codec};
use tracing::{info, warn};
use tracing_subscriber::EnvFilter;

use stargaze_client::{render, session, transport, ui};

/// Stargaze streaming client — connects to a server, decodes video/audio, and forwards input.
// Doc comments here are clap help text rendered verbatim; list items align
// continuation lines for terminal readability, not rustdoc conventions.
#[allow(clippy::doc_overindented_list_items)]
#[derive(Parser, Debug)]
#[command(name = "stargaze-client", version, about)]
struct Cli {
    /// Address of the server to connect to.
    #[arg(long)]
    server: Option<String>,

    /// Port to connect on [default: 9000].
    #[arg(long)]
    port: Option<u16>,

    /// Whether to run in fullscreen mode [default: true].
    ///
    /// - true:  borderless fullscreen on the client display.
    /// - false: resizable window — handy alongside other work, or when
    ///          the stream resolution differs from the local display.
    #[arg(long, verbatim_doc_comment)]
    fullscreen: Option<bool>,

    /// Enable microphone forwarding via rsonance.
    ///
    /// Spawns `rsonance transmitter` next to the client so the local
    /// microphone is forwarded to a virtual `PulseAudio` source on the
    /// server. Requires the rsonance binary on both ends.
    #[arg(long)]
    mic_forward: bool,

    /// Port for rsonance mic forwarding [default: 9001].
    #[arg(long)]
    mic_forward_port: Option<u16>,

    /// Forward physical gamepads at the evdev level [default: true].
    ///
    /// - true:  the server clones the real controller (name, vendor/
    ///          product ids, button/axis layout), so the host sees e.g.
    ///          an actual Steam Controller. Devices that cannot be
    ///          opened or grabbed fall back to emulation automatically.
    /// - false: every controller is emulated as an Xbox 360 pad.
    #[arg(long, verbatim_doc_comment)]
    gamepad_passthrough: Option<bool>,

    /// Forward Valve USB controller hardware (e.g. the Steam Controller
    /// dongle) to the server over USB/IP tunneled through the session
    /// connection [default: true].
    ///
    /// The device disappears from this machine for the duration of the
    /// session and the server sees the real USB hardware (required for
    /// Steam to accept a Steam Controller). Needs the sysfs permissions
    /// from the stargaze flake's nixosModules.usb-client.
    #[arg(long, verbatim_doc_comment)]
    usb_forward: Option<bool>,

    /// Requested stream resolution, e.g. 1920x1080 [default: 1920x1080].
    ///
    /// The server may confirm a different resolution (e.g. its display's
    /// native size); the confirmed value is what gets decoded and shown.
    #[arg(long, verbatim_doc_comment)]
    resolution: Option<stargaze_core::config::Resolution>,

    /// Requested stream framerate [default: 60].
    #[arg(long)]
    fps: Option<u32>,

    /// Requested bitrate in Mbps (0 or omitted = server default).
    #[arg(long)]
    bitrate: Option<u32>,

    /// Video codec to request: h265 or av1 [default: h265].
    #[arg(long)]
    codec: Option<Codec>,

    /// Periodically log pipeline progress (received frame counts).
    ///
    /// Off by default: a healthy session would otherwise log a progress
    /// line every few seconds. One-shot lifecycle logs (connect, first
    /// frame, keyframes, decoder events) are always emitted at info level.
    #[arg(long)]
    log_progress: bool,

    /// Force the launcher UI even when the config file's legacy
    /// `server_address` would auto-connect (e.g. to migrate that config
    /// into the host list).
    #[arg(long)]
    gui: bool,

    /// Path to config file (default: ~/.config/stargaze/client.toml).
    #[arg(long)]
    config: Option<String>,

    /// Write a session stats report to this file on exit.
    ///
    /// The report covers the whole session: frame counts, average
    /// bitrate, per-stage timings (capture/convert/encode/queue/decode)
    /// with avg/min/max/std/worst-5%, and the sanitized server and
    /// client command lines.
    #[arg(long)]
    stats_file: Option<std::path::PathBuf>,
}

fn init_tracing() {
    use tracing_subscriber::layer::SubscriberExt;
    use tracing_subscriber::util::SubscriberInitExt;

    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));

    // Besides stderr, log to a file next to the config: launchers like
    // Steam swallow stderr, and without a file there is nothing to
    // diagnose a failed launch with. Truncated each run; best effort.
    let log_path = config::config_file_path("client").with_file_name("client.log");
    let log_file = std::fs::create_dir_all(log_path.parent().unwrap_or(std::path::Path::new(".")))
        .and_then(|()| {
            std::fs::OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(true)
                .open(&log_path)
        })
        .ok();

    let file_layer = log_file.map(|f| {
        tracing_subscriber::fmt::layer()
            .with_writer(std::sync::Arc::new(f))
            .with_ansi(false)
    });

    tracing_subscriber::registry()
        .with(filter)
        .with(tracing_subscriber::fmt::layer())
        .with(file_layer)
        .init();

    // Route FFmpeg's own diagnostics (e.g. HEVC reference errors during
    // loss recovery) through tracing instead of raw stderr.
    stargaze_core::avlog::install_ffmpeg_log_bridge();
}

/// Builds the final [`ClientConfig`] by loading from file and applying CLI overrides.
///
/// # Errors
///
/// Returns an error if the config file exists but cannot be read or parsed.
fn load_file_config(cli: &Cli) -> anyhow::Result<ClientConfig> {
    let config_path: Option<String> = if let Some(ref path) = cli.config {
        Some(path.clone())
    } else {
        let default_path = config::config_file_path("client");
        if default_path.exists() {
            default_path.to_str().map(String::from)
        } else {
            None
        }
    };
    Ok(config::load_config(config_path.as_deref())?)
}

/// Applies one-shot CLI overrides on top of the file config. Only used
/// in direct-connect mode: the launcher persists its config on every
/// change, and a transient flag must never be baked into the file.
fn apply_cli_overrides(cfg: &mut ClientConfig, cli: &Cli) {
    if let Some(ref server) = cli.server {
        cfg.server_address.clone_from(server);
    }
    if let Some(port) = cli.port {
        cfg.port = port;
    }
    if let Some(fullscreen) = cli.fullscreen {
        cfg.fullscreen = fullscreen;
    }
    if cli.mic_forward {
        cfg.mic_forward.enabled = true;
    }
    if let Some(port) = cli.mic_forward_port {
        cfg.mic_forward.port = port;
    }
    if let Some(passthrough) = cli.gamepad_passthrough {
        cfg.gamepad_passthrough = passthrough;
    }
    if let Some(usb_forward) = cli.usb_forward {
        cfg.usb_forward = usb_forward;
    }
    if let Some(resolution) = cli.resolution {
        cfg.resolution = resolution;
    }
    if let Some(fps) = cli.fps {
        cfg.framerate = fps;
    }
    if let Some(bitrate) = cli.bitrate {
        cfg.bitrate = bitrate;
    }
    if let Some(codec) = cli.codec {
        cfg.codec = codec;
    }
}

/// True when any per-session override flag was passed — flags the
/// launcher ignores (it manages these settings itself).
fn has_session_overrides(cli: &Cli) -> bool {
    cli.port.is_some()
        || cli.fullscreen.is_some()
        || cli.mic_forward
        || cli.mic_forward_port.is_some()
        || cli.gamepad_passthrough.is_some()
        || cli.usb_forward.is_some()
        || cli.resolution.is_some()
        || cli.fps.is_some()
        || cli.bitrate.is_some()
        || cli.codec.is_some()
}

/// Picks the SDL video driver for the host session, unless the user
/// chose one explicitly.
///
/// Gamescope (Steam Deck gaming mode) only displays clients that come
/// in through `XWayland` — native Wayland surfaces need gamescope's
/// --expose-wayland and are otherwise never shown — so under gamescope
/// the x11 driver is mandatory. Gamescope is detected by its Wayland
/// socket name: `wlserver.cpp` hardcodes `gamescope-%d`, and that name
/// is exactly what it puts in `WAYLAND_DISPLAY` (broader environment
/// signals like `XDG_CURRENT_DESKTOP` proved unreliable — Steam doesn't
/// pass them to the game).
///
/// On a desktop Wayland session the opposite holds: the client must
/// run natively, NOT through `XWayland`, because input capture relies on
/// `set_keyboard_grab` becoming a `zwp_keyboard_shortcuts_inhibit` hold —
/// an X-level grab can't stop the compositor's own bindings, so Meta+N
/// workspace switches and launcher keys kept acting on the local
/// desktop. SDL's default driver order already prefers Wayland (and
/// falls back to x11 if the socket is dead), so nothing is forced.
///
/// No `WAYLAND_DISPLAY` at all means a plain X11 session: force x11 as
/// before.
fn choose_video_driver() {
    fn env_str(name: &str) -> Option<String> {
        std::env::var(name).ok().filter(|v| !v.is_empty())
    }
    let explicit = env_str("SDL_VIDEODRIVER").is_some() || env_str("SDL_VIDEO_DRIVER").is_some();
    if explicit {
        return;
    }
    if let Some(driver) = forced_video_driver(
        env_str("WAYLAND_DISPLAY").as_deref(),
        env_str("DISPLAY").as_deref(),
    ) {
        info!(driver, "Forcing SDL video driver for this session type");
        // Old and new hint names; sdl2-compat forwards both to SDL3.
        sdl2::hint::set("SDL_VIDEODRIVER", driver);
        sdl2::hint::set("SDL_VIDEO_DRIVER", driver);
    } else {
        info!("Desktop Wayland session: using SDL's native Wayland driver");
    }
}

/// Decides whether a video driver must be forced given the session's
/// display environment. `None` keeps SDL's default order (Wayland
/// first), which is required on desktop Wayland sessions for keyboard
/// capture to inhibit compositor shortcuts.
fn forced_video_driver(
    wayland_display: Option<&str>,
    x11_display: Option<&str>,
) -> Option<&'static str> {
    match wayland_display {
        // WAYLAND_DISPLAY may be a bare socket name or an absolute path.
        Some(wl) => {
            let name = wl.rsplit('/').next().unwrap_or(wl);
            name.starts_with("gamescope").then_some("x11")
        }
        None => x11_display.map(|_| "x11"),
    }
}

/// Exits on an explicit user quit; otherwise returns to the launcher.
fn launcher_after_session(
    result: anyhow::Result<render::SessionOutcome>,
) -> std::ops::ControlFlow<(), Option<String>> {
    match result {
        Ok(render::SessionOutcome::UserQuit) => std::ops::ControlFlow::Break(()),
        Ok(render::SessionOutcome::StreamEnded) => std::ops::ControlFlow::Continue(None),
        Err(e) => {
            warn!("Session ended with error: {e:#}");
            std::ops::ControlFlow::Continue(Some(format!("{e:#}")))
        }
    }
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    // Install the ring crypto provider for rustls/quinn before any TLS operation.
    rustls::crypto::ring::default_provider()
        .install_default()
        .ok();

    init_tracing();

    let cli = Cli::parse();
    let mut cfg = load_file_config(&cli)?;
    stargaze_core::logging::set_progress_logging(cli.log_progress);

    // Direct-connect (scriptable, exits when the session ends) when
    // --server is passed, or for a pre-launcher config that sets the
    // legacy server_address and has never saved a host list — those
    // setups auto-connected before the launcher existed and must keep
    // doing so. --gui forces the launcher regardless.
    let direct = cli.server.is_some()
        || (!cli.gui && !cfg.server_address.is_empty() && cfg.hosts.is_empty());

    choose_video_driver();

    // SDL2 must be initialized on the main thread.
    let sdl = sdl2::init().map_err(|e| anyhow!("SDL2 init failed: {e}"))?;

    if direct {
        apply_cli_overrides(&mut cfg, &cli);
        if cfg.server_address.is_empty() {
            bail!(
                "Server address is required — pass --server <address> or set it in a config file"
            );
        }
        info!(
            "Connecting to {}:{} (fullscreen: {})",
            cfg.server_address, cfg.port, cfg.fullscreen
        );
        let session_request = transport::SessionRequest {
            width: cfg.resolution.width,
            height: cfg.resolution.height,
            framerate: cfg.framerate,
            codec: cfg.codec,
            bitrate_mbps: cfg.bitrate,
        };
        let conn = transport::connect(&cfg, session_request).await?;
        session::run_session(&sdl, &cfg, conn, cli.stats_file.clone()).await?;
        info!("Client shut down");
        return Ok(());
    }

    // Launcher mode: return to the menu only on unexpected session endings.
    // One-shot CLI overrides are NOT applied here: the launcher saves
    // its config on every change, and a transient flag like --fps 30
    // must not be silently persisted into client.toml.
    if has_session_overrides(&cli) {
        warn!(
            "Per-session flags (--fps/--resolution/--bitrate/--codec/toggles) are ignored in launcher \
             mode; use the launcher's settings, or --server for a direct connection"
        );
    }
    let config_path = cli
        .config
        .as_ref()
        .map_or_else(|| config::config_file_path("client"), PathBuf::from);
    let rt = tokio::runtime::Handle::current();
    let mut last_error: Option<String> = None;
    loop {
        let outcome = tokio::task::block_in_place(|| {
            ui::launcher::run_launcher(&sdl, &rt, &mut cfg, &config_path, last_error.take())
        })?;
        match outcome {
            ui::launcher::LauncherOutcome::Quit => break,
            ui::launcher::LauncherOutcome::Connect {
                cfg: session_cfg,
                conn,
            } => {
                let result =
                    session::run_session(&sdl, &session_cfg, *conn, cli.stats_file.clone()).await;
                match launcher_after_session(result) {
                    std::ops::ControlFlow::Break(()) => break,
                    std::ops::ControlFlow::Continue(error) => last_error = error,
                }
            }
        }
    }

    info!("Client shut down");

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{forced_video_driver, launcher_after_session};
    use crate::render::SessionOutcome;
    use std::ops::ControlFlow;

    #[test]
    fn user_quit_exits_without_reopening_launcher() {
        assert_eq!(
            launcher_after_session(Ok(SessionOutcome::UserQuit)),
            ControlFlow::Break(())
        );
    }

    #[test]
    fn unexpected_stream_end_reopens_launcher() {
        assert_eq!(
            launcher_after_session(Ok(SessionOutcome::StreamEnded)),
            ControlFlow::Continue(None)
        );
    }

    #[test]
    fn session_error_reopens_launcher_with_error_details() {
        let error = anyhow::anyhow!("decoder stopped").context("session failed");
        assert_eq!(
            launcher_after_session(Err(error)),
            ControlFlow::Continue(Some("session failed: decoder stopped".into()))
        );
    }

    /// Gaming mode: gamescope's nested compositor never shows native
    /// Wayland surfaces, so x11 (`XWayland`) is mandatory.
    #[test]
    fn gamescope_socket_forces_x11() {
        assert_eq!(
            forced_video_driver(Some("gamescope-0"), Some(":0")),
            Some("x11")
        );
        assert_eq!(
            forced_video_driver(Some("/run/user/1000/gamescope-1"), Some(":1")),
            Some("x11")
        );
    }

    /// Desktop Wayland (KDE on the Deck, Hyprland, …): must stay on the
    /// native Wayland driver so `set_keyboard_grab` inhibits compositor
    /// shortcuts — forcing x11 here made Meta+N act on the local desktop.
    #[test]
    fn desktop_wayland_keeps_sdl_default() {
        assert_eq!(forced_video_driver(Some("wayland-0"), Some(":0")), None);
        assert_eq!(forced_video_driver(Some("wayland-1"), None), None);
        assert_eq!(
            forced_video_driver(Some("/run/user/1000/wayland-1"), Some(":0")),
            None
        );
    }

    /// Plain X11 session: no Wayland socket, force x11 as before.
    #[test]
    fn x11_only_session_forces_x11() {
        assert_eq!(forced_video_driver(None, Some(":0")), Some("x11"));
    }

    /// Nothing set (headless/SSH): leave SDL alone.
    #[test]
    fn no_display_leaves_default() {
        assert_eq!(forced_video_driver(None, None), None);
    }
}
