mod capture;
mod input;
mod peer;
mod terminal;

use std::{collections::HashMap, sync::Arc};

use clap::Parser;
use edgeconnect_protocol::{DeviceCapabilities, SignalMessage};
use futures_util::{SinkExt, StreamExt};
use tokio::sync::{RwLock, mpsc};
use tokio_tungstenite::{connect_async, tungstenite::Message};
use tracing::{error, info, warn};
use uuid::Uuid;

use crate::{
    capture::{CaptureConfig, EncoderKind, detect_encoder, ensure_virtual_display},
    peer::{PeerSession, apply_ice_candidate, apply_sdp_answer, start_peer_session},
};

#[derive(Parser, Debug)]
#[command(name = "edgeconnect-agent", about = "Headless Ubuntu / Jetson WebRTC agent")]
struct Args {
    /// Relay WebSocket URL (e.g. wss://relay.example.com/ws/device)
    #[arg(long, env = "EDGECONNECT_RELAY_URL", default_value = "ws://127.0.0.1:8080/ws/device")]
    relay_url: String,

    /// Shared device registration token matching the relay
    #[arg(long, env = "EDGECONNECT_DEVICE_TOKEN")]
    device_token: String,

    /// Unique device ID (defaults to hostname)
    #[arg(long, env = "EDGECONNECT_DEVICE_ID")]
    device_id: Option<String>,

    /// Human-friendly device name
    #[arg(long, env = "EDGECONNECT_DEVICE_NAME")]
    device_name: Option<String>,

    /// X11 display to capture
    #[arg(long, env = "DISPLAY", default_value = ":0")]
    display: String,

    /// Start a headless Xvfb virtual display if needed
    #[arg(long, env = "EDGECONNECT_VIRTUAL_DISPLAY", default_value_t = false)]
    virtual_display: bool,

    /// Capture width
    #[arg(long, env = "EDGECONNECT_WIDTH", default_value_t = 1280)]
    width: u32,

    /// Capture height
    #[arg(long, env = "EDGECONNECT_HEIGHT", default_value_t = 720)]
    height: u32,

    /// Target FPS
    #[arg(long, env = "EDGECONNECT_FPS", default_value_t = 60)]
    fps: u32,

    /// Video bitrate in kbps
    #[arg(long, env = "EDGECONNECT_BITRATE_KBPS", default_value_t = 4000)]
    bitrate_kbps: u32,

    /// Encoder override: auto | jetson | vaapi | x264 | ffmpeg | none
    #[arg(long, env = "EDGECONNECT_ENCODER", default_value = "auto")]
    encoder: String,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "edgeconnect_agent=info".into()),
        )
        .init();

    let args = Args::parse();

    let host = hostname::get()
        .ok()
        .and_then(|s| s.into_string().ok())
        .unwrap_or_else(|| format!("edge-{}", &Uuid::new_v4().to_string()[..8]));

    let device_id = args.device_id.unwrap_or_else(|| host.clone());
    let device_name = args.device_name.unwrap_or(host);

    let _xvfb = if args.virtual_display {
        ensure_virtual_display(&args.display, args.width, args.height).await
    } else {
        None
    };

    let encoder = match EncoderKind::from_cli(&args.encoder) {
        Some(e) => e,
        None => detect_encoder().await,
    };

    let capture_cfg = CaptureConfig {
        width: args.width,
        height: args.height,
        fps: args.fps,
        bitrate_kbps: args.bitrate_kbps,
        display: args.display.clone(),
        encoder,
    };

    let capabilities = DeviceCapabilities {
        arch: std::env::consts::ARCH.to_string(),
        os: std::env::consts::OS.to_string(),
        encoder: encoder.as_str().to_string(),
        width: args.width,
        height: args.height,
        fps: args.fps,
        has_gui: encoder != EncoderKind::None,
        has_pty: true,
    };

    info!(
        device_id = %device_id,
        encoder = %capabilities.encoder,
        relay = %args.relay_url,
        "Starting EdgeConnect Agent"
    );

    let mut backoff_secs = 1u64;
    loop {
        match run_relay_loop(
            &args.relay_url,
            &device_id,
            &device_name,
            &args.device_token,
            &capabilities,
            &capture_cfg,
        )
        .await
        {
            Ok(()) => {
                backoff_secs = 1;
                warn!("Relay connection closed; reconnecting in {backoff_secs}s...");
            }
            Err(e) => {
                error!("Relay connection error: {e}; retrying in {backoff_secs}s...");
            }
        }
        tokio::time::sleep(std::time::Duration::from_secs(backoff_secs)).await;
        backoff_secs = (backoff_secs * 2).min(30);
    }
}

async fn run_relay_loop(
    relay_url: &str,
    device_id: &str,
    device_name: &str,
    device_token: &str,
    capabilities: &DeviceCapabilities,
    capture_cfg: &CaptureConfig,
) -> anyhow::Result<()> {
    let (ws_stream, _) = connect_async(relay_url).await?;
    let (mut ws_tx, mut ws_rx) = ws_stream.split();

    let (sig_tx, mut sig_rx) = mpsc::unbounded_channel::<SignalMessage>();
    let sessions: Arc<RwLock<HashMap<String, PeerSession>>> =
        Arc::new(RwLock::new(HashMap::new()));

    // Register immediately
    sig_tx.send(SignalMessage::DeviceRegister {
        device_id: device_id.to_string(),
        device_name: device_name.to_string(),
        device_token: device_token.to_string(),
        capabilities: capabilities.clone(),
    })?;

    let writer = tokio::spawn(async move {
        while let Some(msg) = sig_rx.recv().await {
            if let Ok(json) = serde_json::to_string(&msg)
                && ws_tx.send(Message::Text(json.into())).await.is_err()
            {
                break;
            }
        }
    });

    while let Some(frame) = ws_rx.next().await {
        let frame = frame?;
        let Message::Text(text) = frame else {
            if matches!(frame, Message::Close(_)) {
                break;
            }
            continue;
        };

        let msg: SignalMessage = match serde_json::from_str(&text) {
            Ok(m) => m,
            Err(e) => {
                warn!("Invalid signal JSON: {e}");
                continue;
            }
        };

        match msg {
            SignalMessage::DeviceRegistered { ok, error } => {
                if !ok {
                    anyhow::bail!("registration rejected: {}", error.unwrap_or_default());
                }
                info!("Registered with relay");
            }
            SignalMessage::SessionStart {
                session_id,
                ice_servers,
            } => {
                info!(session_id = %session_id, "Starting WebRTC session");
                match start_peer_session(
                    session_id.clone(),
                    ice_servers,
                    capture_cfg.clone(),
                    sig_tx.clone(),
                )
                .await
                {
                    Ok(peer) => {
                        sessions.write().await.insert(session_id, peer);
                    }
                    Err(e) => {
                        error!(session_id = %session_id, "Failed to start WebRTC session: {e}");
                        let _ = sig_tx.send(SignalMessage::SessionEnd {
                            session_id,
                            reason: Some(e.to_string()),
                        });
                    }
                }
            }
            SignalMessage::SdpAnswer { session_id, sdp } => {
                if let Some(peer) = sessions.read().await.get(&session_id)
                    && let Err(e) = apply_sdp_answer(&peer.pc, sdp).await
                {
                    warn!(session_id = %session_id, "Failed to set SDP answer: {e}");
                }
            }
            SignalMessage::IceCandidate {
                session_id,
                candidate,
                sdp_mid,
                sdp_mline_index,
            } => {
                if let Some(peer) = sessions.read().await.get(&session_id) {
                    apply_ice_candidate(&peer.pc, candidate, sdp_mid, sdp_mline_index).await;
                }
            }
            SignalMessage::SessionEnd { session_id, reason } => {
                info!(session_id = %session_id, ?reason, "Ending WebRTC session");
                if let Some(peer) = sessions.write().await.remove(&session_id) {
                    let _ = peer.shutdown_tx.send(true);
                    let _ = peer.pc.close().await;
                }
            }
            _ => {}
        }
    }

    // Cleanup all active sessions on disconnect
    for (_, peer) in sessions.write().await.drain() {
        let _ = peer.shutdown_tx.send(true);
        let _ = peer.pc.close().await;
    }
    writer.abort();
    Ok(())
}
