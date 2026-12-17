# EdgeConnect

Low-latency, open-source browser remote control (WebRTC GUI + PTY Terminal) for **NVIDIA Jetson** and **headless Ubuntu** systems—inspired by Raspberry Pi Connect.

## Architecture

1. **`edgeconnect-relay` (`crates/relay`)**: Self-hosted signaling, token-auth, and static web server (`axum`). Devices maintain an outbound WebSocket to the relay so they work behind NAT without port forwarding.
2. **`edgeconnect-agent` (`crates/agent`)**: Runs on the Jetson or headless Ubuntu host (`webrtc-rs`).
   - **Auto-detects lowest-latency H.264 encoder**: Jetson NVENC (`nvv4l2h264enc`) → VAAPI (`vaapih264enc`) → `x264enc` (`tune=zerolatency`) → `ffmpeg` (`libx264`).
   - **Headless support**: `--virtual-display` starts `Xvfb` automatically if no monitor is attached.
   - **Zero-copy RTP forwarding**: Streams H.264 RTP packets from GStreamer/FFmpeg over localhost UDP straight into WebRTC.
   - **Two WebRTC DataChannels**:
     - `input` (unordered, zero-retransmit) for mouse & keyboard injection via `xdotool`.
     - `terminal` (reliable) for an interactive `xterm.js` PTY shell.
3. **`web/`**: TypeScript + Vite client using `playoutDelayHint = 0`, pointer-lock support, and `xterm.js`.

---

## Quick Start (Local Development)

### 1. Run the Relay
```bash
cargo run -p edgeconnect-relay -- \
  --device-token dev-secret \
  --access-token browser-secret
```

### 2. Run the Web UI
```bash
cd web
npm install
npm run dev
```

### 3. Run the Agent (on Jetson / Ubuntu)
Install runtime dependencies on Ubuntu/Jetson:
```bash
sudo apt-get update
sudo apt-get install -y gstreamer1.0-tools gstreamer1.0-plugins-base \
  gstreamer1.0-plugins-good gstreamer1.0-plugins-ugly xdotool xvfb
```

Build and run the agent:
```bash
cargo build --release -p edgeconnect-agent
./target/release/edgeconnect-agent \
  --relay-url ws://YOUR_RELAY_HOST:8080/ws/device \
  --device-token dev-secret \
  --virtual-display
```

---

## Production Deployment

- **Relay + TURN (`coturn`)**: See `deploy/docker-compose.yml` (put behind Caddy/Nginx for HTTPS/WSS).
- **Jetson / Ubuntu `systemd` service**: See `deploy/edgeconnect-agent.service`.
