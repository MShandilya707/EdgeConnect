mod auth;

use std::{
    collections::HashMap,
    net::SocketAddr,
    path::PathBuf,
    sync::Arc,
    time::Duration,
};

use auth::{AuthConfig, AuthRateLimiter, sha256_hex};
use axum::{
    Json, Router,
    extract::{
        ConnectInfo, Query, State,
        ws::{Message, WebSocket, WebSocketUpgrade},
    },
    http::{HeaderMap, HeaderValue, Method, StatusCode},
    response::IntoResponse,
    routing::{get, post},
};
use clap::Parser;
use edgeconnect_protocol::{DeviceCapabilities, IceServerConfig, SignalMessage};
use futures_util::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use tokio::sync::{RwLock, mpsc};
use tower_http::{
    cors::{AllowOrigin, CorsLayer},
    services::ServeDir,
};
use tracing::{info, warn};
use uuid::Uuid;

#[derive(Parser, Debug)]
#[command(name = "edgeconnect-relay", about = "Signaling & token-auth relay for EdgeConnect")]
struct Args {
    /// Print the SHA-256 hex hash of a device token (for --devices-file) and exit
    #[arg(long)]
    hash_token: Option<String>,

    /// Address to listen on
    #[arg(long, env = "EDGECONNECT_LISTEN", default_value = "0.0.0.0:8080")]
    listen: SocketAddr,

    /// Path to JSON file mapping device_id -> sha256_hex(token)
    #[arg(long, env = "EDGECONNECT_DEVICES_FILE")]
    devices_file: Option<PathBuf>,

    /// Optional shared fallback secret for unlisted device agents
    #[arg(long, env = "EDGECONNECT_DEVICE_TOKEN")]
    device_token: Option<String>,

    /// Master access token used to obtain browser session tokens
    #[arg(long, env = "EDGECONNECT_ACCESS_TOKEN")]
    access_token: Option<String>,

    /// HMAC secret for signing browser session tokens (random ephemeral if omitted)
    #[arg(long, env = "EDGECONNECT_SESSION_SECRET")]
    session_secret: Option<String>,

    /// Browser session token lifetime in seconds
    #[arg(long, env = "EDGECONNECT_SESSION_TTL_SECS", default_value_t = 3600)]
    session_ttl_secs: u64,

    /// Comma-separated allowed CORS origins (e.g. https://edge.example.com). Empty = same-origin + localhost dev.
    #[arg(long, env = "EDGECONNECT_ALLOWED_ORIGINS", default_value = "http://127.0.0.1:5173,http://localhost:5173")]
    allowed_origins: String,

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
    auth: AuthConfig,
    rate_limiter: AuthRateLimiter,
    ice_servers: Vec<IceServerConfig>,
    devices: RwLock<HashMap<String, ConnectedDevice>>,
    sessions: RwLock<HashMap<String, ActiveSession>>,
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

#[derive(Deserialize)]
struct LoginRequest {
    access_token: String,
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

    if let Some(raw_token) = args.hash_token {
        println!("{}", sha256_hex(&raw_token));
        return Ok(());
    }

    let access_token = args
        .access_token
        .ok_or_else(|| anyhow::anyhow!("--access-token (or EDGECONNECT_ACCESS_TOKEN) is required"))?;

    let device_hashes = match &args.devices_file {
        Some(path) => AuthConfig::load_device_hashes(path)?,
        None => HashMap::new(),
    };

    if device_hashes.is_empty() && args.device_token.is_none() {
        anyhow::bail!("Provide --devices-file and/or --device-token so devices can authenticate");
    }

    let session_secret = match args.session_secret {
        Some(s) => s.into_bytes(),
        None => format!("{}{}", Uuid::new_v4(), Uuid::new_v4()).into_bytes(),
    };

    let auth = AuthConfig {
        device_hashes,
        fallback_device_token: args.device_token,
        access_token,
        session_secret,
        session_ttl_secs: args.session_ttl_secs,
    };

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

    let cors = build_cors_layer(&args.allowed_origins);

    let state = Arc::new(AppState {
        auth,
        rate_limiter: AuthRateLimiter::new(10, Duration::from_secs(300)),
        ice_servers,
        devices: RwLock::new(HashMap::new()),
        sessions: RwLock::new(HashMap::new()),
    });

    let mut app = Router::new()
        .route("/healthz", get(healthz))
        .route("/api/auth/login", post(login))
        .route("/api/devices", get(list_devices))
        .route("/ws/device", get(ws_device_handler))
        .route("/ws/browser", get(ws_browser_handler))
        .layer(cors)
        .with_state(state);

    if let Some(static_dir) = args.static_dir {
        info!(dir = %static_dir.display(), "Serving static web UI");
        app = app.fallback_service(ServeDir::new(static_dir));
    }

    info!(listen = %args.listen, "EdgeConnect Relay listening");
    let listener = tokio::net::TcpListener::bind(args.listen).await?;
    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .await?;
    Ok(())
}

fn build_cors_layer(origins_csv: &str) -> CorsLayer {
    let origins: Vec<HeaderValue> = origins_csv
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .filter_map(|s| HeaderValue::from_str(s).ok())
        .collect();

    let layer = CorsLayer::new()
        .allow_methods([Method::GET, Method::POST])
        .allow_headers([axum::http::header::AUTHORIZATION, axum::http::header::CONTENT_TYPE]);

    if origins.is_empty() {
        layer
    } else {
        layer.allow_origin(AllowOrigin::list(origins))
    }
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

async fn login(
    State(state): State<Arc<AppState>>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    Json(body): Json<LoginRequest>,
) -> impl IntoResponse {
    let ip = addr.ip();
    if state.rate_limiter.is_blocked(ip) {
        return (
            StatusCode::TOO_MANY_REQUESTS,
            Json(serde_json::json!({ "error": "too many failed auth attempts; try again later" })),
        )
            .into_response();
    }

    if !state.auth.verify_access_token(&body.access_token) {
        state.rate_limiter.record_failure(ip);
        warn!(%ip, "Rejected login attempt");
        return (
            StatusCode::UNAUTHORIZED,
            Json(serde_json::json!({ "error": "invalid access token" })),
        )
            .into_response();
    }

    state.rate_limiter.clear(ip);
    match state.auth.issue_session_token("browser") {
        Ok((session_token, expires_at)) => Json(serde_json::json!({
            "session_token": session_token,
            "expires_at": expires_at,
        }))
        .into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({ "error": e.to_string() })),
        )
            .into_response(),
    }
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
    if !state.auth.verify_browser_credential(token) {
        return (
            StatusCode::UNAUTHORIZED,
            Json(serde_json::json!({ "error": "invalid or expired session token" })),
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
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    State(state): State<Arc<AppState>>,
) -> impl IntoResponse {
    ws.on_upgrade(move |socket| handle_browser_socket(socket, addr, state))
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
                if !state.auth.verify_device(&device_id, &device_token) {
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

async fn handle_browser_socket(socket: WebSocket, addr: SocketAddr, state: Arc<AppState>) {
    let (mut ws_tx, mut ws_rx) = socket.split();
    let (tx, mut rx) = mpsc::unbounded_channel::<Message>();
    let ip = addr.ip();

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
                if state.rate_limiter.is_blocked(ip) {
                    send_signal(
                        &tx,
                        &SignalMessage::BrowserJoined {
                            ok: false,
                            session_id: String::new(),
                            ice_servers: vec![],
                            capabilities: None,
                            error: Some("too many failed auth attempts".into()),
                        },
                    );
                    break;
                }

                if !state.auth.verify_browser_credential(&access_token) {
                    state.rate_limiter.record_failure(ip);
                    send_signal(
                        &tx,
                        &SignalMessage::BrowserJoined {
                            ok: false,
                            session_id: String::new(),
                            ice_servers: vec![],
                            capabilities: None,
                            error: Some("invalid or expired session token".into()),
                        },
                    );
                    break;
                }
                state.rate_limiter.clear(ip);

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
