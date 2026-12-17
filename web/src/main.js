import "@xterm/xterm/css/xterm.css";
import "./styles.css";
import { Terminal } from "@xterm/xterm";
import { FitAddon } from "@xterm/addon-fit";
const relayInput = document.getElementById("relay-url");
const tokenInput = document.getElementById("access-token");
const btnFetch = document.getElementById("btn-fetch-devices");
const deviceListEl = document.getElementById("device-list");
const connectErrorEl = document.getElementById("connect-error");
const connectPanel = document.getElementById("connect-panel");
const btnCloseConnect = document.getElementById("btn-close-connect");
const stageEl = document.getElementById("stage");
const videoEl = document.getElementById("remote-video");
const sessionTabsEl = document.getElementById("session-tabs");
const statusDot = document.getElementById("status-dot");
const statusText = document.getElementById("status-text");
const hudRtt = document.getElementById("hud-rtt");
const hudEncoder = document.getElementById("hud-encoder");
const viewSwitchEl = document.getElementById("view-switch");
const btnModeGui = document.getElementById("btn-mode-gui");
const btnModeTerminals = document.getElementById("btn-mode-terminals");
const btnAddDevice = document.getElementById("btn-add-device");
const btnPointerLock = document.getElementById("btn-pointer-lock");
const btnTerminal = document.getElementById("btn-terminal");
const btnFullscreen = document.getElementById("btn-fullscreen");
const terminalDrawer = document.getElementById("terminal-drawer");
const terminalDeviceLabel = document.getElementById("terminal-device-label");
const btnCloseTerminal = document.getElementById("btn-close-terminal");
const terminalSlotsEl = document.getElementById("terminal-slots");
const terminalsViewEl = document.getElementById("terminals-view");
const terminalGridEl = document.getElementById("terminal-grid");
const terminalsCountEl = document.getElementById("terminals-count");
const btnBroadcast = document.getElementById("btn-broadcast");
const defaultProto = location.protocol === "https:" ? "wss:" : "ws:";
relayInput.value = `${defaultProto}//${location.host}`;
const sessions = new Map();
let activeDeviceId = null;
let viewMode = "gui";
let broadcastInput = false;
function showError(msg) {
    connectErrorEl.textContent = msg;
    connectErrorEl.hidden = false;
}
function clearError() {
    connectErrorEl.hidden = true;
}
function httpBaseFromWs(wsUrl) {
    return wsUrl.replace(/^wss:/, "https:").replace(/^ws:/, "http:").replace(/\/+$/, "");
}
function escapeHtml(s) {
    return s.replace(/[&<>"']/g, (c) => ({ "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;", "'": "&#39;" }[c] || c));
}
btnFetch.addEventListener("click", async () => {
    clearError();
    deviceListEl.innerHTML = "";
    const base = httpBaseFromWs(relayInput.value.trim());
    const token = tokenInput.value.trim();
    try {
        const res = await fetch(`${base}/api/devices`, {
            headers: { Authorization: `Bearer ${token}` },
        });
        if (!res.ok) {
            showError(`Auth or relay error (${res.status})`);
            return;
        }
        const devices = await res.json();
        if (devices.length === 0) {
            deviceListEl.innerHTML = `<p class="muted">No devices currently online.</p>`;
            return;
        }
        for (const d of devices) {
            const row = document.createElement("div");
            row.className = "device-item";
            const alreadyConnected = sessions.has(d.device_id);
            row.innerHTML = `
        <div>
          <strong>${escapeHtml(d.device_name)}</strong>
          <div class="muted" style="font-size:12px">${escapeHtml(d.device_id)} · ${escapeHtml(d.capabilities.arch)} · ${escapeHtml(d.capabilities.encoder)} (${d.capabilities.width}x${d.capabilities.height}@${d.capabilities.fps})</div>
        </div>
      `;
            const btn = document.createElement("button");
            btn.className = alreadyConnected ? "btn secondary" : "btn primary";
            btn.textContent = alreadyConnected ? "Focus" : "Connect";
            btn.onclick = () => {
                if (sessions.has(d.device_id)) {
                    setActiveDevice(d.device_id);
                    showWorkspace();
                }
                else {
                    connectToDevice(d);
                }
            };
            row.appendChild(btn);
            deviceListEl.appendChild(row);
        }
    }
    catch (err) {
        showError(`Failed to reach relay: ${String(err)}`);
    }
});
function showWorkspace() {
    connectPanel.hidden = true;
    viewSwitchEl.hidden = sessions.size === 0;
    btnCloseConnect.hidden = sessions.size === 0;
    if (viewMode === "terminals") {
        stageEl.hidden = true;
        terminalsViewEl.hidden = false;
        renderTerminalGrid();
    }
    else {
        terminalsViewEl.hidden = true;
        stageEl.hidden = false;
        mountDrawerTerminals();
    }
}
function showConnectPanel() {
    stageEl.hidden = true;
    terminalsViewEl.hidden = true;
    connectPanel.hidden = false;
    btnCloseConnect.hidden = sessions.size === 0;
}
btnAddDevice.addEventListener("click", () => {
    showConnectPanel();
});
btnCloseConnect.addEventListener("click", () => {
    if (sessions.size > 0) {
        showWorkspace();
    }
});
btnModeGui.addEventListener("click", () => {
    viewMode = "gui";
    btnModeGui.classList.add("active");
    btnModeTerminals.classList.remove("active");
    if (sessions.size > 0)
        showWorkspace();
});
btnModeTerminals.addEventListener("click", () => {
    viewMode = "terminals";
    btnModeTerminals.classList.add("active");
    btnModeGui.classList.remove("active");
    if (sessions.size > 0)
        showWorkspace();
});
btnBroadcast.addEventListener("click", () => {
    broadcastInput = !broadcastInput;
    btnBroadcast.textContent = broadcastInput ? "Broadcast Input: ON" : "Broadcast Input: OFF";
    btnBroadcast.classList.toggle("warning", broadcastInput);
    btnBroadcast.classList.toggle("secondary", !broadcastInput);
});
function connectToDevice(device) {
    clearError();
    const baseWs = relayInput.value.trim().replace(/\/+$/, "");
    const token = tokenInput.value.trim();
    const termEl = document.createElement("div");
    termEl.className = "terminal-slot";
    const term = new Terminal({
        cursorBlink: true,
        fontSize: 13,
        fontFamily: "JetBrains Mono, Consolas, monospace",
        theme: { background: "#0d1117" },
    });
    const fitAddon = new FitAddon();
    term.loadAddon(fitAddon);
    term.open(termEl);
    const ws = new WebSocket(`${baseWs}/ws/browser`);
    const session = {
        device,
        ws,
        pc: null,
        inputDc: null,
        termDc: null,
        stream: null,
        sessionId: "",
        state: "signaling",
        rttMs: null,
        pingTimer: null,
        term,
        fitAddon,
        termEl,
    };
    term.onData((data) => {
        if (broadcastInput && viewMode === "terminals") {
            for (const s of sessions.values()) {
                if (s.termDc && s.termDc.readyState === "open") {
                    s.termDc.send(JSON.stringify({ t: "data", data }));
                }
            }
            return;
        }
        if (session.termDc && session.termDc.readyState === "open") {
            session.termDc.send(JSON.stringify({ t: "data", data }));
        }
    });
    term.onResize(({ cols, rows }) => {
        if (session.termDc && session.termDc.readyState === "open") {
            session.termDc.send(JSON.stringify({ t: "resize", cols, rows }));
        }
    });
    sessions.set(device.device_id, session);
    if (!device.capabilities.has_gui) {
        viewMode = "terminals";
        btnModeTerminals.classList.add("active");
        btnModeGui.classList.remove("active");
    }
    setActiveDevice(device.device_id);
    showWorkspace();
    renderTabs();
    ws.onopen = () => {
        ws.send(JSON.stringify({
            type: "browser_join",
            device_id: device.device_id,
            access_token: token,
        }));
    };
    ws.onmessage = async (ev) => {
        const msg = JSON.parse(ev.data);
        switch (msg.type) {
            case "browser_joined":
                if (!msg.ok) {
                    showError(`${device.device_name}: ${msg.error || "Failed to join"}`);
                    disconnectDevice(device.device_id);
                    return;
                }
                session.sessionId = msg.session_id;
                setupPeerConnection(session, msg.ice_servers || []);
                break;
            case "sdp_offer":
                if (!session.pc)
                    return;
                await session.pc.setRemoteDescription({ type: "offer", sdp: msg.sdp });
                const answer = await session.pc.createAnswer();
                await session.pc.setLocalDescription(answer);
                ws.send(JSON.stringify({
                    type: "sdp_answer",
                    session_id: session.sessionId,
                    sdp: answer.sdp,
                }));
                break;
            case "ice_candidate":
                if (!session.pc)
                    return;
                await session.pc.addIceCandidate({
                    candidate: msg.candidate,
                    sdpMid: msg.sdp_mid,
                    sdpMLineIndex: msg.sdp_mline_index,
                });
                break;
            case "session_end":
                disconnectDevice(device.device_id);
                break;
        }
    };
    ws.onclose = () => {
        if (sessions.has(device.device_id)) {
            disconnectDevice(device.device_id);
        }
    };
}
function setupPeerConnection(session, iceServers) {
    const pc = new RTCPeerConnection({ iceServers });
    session.pc = pc;
    pc.ontrack = (event) => {
        const [stream] = event.streams;
        if (stream) {
            session.stream = stream;
            if (activeDeviceId === session.device.device_id) {
                videoEl.srcObject = stream;
            }
        }
        const receiver = event.receiver;
        if ("playoutDelayHint" in receiver) {
            receiver.playoutDelayHint = 0;
        }
    };
    pc.onicecandidate = (event) => {
        if (event.candidate) {
            session.ws.send(JSON.stringify({
                type: "ice_candidate",
                session_id: session.sessionId,
                candidate: event.candidate.candidate,
                sdp_mid: event.candidate.sdpMid,
                sdp_mline_index: event.candidate.sdpMLineIndex,
            }));
        }
    };
    pc.onconnectionstatechange = () => {
        session.state = pc.connectionState;
        renderTabs();
        if (activeDeviceId === session.device.device_id) {
            updateActiveHud();
        }
        if (viewMode === "terminals") {
            renderTerminalGrid();
        }
    };
    pc.ondatachannel = (event) => {
        const dc = event.channel;
        if (dc.label === "input") {
            session.inputDc = dc;
            dc.onopen = () => {
                session.pingTimer = window.setInterval(() => {
                    if (dc.readyState === "open") {
                        dc.send(JSON.stringify({ t: "ping", ts_ms: Date.now() }));
                    }
                }, 1000);
            };
            dc.onmessage = (m) => {
                const data = JSON.parse(m.data);
                if (data.t === "pong") {
                    session.rttMs = Date.now() - data.ts_ms;
                    if (activeDeviceId === session.device.device_id) {
                        hudRtt.textContent = `RTT: ${session.rttMs} ms`;
                    }
                }
            };
        }
        else if (dc.label === "terminal") {
            session.termDc = dc;
            dc.onopen = () => {
                session.fitAddon.fit();
                dc.send(JSON.stringify({ t: "resize", cols: session.term.cols, rows: session.term.rows }));
            };
            dc.onmessage = (m) => {
                const msg = JSON.parse(m.data);
                if (msg.t === "data") {
                    session.term.write(msg.data);
                }
            };
        }
    };
}
function mountDrawerTerminals() {
    for (const [id, s] of sessions.entries()) {
        if (s.termEl.parentElement !== terminalSlotsEl) {
            terminalSlotsEl.appendChild(s.termEl);
        }
        s.termEl.hidden = id !== activeDeviceId;
    }
    if (!terminalDrawer.hidden && activeDeviceId) {
        const active = sessions.get(activeDeviceId);
        active?.fitAddon.fit();
    }
}
function renderTerminalGrid() {
    terminalsCountEl.textContent = `${sessions.size} connected`;
    terminalGridEl.innerHTML = "";
    for (const [id, s] of sessions.entries()) {
        const pane = document.createElement("div");
        pane.className = `terminal-pane ${id === activeDeviceId ? "active" : ""}`;
        pane.onclick = () => {
            activeDeviceId = id;
            renderTabs();
            updateActiveHud();
        };
        const header = document.createElement("div");
        header.className = "terminal-header";
        const rttLabel = s.rttMs !== null ? `${s.rttMs} ms` : "-- ms";
        header.innerHTML = `
      <div class="terminal-title">
        <span class="tab-dot ${s.state === "connected" ? "connected" : ""}"></span>
        <strong>${escapeHtml(s.device.device_name)}</strong>
        <span class="muted">${escapeHtml(s.device.capabilities.arch)} · ${rttLabel}</span>
      </div>
    `;
        const body = document.createElement("div");
        body.className = "terminal-pane-body";
        s.termEl.hidden = false;
        body.appendChild(s.termEl);
        pane.append(header, body);
        terminalGridEl.appendChild(pane);
        requestAnimationFrame(() => s.fitAddon.fit());
    }
}
function setActiveDevice(deviceId) {
    activeDeviceId = deviceId;
    const active = sessions.get(deviceId);
    if (viewMode === "gui") {
        mountDrawerTerminals();
    }
    if (active) {
        videoEl.srcObject = active.stream;
        terminalDeviceLabel.textContent = `(${active.device.device_name})`;
        if (viewMode === "gui" && !terminalDrawer.hidden) {
            active.fitAddon.fit();
            active.term.focus();
        }
    }
    else {
        videoEl.srcObject = null;
        terminalDeviceLabel.textContent = "";
    }
    renderTabs();
    updateActiveHud();
}
function updateActiveHud() {
    const active = activeDeviceId ? sessions.get(activeDeviceId) : undefined;
    if (!active) {
        statusDot.classList.remove("connected");
        statusText.textContent = "Disconnected";
        hudRtt.textContent = "RTT: -- ms";
        hudEncoder.textContent = "ENC: --";
        btnPointerLock.disabled = true;
        btnTerminal.disabled = true;
        btnFullscreen.disabled = true;
        return;
    }
    statusText.textContent = `${active.device.device_name} (${active.state})`;
    if (active.state === "connected") {
        statusDot.classList.add("connected");
    }
    else {
        statusDot.classList.remove("connected");
    }
    hudRtt.textContent = active.rttMs !== null ? `RTT: ${active.rttMs} ms` : "RTT: -- ms";
    hudEncoder.textContent = `ENC: ${active.device.capabilities.encoder}`;
    btnPointerLock.disabled = false;
    btnTerminal.disabled = false;
    btnFullscreen.disabled = false;
}
function renderTabs() {
    sessionTabsEl.innerHTML = "";
    for (const [id, s] of sessions.entries()) {
        const tab = document.createElement("div");
        tab.className = `session-tab ${id === activeDeviceId ? "active" : ""}`;
        tab.onclick = () => {
            setActiveDevice(id);
            showWorkspace();
        };
        const dot = document.createElement("span");
        dot.className = `tab-dot ${s.state === "connected" ? "connected" : ""}`;
        const label = document.createElement("span");
        label.textContent = s.device.device_name;
        const closeBtn = document.createElement("button");
        closeBtn.className = "tab-close";
        closeBtn.textContent = "×";
        closeBtn.title = "Disconnect";
        closeBtn.onclick = (e) => {
            e.stopPropagation();
            disconnectDevice(id);
        };
        tab.append(dot, label, closeBtn);
        sessionTabsEl.appendChild(tab);
    }
}
function disconnectDevice(deviceId) {
    const s = sessions.get(deviceId);
    if (!s)
        return;
    if (s.pingTimer !== null) {
        clearInterval(s.pingTimer);
    }
    if (s.ws.readyState === WebSocket.OPEN && s.sessionId) {
        s.ws.send(JSON.stringify({ type: "session_end", session_id: s.sessionId }));
    }
    s.ws.close();
    s.pc?.close();
    s.term.dispose();
    s.termEl.remove();
    sessions.delete(deviceId);
    if (activeDeviceId === deviceId) {
        const next = sessions.keys().next().value ?? null;
        activeDeviceId = next;
        if (next) {
            setActiveDevice(next);
            if (viewMode === "terminals")
                renderTerminalGrid();
        }
        else {
            viewSwitchEl.hidden = true;
            updateActiveHud();
            showConnectPanel();
        }
    }
    else if (viewMode === "terminals") {
        renderTerminalGrid();
    }
    renderTabs();
}
function sendActiveInput(ev) {
    const active = activeDeviceId ? sessions.get(activeDeviceId) : undefined;
    if (active?.inputDc && active.inputDc.readyState === "open") {
        active.inputDc.send(JSON.stringify(ev));
    }
}
videoEl.addEventListener("mousemove", (e) => {
    if (document.pointerLockElement === videoEl) {
        sendActiveInput({ t: "mouse_rel", dx: e.movementX, dy: e.movementY });
        return;
    }
    const rect = videoEl.getBoundingClientRect();
    if (rect.width <= 0 || rect.height <= 0)
        return;
    const x = (e.clientX - rect.left) / rect.width;
    const y = (e.clientY - rect.top) / rect.height;
    sendActiveInput({ t: "mouse_abs", x, y });
});
videoEl.addEventListener("mousedown", (e) => {
    videoEl.focus();
    sendActiveInput({ t: "mouse_btn", button: e.button, down: true });
});
videoEl.addEventListener("mouseup", (e) => {
    sendActiveInput({ t: "mouse_btn", button: e.button, down: false });
});
videoEl.addEventListener("contextmenu", (e) => e.preventDefault());
videoEl.addEventListener("wheel", (e) => {
    e.preventDefault();
    sendActiveInput({ t: "mouse_wheel", dx: Math.round(e.deltaX), dy: Math.round(e.deltaY) });
}, { passive: false });
videoEl.addEventListener("keydown", (e) => {
    e.preventDefault();
    sendActiveInput({ t: "key", code: e.code, down: true });
});
videoEl.addEventListener("keyup", (e) => {
    e.preventDefault();
    sendActiveInput({ t: "key", code: e.code, down: false });
});
btnPointerLock.addEventListener("click", () => {
    videoEl.requestPointerLock();
});
btnTerminal.addEventListener("click", () => {
    if (viewMode === "terminals") {
        viewMode = "gui";
        btnModeGui.classList.add("active");
        btnModeTerminals.classList.remove("active");
        showWorkspace();
        return;
    }
    terminalDrawer.hidden = !terminalDrawer.hidden;
    if (!terminalDrawer.hidden && activeDeviceId) {
        const active = sessions.get(activeDeviceId);
        active?.fitAddon.fit();
        active?.term.focus();
    }
});
btnCloseTerminal.addEventListener("click", () => {
    terminalDrawer.hidden = true;
});
btnFullscreen.addEventListener("click", () => {
    const target = viewMode === "terminals" ? terminalsViewEl : stageEl;
    if (!document.fullscreenElement) {
        target.requestFullscreen().catch(() => { });
    }
    else {
        document.exitFullscreen().catch(() => { });
    }
});
window.addEventListener("resize", () => {
    if (viewMode === "terminals") {
        for (const s of sessions.values())
            s.fitAddon.fit();
    }
    else if (!terminalDrawer.hidden && activeDeviceId) {
        sessions.get(activeDeviceId)?.fitAddon.fit();
    }
});
