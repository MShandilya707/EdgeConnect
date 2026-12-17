use std::sync::Arc;

use edgeconnect_protocol::{IceServerConfig, InputEvent, SignalMessage};
use tokio::sync::{Mutex, mpsc, watch};
use tracing::{error, info, warn};
use webrtc::{
    api::{
        APIBuilder,
        interceptor_registry::register_default_interceptors,
        media_engine::{MIME_TYPE_H264, MediaEngine},
    },
    data_channel::data_channel_init::RTCDataChannelInit,
    ice_transport::{
        ice_candidate::{RTCIceCandidate, RTCIceCandidateInit},
        ice_server::RTCIceServer,
    },
    peer_connection::{
        RTCPeerConnection,
        configuration::RTCConfiguration,
        peer_connection_state::RTCPeerConnectionState,
        sdp::session_description::RTCSessionDescription,
    },
    rtp_transceiver::rtp_codec::RTCRtpCodecCapability,
    track::track_local::track_local_static_rtp::TrackLocalStaticRTP,
};

use crate::{
    capture::{CaptureConfig, run_rtp_pipeline},
    input::InputInjector,
    terminal::attach_pty_channel,
};

pub struct PeerSession {
    pub pc: Arc<RTCPeerConnection>,
    pub shutdown_tx: watch::Sender<bool>,
}

pub async fn start_peer_session(
    session_id: String,
    ice_servers: Vec<IceServerConfig>,
    capture_cfg: CaptureConfig,
    signal_tx: mpsc::UnboundedSender<SignalMessage>,
) -> anyhow::Result<PeerSession> {
    let mut media_engine = MediaEngine::default();
    media_engine.register_default_codecs()?;

    let mut registry = webrtc::interceptor::registry::Registry::new();
    registry = register_default_interceptors(registry, &mut media_engine)?;

    let api = APIBuilder::new()
        .with_media_engine(media_engine)
        .with_interceptor_registry(registry)
        .build();

    let rtc_ice_servers: Vec<RTCIceServer> = ice_servers
        .into_iter()
        .map(|s| RTCIceServer {
            urls: s.urls,
            username: s.username.unwrap_or_default(),
            credential: s.credential.unwrap_or_default(),
            ..Default::default()
        })
        .collect();

    let config = RTCConfiguration {
        ice_servers: rtc_ice_servers,
        ..Default::default()
    };

    let pc = Arc::new(api.new_peer_connection(config).await?);

    // Video track (H.264 RTP)
    let video_track = Arc::new(TrackLocalStaticRTP::new(
        RTCRtpCodecCapability {
            mime_type: MIME_TYPE_H264.to_owned(),
            clock_rate: 90000,
            sdp_fmtp_line: "level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42e01f"
                .to_owned(),
            ..Default::default()
        },
        "video".to_owned(),
        "edgeconnect-screen".to_owned(),
    ));
    pc.add_track(Arc::clone(&video_track) as Arc<_>).await?;

    // Input DataChannel (ordered=false, max_retransmits=0 for lowest-latency mouse/key)
    let input_dc = pc
        .create_data_channel(
            "input",
            Some(RTCDataChannelInit {
                ordered: Some(false),
                max_retransmits: Some(0),
                ..Default::default()
            }),
        )
        .await?;

    let injector = Arc::new(Mutex::new(
        InputInjector::new(&capture_cfg.display, capture_cfg.width, capture_cfg.height).await,
    ));

    let input_dc_clone = Arc::clone(&input_dc);
    input_dc.on_message(Box::new(move |msg| {
        let injector = Arc::clone(&injector);
        let dc = Arc::clone(&input_dc_clone);
        Box::pin(async move {
            let Ok(text) = std::str::from_utf8(&msg.data) else {
                return;
            };
            let Ok(ev) = serde_json::from_str::<InputEvent>(text) else {
                return;
            };
            if let InputEvent::Ping { ts_ms } = ev {
                if let Ok(pong) = serde_json::to_string(&InputEvent::Pong { ts_ms }) {
                    let _ = dc.send_text(pong).await;
                }
                return;
            }
            injector.lock().await.handle_event(&ev).await;
        })
    }));

    // Terminal PTY DataChannel (reliable, ordered)
    let term_dc = pc.create_data_channel("terminal", None).await?;
    attach_pty_channel(term_dc);

    // Trickle ICE candidates -> Relay
    let sid_ice = session_id.clone();
    let tx_ice = signal_tx.clone();
    pc.on_ice_candidate(Box::new(move |candidate: Option<RTCIceCandidate>| {
        let sid = sid_ice.clone();
        let tx = tx_ice.clone();
        Box::pin(async move {
            if let Some(c) = candidate
                && let Ok(json) = c.to_json()
            {
                let _ = tx.send(SignalMessage::IceCandidate {
                    session_id: sid,
                    candidate: json.candidate,
                    sdp_mid: json.sdp_mid,
                    sdp_mline_index: json.sdp_mline_index,
                });
            }
        })
    }));

    let (shutdown_tx, shutdown_rx) = watch::channel(false);

    // Peer connection state lifecycle
    let sid_state = session_id.clone();
    let shutdown_state = shutdown_tx.clone();
    pc.on_peer_connection_state_change(Box::new(move |state: RTCPeerConnectionState| {
        info!(session_id = %sid_state, state = %state, "WebRTC peer state changed");
        if matches!(
            state,
            RTCPeerConnectionState::Failed
                | RTCPeerConnectionState::Closed
                | RTCPeerConnectionState::Disconnected
        ) {
            let _ = shutdown_state.send(true);
        }
        Box::pin(async {})
    }));

    // Start RTP capture & forwarding
    tokio::spawn(async move {
        if let Err(e) = run_rtp_pipeline(capture_cfg, video_track, shutdown_rx).await {
            error!("Capture pipeline error: {e}");
        }
    });

    // Create and send SDP Offer
    let offer = pc.create_offer(None).await?;
    pc.set_local_description(offer.clone()).await?;

    let _ = signal_tx.send(SignalMessage::SdpOffer {
        session_id,
        sdp: offer.sdp,
    });

    Ok(PeerSession { pc, shutdown_tx })
}

pub async fn apply_sdp_answer(pc: &RTCPeerConnection, sdp: String) -> anyhow::Result<()> {
    let answer = RTCSessionDescription::answer(sdp)?;
    pc.set_remote_description(answer).await?;
    Ok(())
}

pub async fn apply_ice_candidate(
    pc: &RTCPeerConnection,
    candidate: String,
    sdp_mid: Option<String>,
    sdp_mline_index: Option<u16>,
) {
    let init = RTCIceCandidateInit {
        candidate,
        sdp_mid,
        sdp_mline_index,
        username_fragment: None,
    };
    if let Err(e) = pc.add_ice_candidate(init).await {
        warn!("Failed to add remote ICE candidate: {e}");
    }
}
