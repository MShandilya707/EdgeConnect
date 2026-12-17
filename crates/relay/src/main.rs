use std::{
    collections::HashMap,
    net::SocketAddr,
    path::PathBuf,
    sync::Arc,
};

use axum::{
    Json, Router,
    extract::{
        Query, State,
        ws::{Message, WebSocket, WebSocketUpgrade},
    },
    http::{HeaderMap, StatusCode},
    response::IntoResponse,
    routing::get,
};
use clap::Parser;
use edgeconnect_protocol::{DeviceCapabilities, IceServerConfig, SignalMessage};
use futures_util::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use subtle::ConstantTimeEq;
use tokio::sync::{RwLock, mpsc};
use tower_http::{cors::CorsLayer, services::ServeDir};
use tracing::{info, warn};
use uuid::Uuid;

#[derive(Parser, Debug)]
#[command(name = "edgeconnect-relay", about = "Signaling & token-auth relay for EdgeConnect")]
struct Args {
    /// Address to listen on
    #[arg(long, env = "EDGECONNECT_LISTEN", default_value = "0.0.0.0:8080")]
    listen: SocketAddr,

    /// Shared secret required for device agents to register
    #[arg(long, env = "EDGECONNECT_DEVICE_TOKEN")]
    device_token: String,

    /// Access token required for browsers to list/connect to devices
    #[arg(long, env = "EDGECONNECT_ACCESS_TOKEN")]
    access_token: String,

    /// STUN server URLs (comma-separated)
    #[arg(
        long,
        env = "EDGECONNECT_STUN_URLS",
        default_value = "stun:stun.l.google.com:19302"
    )]
    stun_urls: String,

    /// Optional TURN server URL (e.g. turn:relay.example.com:3478)
    #[arg(long, env = "EDGECONNECT_TURN_URL")]
    turn_url: Option<String>,

    /// Optional TURN username
    #[arg(long, env = "EDGECONNECT_TURN_USER")]
    turn_user: Option<String>,

    /// Optional TURN credential/password
    #[arg(long, env = "EDGECONNECT_TURN_PASS")]
    turn_pass: Option<String>,

    /// Optional directory containing built web client assets (e.g. ./web/dist)
    #[arg(long, env = "EDGECONNECT_STATIC_DIR")]
    static_dir: Option<PathBuf>,
}

type Tx = mpsc::UnboundedSender<Message>;

#[derive(Clone)]
struct ConnectedDevice {
    device_id: String,
    device_name: String,
    capabilities: DeviceCapabilities,
    tx: Tx,
}

#[derive(Clone)]
struct ActiveSession {
    device_id: String,
    browser_tx: Tx,
}

struct AppState {
    device_token: String,
    access_token: String,
    ice_servers: Vec<IceServerConfig>,
    devices: RwLock<HashMap<String, ConnectedDevice>>,
    sessions: RwLock<HashMap<String, ActiveSession>>,
}

impl AppState {
    fn verify_device_token(&self, candidate: &str) -> bool {
        constant_time_eq(self.device_token.as_bytes(), candidate.as_bytes())
    }

    fn verify_access_token(&self, candidate: &str) -> bool {
        constant_time_eq(self.access_token.as_bytes(), candidate.as_bytes())
    }
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.ct_eq(b).into()
}

#[derive(Serialize)]
struct DeviceSummary {
    device_id: String,
    device_name: String,
    capabilities: DeviceCapabilities,
}

#[derive(Deserialize)]
struct TokenQuery {
    token: Option<String>,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "edgeconnect_relay=info,tower_http=info".into()),
        )
        .init();

    let args = Args::parse();

    let mut ice_servers = vec![IceServerConfig {
        urls: args
            .stun_urls
            .split(',')
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect(),
        username: None,
        credential: None,
    }];

    if let Some(turn_url) = args.turn_url {
        ice_servers.push(IceServerConfig {
            urls: vec![turn_url],
            username: args.turn_user,
            credential: args.turn_pass,
        });
    }

    let state = Arc::new(AppState {
        device_token: args.device_token,
        access_token: args.access_token,
        ice_servers,
        devices: RwLock::new(HashMap::new()),
        sessions: RwLock::new(HashMap::new()),
    });

    let mut app = Router::new()
        .route("/healthz", get(healthz))
        .route("/api/devices", get(list_devices))
        .route("/ws/device", get(ws_device_handler))
        .route("/ws/browser", get(ws_browser_handler))
        .layer(CorsLayer::permissive())
        .with_state(state);

    if let Some(static_dir) = args.static_dir {
        info!(dir = %static_dir.display(), "Serving static web UI");
        app = app.fallback_service(ServeDir::new(static_dir));
    }

    info!(listen = %args.listen, "EdgeConnect Relay listening");
    let listener = tokio::net::TcpListener::bind(args.listen).await?;
    axum::serve(listener, app).await?;
    Ok(())
}

async fn healthz(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    let device_count = state.devices.read().await.len();
    let session_count = state.sessions.read().await.len();
    Json(serde_json::json!({
        "ok": true,
        "devices": device_count,
        "sessions": session_count,
    }))
}

async fn list_devices(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(query): Query<TokenQuery>,
) -> impl IntoResponse {
    let bearer = headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.strip_prefix("Bearer "));

    let token = bearer.or(query.token.as_deref()).unwrap_or("");
    if !state.verify_access_token(token) {
        return (
            StatusCode::UNAUTHORIZED,
            Json(serde_json::json!({ "error": "invalid access token" })),
        )
            .into_response();
    }

    let devices = state.devices.read().await;
    let list: Vec<DeviceSummary> = devices
        .values()
        .map(|d| DeviceSummary {
            device_id: d.device_id.clone(),
            device_name: d.device_name.clone(),
            capabilities: d.capabilities.clone(),
        })
        .collect();

    Json(list).into_response()
}

async fn ws_device_handler(
    ws: WebSocketUpgrade,
    State(state): State<Arc<AppState>>,
) -> impl IntoResponse {
    ws.on_upgrade(move |socket| handle_device_socket(socket, state))
}

async fn ws_browser_handler(
    ws: WebSocketUpgrade,
    State(state): State<Arc<AppState>>,
) -> impl IntoResponse {
    ws.on_upgrade(move |socket| handle_browser_socket(socket, state))
}

fn send_signal(tx: &Tx, msg: &SignalMessage) {
    if let Ok(json) = serde_json::to_string(msg) {
        let _ = tx.send(Message::Text(json.into()));
    }
}

async fn handle_device_socket(socket: WebSocket, state: Arc<AppState>) {
    let (mut ws_tx, mut ws_rx) = socket.split();
    let (tx, mut rx) = mpsc::unbounded_channel::<Message>();

    let writer = tokio::spawn(async move {
        while let Some(msg) = rx.recv().await {
            if ws_tx.send(msg).await.is_err() {
                break;
            }
        }
    });

    let mut registered_device_id: Option<String> = None;

    while let Some(Ok(frame)) = ws_rx.next().await {
        let text = match frame {
            Message::Text(t) => t,
            Message::Close(_) => break,
            _ => continue,
        };

        let msg: SignalMessage = match serde_json::from_str(&text) {
            Ok(m) => m,
            Err(e) => {
                warn!("Invalid signal message from device: {e}");
                continue;
            }
        };

        match msg {
            SignalMessage::DeviceRegister {
                device_id,
                device_name,
                device_token,
                capabilities,
            } => {
                if !state.verify_device_token(&device_token) {
                    warn!(device_id = %device_id, "Device registration rejected: invalid token");
                    send_signal(
                        &tx,
                        &SignalMessage::DeviceRegistered {
                            ok: false,
                            error: Some("invalid device token".into()),
                        },
                    );
                    break;
                }

                info!(device_id = %device_id, device_name = %device_name, encoder = %capabilities.encoder, "Device registered");
                state.devices.write().await.insert(
                    device_id.clone(),
                    ConnectedDevice {
                        device_id: device_id.clone(),
                        device_name,
                        capabilities,
                        tx: tx.clone(),
                    },
                );
                registered_device_id = Some(device_id);
                send_signal(
                    &tx,
                    &SignalMessage::DeviceRegistered {
                        ok: true,
                        error: None,
                    },
                );
            }
            SignalMessage::SdpOffer { ref session_id, .. }
            | SignalMessage::IceCandidate { ref session_id, .. }
            | SignalMessage::SessionEnd { ref session_id, .. } => {
                if registered_device_id.is_none() {
                    continue;
                }
                if let Some(session) = state.sessions.read().await.get(session_id) {
                    send_signal(&session.browser_tx, &msg);
                }
                if matches!(msg, SignalMessage::SessionEnd { .. }) {
                    state.sessions.write().await.remove(session_id);
                }
            }
            SignalMessage::Ping { ts_ms } => {
                send_signal(&tx, &SignalMessage::Pong { ts_ms });
            }
            _ => {}
        }
    }

    if let Some(device_id) = registered_device_id {
        info!(device_id = %device_id, "Device disconnected");
        state.devices.write().await.remove(&device_id);

        let mut sessions = state.sessions.write().await;
        let orphaned: Vec<String> = sessions
            .iter()
            .filter(|(_, s)| s.device_id == device_id)
            .map(|(id, _)| id.clone())
            .collect();
        for sid in orphaned {
            if let Some(s) = sessions.remove(&sid) {
                send_signal(
                    &s.browser_tx,
                    &SignalMessage::SessionEnd {
                        session_id: sid,
                        reason: Some("device disconnected".into()),
                    },
                );
            }
        }
    }

    writer.abort();
}

async fn handle_browser_socket(socket: WebSocket, state: Arc<AppState>) {
    let (mut ws_tx, mut ws_rx) = socket.split();
    let (tx, mut rx) = mpsc::unbounded_channel::<Message>();

    let writer = tokio::spawn(async move {
        while let Some(msg) = rx.recv().await {
            if ws_tx.send(msg).await.is_err() {
                break;
            }
        }
    });

    let mut active_session_id: Option<String> = None;

    while let Some(Ok(frame)) = ws_rx.next().await {
        let text = match frame {
            Message::Text(t) => t,
            Message::Close(_) => break,
            _ => continue,
        };

        let msg: SignalMessage = match serde_json::from_str(&text) {
            Ok(m) => m,
            Err(e) => {
                warn!("Invalid signal message from browser: {e}");
                continue;
            }
        };

        match msg {
            SignalMessage::BrowserJoin {
                device_id,
                access_token,
            } => {
                if !state.verify_access_token(&access_token) {
                    send_signal(
                        &tx,
                        &SignalMessage::BrowserJoined {
                            ok: false,
                            session_id: String::new(),
                            ice_servers: vec![],
                            capabilities: None,
                            error: Some("invalid access token".into()),
                        },
                    );
                    break;
                }

                let device = state.devices.read().await.get(&device_id).cloned();
                let Some(device) = device else {
                    send_signal(
                        &tx,
                        &SignalMessage::BrowserJoined {
                            ok: false,
                            session_id: String::new(),
                            ice_servers: vec![],
                            capabilities: None,
                            error: Some("device is offline or unknown".into()),
                        },
                    );
                    continue;
                };

                let session_id = Uuid::new_v4().to_string();
                state.sessions.write().await.insert(
                    session_id.clone(),
                    ActiveSession {
                        device_id: device_id.clone(),
                        browser_tx: tx.clone(),
                    },
                );
                active_session_id = Some(session_id.clone());

                info!(session_id = %session_id, device_id = %device_id, "Browser joined session");

                send_signal(
                    &tx,
                    &SignalMessage::BrowserJoined {
                        ok: true,
                        session_id: session_id.clone(),
                        ice_servers: state.ice_servers.clone(),
                        capabilities: Some(device.capabilities.clone()),
                        error: None,
                    },
                );

                send_signal(
                    &device.tx,
                    &SignalMessage::SessionStart {
                        session_id,
                        ice_servers: state.ice_servers.clone(),
                    },
                );
            }
            SignalMessage::SdpAnswer { ref session_id, .. }
            | SignalMessage::IceCandidate { ref session_id, .. }
            | SignalMessage::SessionEnd { ref session_id, .. } => {
                let device_tx = {
                    let sessions = state.sessions.read().await;
                    if let Some(s) = sessions.get(session_id) {
                        state
                            .devices
                            .read()
                            .await
                            .get(&s.device_id)
                            .map(|d| d.tx.clone())
                    } else {
                        None
                    }
                };

                if let Some(d_tx) = device_tx {
                    send_signal(&d_tx, &msg);
                }

                if matches!(msg, SignalMessage::SessionEnd { .. }) {
                    state.sessions.write().await.remove(session_id);
                }
            }
            SignalMessage::Ping { ts_ms } => {
                send_signal(&tx, &SignalMessage::Pong { ts_ms });
            }
            _ => {}
        }
    }

    if let Some(session_id) = active_session_id
        && let Some(session) = state.sessions.write().await.remove(&session_id)
        && let Some(device) = state.devices.read().await.get(&session.device_id)
    {
        send_signal(
            &device.tx,
            &SignalMessage::SessionEnd {
                session_id,
                reason: Some("browser disconnected".into()),
            },
        );
    }

    writer.abort();
}
