use std::process::Stdio;
use tokio::{
    net::UdpSocket,
    process::{Child, Command},
    sync::watch,
};
use tracing::{error, info, warn};
use webrtc::track::track_local::{
    TrackLocalWriter, track_local_static_rtp::TrackLocalStaticRTP,
};
use std::sync::Arc;

#[derive(Debug, Clone)]
pub struct CaptureConfig {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub bitrate_kbps: u32,
    pub display: String,
    pub encoder: EncoderKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EncoderKind {
    JetsonNvenc,
    Vaapi,
    X264,
    FfmpegX264,
    None,
}

impl EncoderKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::JetsonNvenc => "nvv4l2h264enc",
            Self::Vaapi => "vaapih264enc",
            Self::X264 => "x264enc",
            Self::FfmpegX264 => "ffmpeg-libx264",
            Self::None => "none",
        }
    }

    pub fn from_cli(s: &str) -> Option<Self> {
        match s.to_lowercase().as_str() {
            "auto" => None,
            "jetson" | "nvenc" | "nvv4l2h264enc" => Some(Self::JetsonNvenc),
            "vaapi" | "vaapih264enc" => Some(Self::Vaapi),
            "x264" | "x264enc" => Some(Self::X264),
            "ffmpeg" => Some(Self::FfmpegX264),
            "none" => Some(Self::None),
            _ => None,
        }
    }
}

/// Probe GStreamer / FFmpeg on the host to pick the lowest-latency encoder available.
pub async fn detect_encoder() -> EncoderKind {
    if has_gst_element("nvv4l2h264enc").await {
        return EncoderKind::JetsonNvenc;
    }
    if has_gst_element("vaapih264enc").await {
        return EncoderKind::Vaapi;
    }
    if has_gst_element("x264enc").await {
        return EncoderKind::X264;
    }
    if command_exists("ffmpeg").await {
        return EncoderKind::FfmpegX264;
    }
    EncoderKind::None
}

async fn has_gst_element(element: &str) -> bool {
    Command::new("gst-inspect-1.0")
        .arg(element)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .await
        .map(|s| s.success())
        .unwrap_or(false)
}

pub async fn command_exists(bin: &str) -> bool {
    Command::new("which")
        .arg(bin)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .await
        .map(|s| s.success())
        .unwrap_or(false)
}

/// Optionally starts Xvfb for headless systems without a physical monitor.
pub async fn ensure_virtual_display(x_display: &str, width: u32, height: u32) -> Option<Child> {
    if !command_exists("Xvfb").await {
        warn!("Xvfb not found; cannot auto-start virtual display");
        return None;
    }
    info!(x_display = %x_display, width, height, "Starting headless Xvfb virtual display");
    let screen = format!("{width}x{height}x24");
    match Command::new("Xvfb")
        .args([x_display, "-screen", "0", &screen, "-ac", "+extension", "RANDR"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
    {
        Ok(child) => {
            tokio::time::sleep(std::time::Duration::from_millis(400)).await;
            Some(child)
        }
        Err(e) => {
            error!("Failed to spawn Xvfb: {e}");
            None
        }
    }
}

/// Starts the video capture + hardware/software H.264 encoder pipeline and forwards RTP packets
/// straight into the WebRTC video track until `shutdown` fires.
pub async fn run_rtp_pipeline(
    cfg: CaptureConfig,
    track: Arc<TrackLocalStaticRTP>,
    mut shutdown: watch::Receiver<bool>,
) -> anyhow::Result<()> {
    if cfg.encoder == EncoderKind::None {
        warn!("No video encoder available; running in terminal-only mode");
        let _ = shutdown.changed().await;
        return Ok(());
    }

    let udp = UdpSocket::bind("127.0.0.1:0").await?;
    let port = udp.local_addr()?.port();
    info!(encoder = cfg.encoder.as_str(), port, x_display = %cfg.display, "Starting RTP capture pipeline");

    let mut child = spawn_encoder_process(&cfg, port)?;
    let mut buf = vec![0u8; 2048];

    loop {
        tokio::select! {
            _ = shutdown.changed() => {
                if *shutdown.borrow() {
                    break;
                }
            }
            recv = udp.recv(&mut buf) => {
                match recv {
                    Ok(n) if n > 0 => {
                        if let Err(e) = track.write(&buf[..n]).await {
                            // Data/track closed or peer disconnected
                            warn!("RTP track write ended: {e}");
                            break;
                        }
                    }
                    Ok(_) => {}
                    Err(e) => {
                        error!("UDP RTP recv error: {e}");
                        break;
                    }
                }
            }
        }
    }

    let _ = child.kill().await;
    Ok(())
}

fn spawn_encoder_process(cfg: &CaptureConfig, rtp_port: u16) -> anyhow::Result<Child> {
    let bitrate_bps = cfg.bitrate_kbps * 1000;

    if cfg.encoder == EncoderKind::FfmpegX264 {
        let video_size = format!("{}x{}", cfg.width, cfg.height);
        let rtp_url = format!("rtp://127.0.0.1:{rtp_port}?pkt_size=1200");
        let child = Command::new("ffmpeg")
            .env("DISPLAY", &cfg.display)
            .args([
                "-f", "x11grab",
                "-framerate", &cfg.fps.to_string(),
                "-video_size", &video_size,
                "-i", &cfg.display,
                "-c:v", "libx264",
                "-tune", "zerolatency",
                "-preset", "ultrafast",
                "-profile:v", "baseline",
                "-g", &cfg.fps.to_string(),
                "-b:v", &format!("{}k", cfg.bitrate_kbps),
                "-maxrate", &format!("{}k", cfg.bitrate_kbps),
                "-bufsize", &format!("{}k", cfg.bitrate_kbps / 2),
                "-pix_fmt", "yuv420p",
                "-f", "rtp",
                "-payload_type", "96",
                &rtp_url,
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()?;
        return Ok(child);
    }

    let caps = format!(
        "video/x-raw,framerate={}/1,width={},height={}",
        cfg.fps, cfg.width, cfg.height
    );

    let mut args: Vec<String> = vec![
        "-q".into(),
        "ximagesrc".into(),
        "use-damage=0".into(),
        "show-pointer=true".into(),
        "!".into(),
        caps,
        "!".into(),
        "videoconvert".into(),
        "!".into(),
    ];

    match cfg.encoder {
        EncoderKind::JetsonNvenc => {
            args.extend([
                "nvvidconv".into(),
                "!".into(),
                "video/x-raw(memory:NVMM),format=NV12".into(),
                "!".into(),
                "nvv4l2h264enc".into(),
                "preset-level=1".into(),
                "insert-sps-pps=true".into(),
                "maxperf-enable=true".into(),
                format!("bitrate={bitrate_bps}"),
                format!("idrinterval={}", cfg.fps),
                "!".into(),
            ]);
        }
        EncoderKind::Vaapi => {
            args.extend([
                "vaapih264enc".into(),
                "rate-control=cbr".into(),
                format!("bitrate={}", cfg.bitrate_kbps),
                format!("keyframe-period={}", cfg.fps),
                "!".into(),
            ]);
        }
        EncoderKind::X264 => {
            args.extend([
                "video/x-raw,format=I420".into(),
                "!".into(),
                "x264enc".into(),
                "tune=zerolatency".into(),
                "speed-preset=ultrafast".into(),
                "bframes=0".into(),
                format!("bitrate={}", cfg.bitrate_kbps),
                format!("key-int-max={}", cfg.fps),
                "!".into(),
            ]);
        }
        EncoderKind::FfmpegX264 | EncoderKind::None => unreachable!(),
    }

    args.extend([
        "h264parse".into(),
        "config-interval=1".into(),
        "!".into(),
        "rtph264pay".into(),
        "pt=96".into(),
        "mtu=1200".into(),
        "config-interval=1".into(),
        "!".into(),
        "udpsink".into(),
        "host=127.0.0.1".into(),
        format!("port={rtp_port}"),
        "sync=false".into(),
    ]);

    let child = Command::new("gst-launch-1.0")
        .env("DISPLAY", &cfg.display)
        .args(&args)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()?;

    Ok(child)
}
