use serde::{Deserialize, Serialize};

/// Messages exchanged over the Relay WebSocket between Devices, Browsers, and the Relay.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum SignalMessage {
    /// Device authenticates with the relay on startup.
    DeviceRegister {
        device_id: String,
        device_name: String,
        device_token: String,
        capabilities: DeviceCapabilities,
    },
    /// Relay acknowledges registration (or rejects).
    DeviceRegistered {
        ok: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },
    /// Browser requests to connect to a device using an access token.
    BrowserJoin {
        device_id: String,
        access_token: String,
    },
    /// Relay informs browser of join status and ICE servers.
    BrowserJoined {
        ok: bool,
        session_id: String,
        #[serde(default)]
        ice_servers: Vec<IceServerConfig>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        capabilities: Option<DeviceCapabilities>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },
    /// Relay notifies device that a browser session wants to connect.
    SessionStart {
        session_id: String,
        ice_servers: Vec<IceServerConfig>,
    },
    /// Either peer ends a session.
    SessionEnd {
        session_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
    /// WebRTC SDP Offer (typically created by the Device agent).
    SdpOffer {
        session_id: String,
        sdp: String,
    },
    /// WebRTC SDP Answer (created by the Browser).
    SdpAnswer {
        session_id: String,
        sdp: String,
    },
    /// Trickle ICE candidate.
    IceCandidate {
        session_id: String,
        candidate: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        sdp_mid: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        sdp_mline_index: Option<u16>,
    },
    /// Keepalive ping/pong.
    Ping { ts_ms: u64 },
    Pong { ts_ms: u64 },
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DeviceCapabilities {
    pub arch: String,
    pub os: String,
    pub encoder: String,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub has_gui: bool,
    pub has_pty: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IceServerConfig {
    pub urls: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub username: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credential: Option<String>,
}

/// Low-latency input events sent from Browser -> Device over the `input` WebRTC DataChannel.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "t", rename_all = "snake_case")]
pub enum InputEvent {
    /// Absolute pointer position normalized to [0.0, 1.0].
    MouseAbs { x: f32, y: f32 },
    /// Relative pointer delta in pixels (for pointer-lock / gaming / CAD).
    MouseRel { dx: i32, dy: i32 },
    /// Mouse button press/release (0=left, 1=middle, 2=right).
    MouseBtn { button: u8, down: bool },
    /// Mouse wheel scroll.
    MouseWheel { dx: i32, dy: i32 },
    /// Keyboard event using W3C `KeyboardEvent.code` (e.g. "KeyA", "Enter", "ControlLeft").
    Key { code: String, down: bool },
    /// Request an immediate H.264 IDR keyframe from the encoder.
    RequestKeyframe,
    /// Latency probe echo.
    Ping { ts_ms: u64 },
    Pong { ts_ms: u64 },
}

/// Terminal control messages sent over the `terminal` WebRTC DataChannel.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "t", rename_all = "snake_case")]
pub enum TerminalControl {
    Resize { cols: u16, rows: u16 },
    Data { data: String },
}
