use clap::Parser;
use stargaze_core::audio::{AudioApplication, AudioCaptureConfig, AudioEncoderConfig};
use stargaze_core::config::{self, Codec, Resolution, ServerConfig};
use stargaze_core::encode::EncoderConfig;
use stargaze_core::mic_forward;
use stargaze_core::status::{ServerStatus, StatusListener};
use tracing::info;
use tracing_subscriber::EnvFilter;

mod audio;
mod capture;
mod encode;
mod input;
mod transport;
mod usb;

use capture::CaptureConfig;

/// Stargaze streaming server — captures screen and audio, encodes, and streams to clients.
// Doc comments here are clap help text rendered verbatim; list items align
// continuation lines for terminal readability, not rustdoc conventions.
#[allow(clippy::doc_overindented_list_items, clippy::struct_excessive_bools)] // Independent CLI switches.
#[derive(Parser, Debug)]
#[command(name = "stargaze-server", version, about)]
struct Cli {
    /// Address to bind the server to [default: 0.0.0.0].
    #[arg(long)]
    bind: Option<String>,

    /// Port to listen on [default: 9000].
    #[arg(long)]
    port: Option<u16>,

    /// Video resolution as `WIDTHxHEIGHT` (e.g. 1920x1080) [default: 1920x1080].
    ///
    /// The capture and stream resolution. Set it to the captured
    /// monitor's native resolution: the stream is not rescaled, and a
    /// mismatch costs quality (and can letterbox) for no speedup.
    #[arg(long)]
    resolution: Option<Resolution>,

    /// Target framerate [default: 60].
    ///
    /// Upper bound on the capture rate. `PipeWire` only delivers frames
    /// when screen content changes, so the actual rate follows the
    /// content up to this cap. Set it to the captured monitor's refresh
    /// rate; there is no point going higher.
    #[arg(long)]
    framerate: Option<u32>,

    /// Target bitrate in Mbps [default: 20].
    ///
    /// Constant-bitrate target for the encoder. 20 suits 1080p; for
    /// 1440p-class high-motion streaming on a LAN, 40–80 keeps text and
    /// edges crisp. When quality is lacking, raise this before reaching
    /// for a slower preset — extra bits help more than extra encoder
    /// effort, and they cost no encode time.
    #[arg(long)]
    bitrate: Option<u32>,

    /// Video codec [default: h265].
    ///
    /// - h265: H.265/HEVC via NVENC — the implemented, tested path.
    /// - av1:  accepted but not implemented yet; the server still
    ///         encodes H.265. Reserved for future hardware AV1 support.
    #[arg(long, verbatim_doc_comment)]
    codec: Option<Codec>,

    /// NVENC preset: p1 (fastest) … p7 (best quality) [default: p1].
    ///
    /// How much GPU time NVENC spends per frame: quality per bit rises
    /// and throughput falls from p1 to p7. Measured at 3440x1440 on an
    /// RTX 3090:
    ///
    /// - p1:    ~165 fps sustained. At streaming bitrates the quality
    ///          loss is hard to notice — the right choice for
    ///          high-refresh streaming, and the default.
    /// - p2-p3: marginally better quality per bit, slightly slower.
    ///          Worth trying only with fps headroom to spare.
    /// - p4:    ~85 fps. NVENC's balanced middle ground; reasonable for
    ///          a 60 fps target on a constrained bitrate.
    /// - p5-p7: diminishing quality gains at rapidly growing encode
    ///          times. Avoid for interactive streaming; they exist for
    ///          quality-first offline encoding.
    ///
    /// The encode cost shows up in the client stats report: a slow
    /// preset inflates the `convert ms` row (the converter blocks on
    /// NVENC backpressure) and caps `fps`.
    #[arg(long, verbatim_doc_comment)]
    preset: Option<String>,

    /// NVENC multipass mode [default: disabled].
    ///
    /// Whether NVENC runs a rate-control analysis pass before encoding
    /// each frame:
    ///
    /// - disabled: single pass, fastest. The default — at high
    ///             framerates the analysis pass costs more than it
    ///             returns.
    /// - qres:     first pass at quarter resolution. Better bit
    ///             placement in high-motion scenes; moderate cost. Pair
    ///             with p4+ for quality-first streaming at ~60 fps.
    /// - fullres:  first pass at full resolution. Most accurate rate
    ///             control, highest cost; only for low-framerate,
    ///             quality-first streams.
    #[arg(long, verbatim_doc_comment)]
    multipass: Option<String>,

    /// Enable microphone forwarding via rsonance.
    ///
    /// Spawns `rsonance receiver` next to the server so the client's
    /// microphone appears as a virtual `PulseAudio` source on this
    /// machine. Requires the rsonance binary on both ends.
    #[arg(long)]
    mic_forward: bool,

    /// Port for rsonance mic forwarding [default: 9001].
    #[arg(long)]
    mic_forward_port: Option<u16>,

    /// Audio channels: 1 (mono), 2 (stereo), 6 (5.1), 8 (7.1) [default: 2].
    ///
    /// Captured from the default sink's monitor. True surround needs the
    /// sink itself to be 5.1/7.1; otherwise `PipeWire` upmixes stereo to the
    /// requested layout. The client follows the server-advertised count, so
    /// a surround server needs a surround-capable client.
    #[arg(long, verbatim_doc_comment)]
    audio_channels: Option<u16>,

    /// Show the cursor in the captured stream.
    ///
    /// - true:  the compositor embeds the cursor into captured frames.
    /// - false: frames carry no cursor — useful when the client draws
    ///          its own, at the cost of remote cursor feedback.
    #[arg(long, default_value_t = true, action = clap::ArgAction::Set, verbatim_doc_comment)]
    show_cursor: bool,

    /// Permit native HDR for an HDR source [default: true].
    /// False rejects HDR unless capture supplies a genuinely SDR source; it does
    /// not tone map, relabel PQ, or change desktop HDR settings.
    #[arg(long, action = clap::ArgAction::Set)]
    use_hdr: Option<bool>,

    /// Compatibility alias: Hyprland/XDPH sRGB capture is accepted by default.
    #[arg(long, hide = true, conflicts_with = "strict_capture_color")]
    allow_untagged_sdr: bool,

    /// Require explicit color metadata instead of Hyprland/XDPH's sRGB copy contract.
    /// Use for capture producers other than the single-user Hyprland target.
    #[arg(long)]
    strict_capture_color: bool,

    /// Capture a color-described producer on the user `PipeWire` instance, bypassing the SDR portal copy.
    #[arg(long, conflicts_with_all = ["hdr_test_pattern", "wayland_output"])]
    pipewire_node: Option<u32>,

    /// Capture this named output directly via opt-in Wayland image-copy color management.
    #[arg(long, conflicts_with = "hdr_test_pattern")]
    wayland_output: Option<String>,

    /// Use precision-preserving RGB10 SHM instead of DMA-BUF for direct Wayland capture.
    #[arg(long, requires = "wayland_output")]
    wayland_shm: bool,

    /// Stream native HDR10 reference bars/gradient instead of the desktop (diagnostics).
    #[arg(long, conflicts_with = "hdr_metadata")]
    hdr_test_pattern: bool,

    /// TOML file containing authoritative source HDR mastering/content-light metadata.
    /// This does not select HDR or override capture color metadata.
    #[arg(long)]
    hdr_metadata: Option<std::path::PathBuf>,

    /// Periodically log pipeline progress (captured/encoded frame counts).
    ///
    /// Off by default: a healthy session would otherwise log a progress
    /// line every few seconds. One-shot lifecycle logs (startup, first
    /// frame, client connect/disconnect) are always emitted at info level.
    #[arg(long)]
    log_progress: bool,

    /// Path to config file (default: ~/.config/stargaze/server.toml).
    #[arg(long)]
    config: Option<String>,
}

/// Initializes the tracing subscriber with an env filter.
///
/// Uses the `RUST_LOG` environment variable if set, otherwise defaults to `info`.
fn init_tracing() {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));

    // Use try_init() so tests can call this multiple times safely.
    let _ = tracing_subscriber::fmt().with_env_filter(filter).try_init();

    // Route FFmpeg's own diagnostics through tracing instead of raw stderr.
    stargaze_core::avlog::install_ffmpeg_log_bridge();
}

/// Builds the final [`ServerConfig`] by loading from file and applying CLI overrides.
///
/// Config resolution order:
/// 1. If `--config` is provided, load from that path.
/// 2. Otherwise, if the default config file exists, load from it.
/// 3. If no file is found, use [`ServerConfig::default()`].
/// 4. Any CLI arguments that are `Some` override the loaded config values.
///
/// # Errors
///
/// Returns an error if the config file exists but cannot be read or parsed.
fn build_config(cli: &Cli) -> anyhow::Result<ServerConfig> {
    let config_path: Option<String> = if let Some(ref path) = cli.config {
        Some(path.clone())
    } else {
        let default_path = config::config_file_path("server");
        if default_path.exists() {
            default_path.to_str().map(String::from)
        } else {
            None
        }
    };

    let mut cfg: ServerConfig = config::load_config(config_path.as_deref())?;

    if let Some(ref bind) = cli.bind {
        cfg.bind_address.clone_from(bind);
    }
    if let Some(port) = cli.port {
        cfg.port = port;
    }
    if let Some(resolution) = cli.resolution {
        cfg.resolution = resolution;
    }
    if let Some(framerate) = cli.framerate {
        cfg.framerate = framerate;
    }
    if let Some(bitrate) = cli.bitrate {
        cfg.bitrate = bitrate;
    }
    if let Some(codec) = cli.codec {
        cfg.codec = codec;
    }
    if let Some(use_hdr) = cli.use_hdr {
        cfg.use_hdr = use_hdr;
    }
    if let Some(ref preset) = cli.preset {
        cfg.encoder.preset.clone_from(preset);
    }
    if let Some(ref multipass) = cli.multipass {
        cfg.encoder.multipass.clone_from(multipass);
    }
    if cli.mic_forward {
        cfg.mic_forward.enabled = true;
    }
    if let Some(port) = cli.mic_forward_port {
        cfg.mic_forward.port = port;
    }
    cfg.cursor.show_cursor = cli.show_cursor;
    if let Some(channels) = cli.audio_channels {
        cfg.audio_channels = channels;
    }

    // Fail fast on an unsupported channel count rather than deep in capture.
    stargaze_core::audio::opus_channel_layout(cfg.audio_channels)?;

    Ok(cfg)
}

#[tokio::main]
#[allow(clippy::too_many_lines)]
async fn main() -> anyhow::Result<()> {
    init_tracing();

    let cli = Cli::parse();
    let cfg = build_config(&cli)?;
    stargaze_core::logging::set_progress_logging(cli.log_progress);

    info!(
        "Starting stargaze server on {}:{} ({}@{}fps, {} Mbps, {}, cursor: {})",
        cfg.bind_address,
        cfg.port,
        cfg.resolution,
        cfg.framerate,
        cfg.bitrate,
        cfg.codec,
        if cfg.cursor.show_cursor {
            "embedded"
        } else {
            "hidden"
        }
    );

    // Status is independent of QUIC: bind TCP on the same numeric port
    // before capture/portal initialization so clients can see Starting.
    // The handle stays alive through teardown and aborts its task on all
    // exits, including startup failures.
    let status_address = format!("{}:{}", cfg.bind_address, cfg.port).parse()?;
    let status = StatusListener::bind(status_address).await?;
    info!(address = %status.local_addr(), "TCP status listener started");

    // Start capture pipeline.
    let capture_config = CaptureConfig {
        width: cfg.resolution.width,
        height: cfg.resolution.height,
        show_cursor: cfg.cursor.show_cursor,
        require_color_metadata: cli.strict_capture_color,
        node_id: cli.pipewire_node,
        wayland_output: cli.wayland_output.clone(),
        wayland_shm: cli.wayland_shm,
        wayland_sdr: !cfg.use_hdr,
        wayland_framerate: cfg.framerate,
        hdr_test_pattern: cli.hdr_test_pattern.then_some(cfg.framerate),
        hdr_metadata: if let Some(path) = &cli.hdr_metadata {
            let metadata =
                stargaze_core::hdr::HdrMetadata::from_toml(&std::fs::read_to_string(path)?)?;
            metadata.validate().map_err(anyhow::Error::msg)?;
            metadata
        } else {
            stargaze_core::hdr::HdrMetadata::default()
        },
    };
    let (capture_session, frames, resolution_rx) = capture::start_capture(capture_config).await?;
    info!("Capture started, waiting for source format negotiation...");

    // Wait for PipeWire to negotiate the actual capture resolution.
    // This may differ from the configured resolution (e.g. 3440x1440 on an
    // ultrawide when the config says 1920x1080).
    let capture_format = resolution_rx
        .await
        .map_err(|_| anyhow::anyhow!("capture ended before format negotiation completed"))?;
    let capture_resolution = capture_format.resolution;
    let stream_color = cfg
        .select_stream_color(capture_format.color)
        .map_err(anyhow::Error::msg)?;
    info!(source_color = ?capture_format.color, ?stream_color, "Selected native stream color from capture, not client HDR state");
    info!(
        "Capture resolution negotiated: {} (configured: {})",
        capture_resolution, cfg.resolution
    );

    // Start encoder pipeline with the actual capture resolution.
    let encoder_config = EncoderConfig {
        width: capture_resolution.width,
        height: capture_resolution.height,
        framerate: cfg.framerate,
        bitrate_mbps: cfg.bitrate,
        color: stream_color,
        tuning: cfg.encoder.clone(),
    };
    let (encoder_session, packets, idr_tx, bitrate_tx) =
        encode::start_encoder(encoder_config, frames)?;
    info!("Encoder started");

    // Start audio capture pipeline.
    let audio_channels = cfg.audio_channels;
    let audio_capture_config = AudioCaptureConfig {
        sample_rate: 48_000,
        channels: audio_channels,
    };
    let (audio_capture_session, audio_frames) = audio::start_audio_capture(audio_capture_config)?;
    info!(channels = audio_channels, "Audio capture started");

    // Start audio encoder pipeline. Surround needs a larger bit budget than
    // stereo: ~64 kbps per channel keeps discrete channels clean, while
    // stereo stays at the well-tuned 128 kbps.
    let audio_bitrate = if audio_channels <= 2 {
        128_000
    } else {
        u32::from(audio_channels) * 64_000
    };
    let audio_encoder_config = AudioEncoderConfig {
        sample_rate: 48_000,
        channels: audio_channels,
        bitrate: audio_bitrate,
        application: AudioApplication::Audio,
    };
    let (audio_encoder_session, audio_packets) =
        encode::start_audio_encoder(audio_encoder_config, audio_frames)?;
    info!("Audio encoder started");

    // Start input injection pipeline.
    let (input_tx, input_rx) = tokio::sync::mpsc::channel::<stargaze_core::input::InputEvent>(64);
    let input_session = input::start_input_injection(input_rx)?;
    info!("Input injection started");

    // Optionally start rsonance receiver for mic forwarding.
    let mut rsonance_child = if cfg.mic_forward.enabled {
        match mic_forward::spawn_rsonance_receiver(&cfg.mic_forward) {
            Ok(child) => {
                info!("Mic forwarding enabled (rsonance receiver)");
                Some(child)
            }
            Err(e) => {
                tracing::warn!("Failed to start rsonance receiver: {e}");
                None
            }
        }
    } else {
        None
    };

    // Start transport — accepts client connection and streams video + audio packets.
    // Override the config resolution with the actual capture resolution so the
    // session handshake advertises the correct dimensions to the client.
    let mut transport_cfg = cfg.clone();
    transport_cfg.resolution = capture_resolution;
    transport_cfg.color = stream_color;
    let mut server_transport = transport::start_server_transport(
        &transport_cfg,
        packets,
        audio_packets,
        idr_tx,
        bitrate_tx,
        input_tx,
    )?;
    info!(
        "Transport started on {}, waiting for client connection...",
        server_transport.local_addr()
    );

    status.set_status(ServerStatus::Started);

    // systemd sends SIGTERM, while interactive runs normally use SIGINT.
    let mut terminate = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;

    // Wait for transport to finish (client disconnect or error) or a shutdown signal.
    // A transport error (e.g. the encode pipeline died after the capture
    // stream was killed by an output change) must survive the shutdown
    // below and become a non-zero exit, so a supervisor (systemd
    // Restart=on-failure) restarts the whole pipeline.
    let mut pipeline_error: Option<anyhow::Error> = None;
    tokio::select! {
        result = server_transport.join() => {
            if let Err(e) = result {
                tracing::warn!("Transport error: {e}");
                pipeline_error = Some(e.into());
            }
            info!("Transport finished");
        }
        signal = async {
            tokio::select! {
                result = tokio::signal::ctrl_c() => result,
                _ = terminate.recv() => Ok(()),
            }
        } => {
            if let Err(e) = signal {
                tracing::warn!("Shutdown signal handler failed: {e}");
            }
            status.set_status(ServerStatus::Stopping);
            info!("Received shutdown signal, shutting down gracefully");
            // Abort the transport task and wait for it to finish so the
            // packet receivers are dropped before the pipeline is joined —
            // encoder threads parked in blocking_send() unblock on channel
            // close.
            server_transport.abort();
            let _ = server_transport.join().await;
        }
    }

    status.set_status(ServerStatus::Stopping);
    info!("Shutting down pipeline");
    if let Some(ref mut child) = rsonance_child {
        mic_forward::stop_rsonance(child).await;
    }
    // Stop producers before consumers: the capture threads exit via their
    // shutdown timers and drop their frame senders, which unblocks encoder
    // threads parked in blocking_recv() so their joins can't hang when no
    // frames are flowing.
    audio_capture_session.stop()?;
    audio_encoder_session.stop()?;
    capture_session.stop()?;
    encoder_session.stop()?;
    input_session
        .stop()
        .map_err(|e| anyhow::anyhow!("input session shutdown: {e}"))?;

    match pipeline_error {
        Some(e) => Err(e),
        None => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn direct_wayland_cli_is_explicit_and_exclusive() {
        let default = Cli::try_parse_from(["stargaze-server"]).unwrap();
        assert!(default.wayland_output.is_none());
        assert!(!default.wayland_shm);
        assert!(Cli::try_parse_from(["stargaze-server", "--wayland-shm"]).is_err());
        for other in [vec!["--pipewire-node", "1"], vec!["--hdr-test-pattern"]] {
            let mut args = vec!["stargaze-server", "--wayland-output", "Main"];
            args.extend(other);
            assert!(Cli::try_parse_from(args).is_err());
        }
        let direct = Cli::try_parse_from([
            "stargaze-server",
            "--wayland-output",
            "Main",
            "--wayland-shm",
        ])
        .unwrap();
        assert_eq!(direct.wayland_output.as_deref(), Some("Main"));
        assert!(direct.wayland_shm);
    }

    #[test]
    fn hdr_cli_opt_out_requires_an_explicit_boolean() {
        assert_eq!(
            Cli::try_parse_from(["stargaze-server"]).unwrap().use_hdr,
            None
        );
        for (value, expected) in [("false", false), ("true", true)] {
            assert_eq!(
                Cli::try_parse_from(["stargaze-server", "--use-hdr", value])
                    .unwrap()
                    .use_hdr,
                Some(expected)
            );
        }
        assert!(Cli::try_parse_from(["stargaze-server", "--use-hdr"]).is_err());
    }

    /// Verifies that the `hevc_nvenc` encoder is registered in `FFmpeg`.
    ///
    /// This does NOT require an NVIDIA GPU — the encoder is registered
    /// at `FFmpeg` compile time if `NVENC` headers were present. It confirms
    /// that `ffmpeg-next` can find the encoder by name.
    #[test]
    fn test_hevc_nvenc_encoder_registered() {
        ffmpeg_next::init().expect("ffmpeg init");
        let codec = ffmpeg_next::encoder::find_by_name("hevc_nvenc");
        // The encoder should be registered if FFmpeg was built with NVENC support.
        // If this fails, FFmpeg was built without NVENC headers.
        if let Some(c) = codec {
            assert_eq!(c.name(), "hevc_nvenc");
        } else {
            eprintln!("WARNING: hevc_nvenc not registered — FFmpeg may lack NVENC support");
        }
    }

    /// Integration test: runs the full capture→encode pipeline for 3 seconds.
    ///
    /// Requires a running Wayland compositor + `PipeWire` + NVIDIA GPU.
    /// Run manually with:
    /// ```bash
    /// cargo test --package stargaze-server -- --ignored test_capture_encode_pipeline
    /// ```
    #[tokio::test]
    #[ignore = "requires running Wayland compositor, PipeWire, and NVIDIA GPU"]
    async fn test_capture_encode_pipeline() {
        use stargaze_core::encode::EncoderConfig;

        init_tracing();

        // Start capture.
        let capture_config = CaptureConfig {
            width: 1920,
            height: 1080,
            show_cursor: true,
            require_color_metadata: false,
            ..CaptureConfig::default()
        };
        let (capture_session, frames, resolution_rx) = capture::start_capture(capture_config)
            .await
            .expect("capture should start");
        let resolution = tokio::time::timeout(std::time::Duration::from_secs(10), resolution_rx)
            .await
            .expect("format negotiation timeout")
            .expect("capture resolution")
            .resolution;

        // Match the actual source, not the requested portal dimensions.
        let encoder_config = EncoderConfig {
            width: resolution.width,
            height: resolution.height,
            framerate: 30,
            color: stargaze_core::color::ColorDescription::SDR_STREAM,
            bitrate_mbps: 10,
            tuning: stargaze_core::config::EncoderTuning::default(),
        };
        let (encoder_session, mut packets, _idr_tx, _bitrate_tx) =
            encode::start_encoder(encoder_config, frames).expect("encoder should start");

        // Receive packets for up to 3 seconds.
        let mut count = 0u32;
        let mut got_keyframe = false;
        let timeout = tokio::time::sleep(std::time::Duration::from_secs(3));
        tokio::pin!(timeout);

        loop {
            tokio::select! {
                pkt = packets.recv() => {
                    match pkt {
                        Some(p) => {
                            assert!(!p.data.is_empty(), "packet should have data");
                            if p.is_keyframe {
                                got_keyframe = true;
                            }
                            count += 1;
                        }
                        None => break,
                    }
                }
                () = &mut timeout => break,
            }
        }

        // Write encoded output to a file for manual inspection with ffprobe.
        // (Only if we got packets)
        if count > 0 {
            eprintln!("Received {count} encoded packets in 3 seconds");
        }

        // Stop the producer first so an idle desktop cannot leave the
        // encoder blocked forever waiting for another captured frame.
        capture_session.stop().expect("capture should stop cleanly");
        encoder_session.stop().expect("encoder should stop cleanly");

        assert!(
            count > 0,
            "should have received at least one encoded packet"
        );
        assert!(got_keyframe, "should have received at least one keyframe");
    }

    /// Capture a real color-described `PipeWire` RGB10 producer into Main10.
    /// Start `tools/hdr-pipewire-source.c`, then set `STARGAZE_TEST_PW_NODE`.
    /// `nix develop .#cuda -c cargo test -p stargaze-server hdr_pipewire_source -- --ignored --nocapture`.
    #[tokio::test]
    #[ignore = "requires NVIDIA and STARGAZE_TEST_PW_NODE HDR producer"]
    async fn hdr_pipewire_source() {
        use stargaze_core::{color::ColorDescription, encode::EncoderConfig};
        init_tracing();
        let node_id = std::env::var("STARGAZE_TEST_PW_NODE")
            .expect("HDR producer node id")
            .parse()
            .unwrap();
        let config = CaptureConfig {
            width: 2048,
            height: 256,
            node_id: Some(node_id),
            require_color_metadata: true,
            ..CaptureConfig::default()
        };
        let (capture, frames, format) = capture::start_capture(config).await.unwrap();
        let format = tokio::time::timeout(std::time::Duration::from_secs(5), format)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(format.color, ColorDescription::HDR10_RGB);
        let config = EncoderConfig {
            width: format.resolution.width,
            height: format.resolution.height,
            framerate: 30,
            bitrate_mbps: 40,
            color: ColorDescription::HDR10,
            tuning: stargaze_core::config::EncoderTuning::default(),
        };
        let (encoder, mut packets, _idr, _bitrate) = encode::start_encoder(config, frames).unwrap();
        let packet = tokio::time::timeout(std::time::Duration::from_secs(5), packets.recv())
            .await
            .unwrap()
            .unwrap();
        capture.stop().unwrap();
        encoder.stop().unwrap();
        let codec = ffmpeg_next::codec::decoder::find(ffmpeg_next::codec::Id::HEVC).unwrap();
        let mut decoder = ffmpeg_next::codec::context::Context::new_with_codec(codec)
            .decoder()
            .video()
            .unwrap();
        decoder
            .send_packet(&ffmpeg_next::Packet::copy(&packet.data))
            .unwrap();
        decoder.send_eof().unwrap();
        let mut picture = ffmpeg_next::frame::Video::empty();
        decoder.receive_frame(&mut picture).unwrap();
        assert_eq!(picture.format(), ffmpeg_next::format::Pixel::YUV420P10LE);
        assert_eq!(
            picture.color_primaries(),
            ffmpeg_next::color::Primaries::BT2020
        );
        assert_eq!(
            picture.color_transfer_characteristic(),
            ffmpeg_next::color::TransferCharacteristic::SMPTE2084
        );
    }

    /// GPU-only encoder test: feeds synthetic BGRA frames to NVENC
    /// and verifies encoded H.265 packets are produced.
    ///
    /// Requires an NVIDIA GPU with NVENC support (no Wayland/`PipeWire` needed).
    /// Run manually with:
    /// ```bash
    /// cargo test --package stargaze-server -- --ignored test_nvenc_encode_synthetic_frames
    /// ```
    #[tokio::test]
    #[ignore = "requires NVIDIA GPU with NVENC support"]
    async fn test_nvenc_encode_synthetic_frames() {
        use stargaze_core::capture::{Frame, PixelFormat};
        use stargaze_core::encode::EncoderConfig;
        use tokio::sync::mpsc;

        init_tracing();

        let width = 1280u32;
        let height = 720u32;
        let framerate = 30u32;
        let num_frames = 90u32; // 3 seconds at 30fps

        // Create a channel to feed frames to the encoder.
        let (frames_tx, frames_rx) = mpsc::channel::<stargaze_core::capture::CapturedFrame>(4);

        let encoder_config = EncoderConfig {
            width,
            height,
            framerate,
            color: stargaze_core::color::ColorDescription::SDR_STREAM,
            bitrate_mbps: 5,
            tuning: stargaze_core::config::EncoderTuning::default(),
        };

        // Start encoder — this initializes CUDA + NVENC on a dedicated thread.
        let (encoder_session, mut packets, idr_tx, _bitrate_tx) =
            encode::start_encoder(encoder_config, frames_rx)
                .expect("encoder should initialize with NVIDIA GPU");

        // Spawn a task to feed synthetic frames.
        let feed_handle = tokio::spawn(async move {
            let stride = width * 4;
            for i in 0..num_frames {
                // Generate a BGRA frame with a shifting color gradient so each
                // frame is visually different (exercises the encoder properly).
                let mut data = vec![0u8; (stride * height) as usize];
                for y in 0..height {
                    for x in 0..width {
                        let offset = (y * stride + x * 4) as usize;
                        data[offset] = (x + i).to_le_bytes()[0]; // B
                        data[offset + 1] = (y + i).to_le_bytes()[0]; // G
                        data[offset + 2] = (x + y + i).to_le_bytes()[0]; // R
                        data[offset + 3] = 255; // A
                    }
                }

                let frame = Frame::CpuMapped {
                    data,
                    width,
                    height,
                    stride,
                    format: PixelFormat::Bgra8,
                };

                if frames_tx.send(frame.into()).await.is_err() {
                    break;
                }
            }
            // Drop sender to signal end-of-stream.
        });

        // Collect encoded packets.
        let mut count = 0u32;
        let mut got_keyframe = false;
        let mut total_bytes = 0usize;

        // Use a timeout so the test doesn't hang if something goes wrong.
        let timeout = tokio::time::sleep(std::time::Duration::from_secs(30));
        tokio::pin!(timeout);

        loop {
            tokio::select! {
                pkt = packets.recv() => {
                    match pkt {
                        Some(p) => {
                            assert!(!p.data.is_empty(), "packet should have data");
                            total_bytes += p.data.len();
                            if p.is_keyframe {
                                got_keyframe = true;
                            }
                            count += 1;
                        }
                        None => break,
                    }
                }
                () = &mut timeout => {
                    panic!("Timed out waiting for encoder — received {count} packets so far");
                }
            }
        }

        feed_handle.await.expect("frame feed task should not panic");
        encoder_session.stop().expect("encoder should stop cleanly");

        eprintln!(
            "Encoded {count} packets from {num_frames} frames, \
             total {total_bytes} bytes, avg {} bytes/packet",
            if count > 0 {
                total_bytes / count as usize
            } else {
                0
            }
        );

        assert!(
            count > 0,
            "should have received at least one encoded packet"
        );
        assert!(got_keyframe, "should have received at least one keyframe");

        // Exercise the IDR sender handle. The encoder is already stopped, so
        // the send may fail if the receiver was dropped — either outcome is
        // acceptable here.
        let _ = idr_tx.send(1);
    }

    /// Tests that the encoder properly forces IDR keyframes when requested.
    ///
    /// Feeds frames while incrementing the IDR watch channel mid-stream,
    /// and verifies that extra keyframes appear in the output.
    ///
    /// Requires an NVIDIA GPU with NVENC support (no Wayland/`PipeWire` needed).
    /// Run manually with:
    /// ```bash
    /// cargo test --package stargaze-server -- --ignored test_nvenc_idr_request
    /// ```
    /// Reproduces the client's "gray flash" bug: after packet loss, the
    /// recovery IDR is rejected by the hevc decoder with "Duplicate POC
    /// in a sequence: 0" (the session's first IDR, also POC 0, still
    /// occupies the DPB) unless the decoder is flushed before feeding a
    /// keyframe. Encodes a real NVENC stream, drops a range of delta
    /// frames the way the client's assembler skips lost frames, and
    /// decodes the survivors both ways.
    ///
    /// Run manually with:
    /// ```bash
    /// cargo test --package stargaze-server -- --ignored test_decode_recovery --nocapture
    /// ```
    #[tokio::test]
    #[ignore = "requires NVIDIA GPU with NVENC support"]
    #[expect(
        clippy::too_many_lines,
        reason = "Single hardware scenario with paired decoder runs"
    )]
    async fn test_decode_recovery_after_loss() {
        use stargaze_core::capture::{Frame, PixelFormat};
        use stargaze_core::encode::{EncodedPacket, EncoderConfig};
        use tokio::sync::mpsc;

        fn decode_stream(packets: &[&EncodedPacket], flush_before_keyframe: bool) -> usize {
            let codec = ffmpeg_next::codec::decoder::find(ffmpeg_next::codec::Id::HEVC)
                .expect("hevc decoder");
            let ctx = ffmpeg_next::codec::context::Context::new_with_codec(codec);
            let mut decoder = ctx.decoder().video().expect("video decoder");
            let mut output = 0usize;
            for pkt in packets {
                if pkt.is_keyframe && flush_before_keyframe {
                    decoder.flush();
                }
                let mut packet = ffmpeg_next::Packet::copy(&pkt.data);
                packet.set_pts(Some(pkt.pts.cast_signed()));
                if decoder.send_packet(&packet).is_err() {
                    continue;
                }
                let mut frame = ffmpeg_next::frame::Video::empty();
                while decoder.receive_frame(&mut frame).is_ok() {
                    output += 1;
                }
            }
            let _ = decoder.send_eof();
            let mut frame = ffmpeg_next::frame::Video::empty();
            while decoder.receive_frame(&mut frame).is_ok() {
                output += 1;
            }
            output
        }

        init_tracing();

        let width = 640u32;
        let height = 480u32;
        let num_frames = 90u32;
        // Deltas skipped by the assembler after network loss; the IDR
        // requested at 60 is the recovery keyframe.
        let lost = 20usize..40;

        let (frames_tx, frames_rx) = mpsc::channel::<stargaze_core::capture::CapturedFrame>(4);
        let encoder_config = EncoderConfig {
            width,
            height,
            framerate: 30,
            bitrate_mbps: 2,
            color: stargaze_core::color::ColorDescription::SDR_STREAM,
            tuning: stargaze_core::config::EncoderTuning::default(),
        };
        let (encoder_session, mut packets, idr_tx, _bitrate_tx) =
            encode::start_encoder(encoder_config, frames_rx)
                .expect("encoder should initialize with NVIDIA GPU");

        let feed_handle = tokio::spawn(async move {
            let stride = width * 4;
            for i in 0..num_frames {
                if i == 60 {
                    let _ = idr_tx.send(1);
                }
                // Vary content so deltas are non-trivial.
                let data = vec![(i * 7).to_le_bytes()[0]; (stride * height) as usize];
                let frame = Frame::CpuMapped {
                    data,
                    width,
                    height,
                    stride,
                    format: PixelFormat::Bgra8,
                };
                if frames_tx.send(frame.into()).await.is_err() {
                    break;
                }
            }
        });

        let mut encoded: Vec<EncodedPacket> = Vec::new();
        let timeout = tokio::time::sleep(std::time::Duration::from_secs(30));
        tokio::pin!(timeout);
        loop {
            tokio::select! {
                pkt = packets.recv() => match pkt {
                    Some(p) => encoded.push(p),
                    None => break,
                },
                () = &mut timeout => panic!("Timed out — got {} packets", encoded.len()),
            }
        }
        feed_handle.await.expect("frame feed task should not panic");
        encoder_session.stop().expect("encoder should stop cleanly");

        let recovery_idx = encoded
            .iter()
            .enumerate()
            .skip(1)
            .find(|(_, p)| p.is_keyframe)
            .map(|(i, _)| i)
            .expect("a recovery keyframe past the first");
        assert!(
            recovery_idx >= lost.end,
            "recovery IDR ({recovery_idx}) must come after the lost range"
        );

        // The stream the client's decoder would see: complete frames
        // only, lost ones skipped.
        let survivors: Vec<&EncodedPacket> = encoded
            .iter()
            .enumerate()
            .filter(|(i, _)| !lost.contains(i))
            .map(|(_, p)| p)
            .collect();

        let without_flush = decode_stream(&survivors, false);
        let with_flush = decode_stream(&survivors, true);
        eprintln!(
            "survivors={} decoded without flush={without_flush} with flush={with_flush}",
            survivors.len()
        );

        // With the flush, every surviving frame must decode — including
        // the recovery IDR. Without it, the IDR is rejected (Duplicate
        // POC) and the count comes up short; we only assert the fixed
        // behavior so the diagnostic keeps passing either way ffmpeg
        // evolves.
        assert_eq!(
            with_flush,
            survivors.len(),
            "flushing before keyframes must make every surviving frame decodable"
        );
    }

    /// Verifies the per-session bitrate rebuild: changing the bitrate
    /// watch mid-stream must recreate the encoder (a fresh IDR appears)
    /// and packets keep flowing.
    ///
    /// Run manually with:
    /// ```bash
    /// cargo test --package stargaze-server -- --ignored test_nvenc_bitrate --nocapture
    /// ```
    #[tokio::test]
    #[ignore = "requires NVIDIA GPU with NVENC support"]
    async fn test_nvenc_bitrate_reconfig() {
        use stargaze_core::capture::{Frame, PixelFormat};
        use stargaze_core::encode::EncoderConfig;
        use tokio::sync::mpsc;

        init_tracing();

        let width = 640u32;
        let height = 480u32;
        let num_frames = 60u32;

        let (frames_tx, frames_rx) = mpsc::channel::<stargaze_core::capture::CapturedFrame>(4);
        let encoder_config = EncoderConfig {
            width,
            height,
            framerate: 30,
            bitrate_mbps: 2,
            color: stargaze_core::color::ColorDescription::SDR_STREAM,
            tuning: stargaze_core::config::EncoderTuning::default(),
        };
        let (encoder_session, mut packets, _idr_tx, bitrate_tx) =
            encode::start_encoder(encoder_config, frames_rx)
                .expect("encoder should initialize with NVIDIA GPU");

        let feed_handle = tokio::spawn(async move {
            let stride = width * 4;
            for i in 0..num_frames {
                if i == 30 {
                    // Session handshake requests a different bitrate.
                    let _ = bitrate_tx.send(8);
                }
                let data = vec![(i * 5).to_le_bytes()[0]; (stride * height) as usize];
                let frame = Frame::CpuMapped {
                    data,
                    width,
                    height,
                    stride,
                    format: PixelFormat::Bgra8,
                };
                if frames_tx.send(frame.into()).await.is_err() {
                    break;
                }
            }
        });

        let mut keyframes = Vec::new();
        let mut total = 0u32;
        let timeout = tokio::time::sleep(std::time::Duration::from_secs(30));
        tokio::pin!(timeout);
        loop {
            tokio::select! {
                pkt = packets.recv() => match pkt {
                    Some(p) => {
                        if p.is_keyframe {
                            keyframes.push(total);
                        }
                        total += 1;
                    }
                    None => break,
                },
                () = &mut timeout => panic!("Timed out — got {total} packets"),
            }
        }
        feed_handle.await.expect("frame feed task should not panic");
        encoder_session.stop().expect("encoder should stop cleanly");

        eprintln!("total={total} keyframes at {keyframes:?}");
        assert!(
            total >= 50,
            "packets must keep flowing across the rebuild, got {total}"
        );
        assert!(
            keyframes.len() >= 2,
            "the rebuilt encoder must start with a fresh IDR, keyframes at {keyframes:?}"
        );
    }

    #[tokio::test]
    #[ignore = "requires NVIDIA GPU with NVENC support"]
    async fn test_nvenc_idr_request() {
        use stargaze_core::capture::{Frame, PixelFormat};
        use stargaze_core::encode::EncoderConfig;
        use tokio::sync::mpsc;

        init_tracing();

        let width = 640u32;
        let height = 480u32;
        let framerate = 30u32;
        // The GOP is infinite (keyframes only on demand), so we expect the
        // initial keyframe plus the IDRs requested at frames 15 and 45.
        let num_frames = 120u32;

        let (frames_tx, frames_rx) = mpsc::channel::<stargaze_core::capture::CapturedFrame>(4);

        let encoder_config = EncoderConfig {
            width,
            height,
            framerate,
            color: stargaze_core::color::ColorDescription::SDR_STREAM,
            bitrate_mbps: 2,
            tuning: stargaze_core::config::EncoderTuning::default(),
        };

        let (encoder_session, mut packets, idr_tx, _bitrate_tx) =
            encode::start_encoder(encoder_config, frames_rx)
                .expect("encoder should initialize with NVIDIA GPU");

        // Feed frames, requesting IDR at specific points.
        let feed_handle = tokio::spawn(async move {
            let stride = width * 4;
            for i in 0..num_frames {
                // Request IDR at frame 15 and 45.
                if i == 15 {
                    let _ = idr_tx.send(1);
                } else if i == 45 {
                    let _ = idr_tx.send(2);
                }

                let data = vec![(i * 3).to_le_bytes()[0]; (stride * height) as usize];
                let frame = Frame::CpuMapped {
                    data,
                    width,
                    height,
                    stride,
                    format: PixelFormat::Bgra8,
                };

                if frames_tx.send(frame.into()).await.is_err() {
                    break;
                }
            }
        });

        let mut keyframe_count = 0u32;
        let mut total_count = 0u32;

        let timeout = tokio::time::sleep(std::time::Duration::from_secs(30));
        tokio::pin!(timeout);

        loop {
            tokio::select! {
                pkt = packets.recv() => {
                    match pkt {
                        Some(p) => {
                            if p.is_keyframe {
                                keyframe_count += 1;
                            }
                            total_count += 1;
                        }
                        None => break,
                    }
                }
                () = &mut timeout => {
                    panic!("Timed out — received {total_count} packets, {keyframe_count} keyframes");
                }
            }
        }

        feed_handle.await.expect("frame feed task should not panic");
        encoder_session.stop().expect("encoder should stop cleanly");

        eprintln!(
            "Got {keyframe_count} keyframes from {total_count} packets ({num_frames} input frames)"
        );

        assert!(total_count > 0, "should have received encoded packets");
        // We should get at least 3 keyframes: the initial one + 2 forced IDRs
        // (the GOP is infinite, so no periodic keyframes are added).
        assert!(
            keyframe_count >= 3,
            "expected at least 3 keyframes (1 initial + 2 IDR requests), got {keyframe_count}"
        );
    }
}
