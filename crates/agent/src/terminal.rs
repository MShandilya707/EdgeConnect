use edgeconnect_protocol::TerminalControl;
use portable_pty::{CommandBuilder, MasterPty, PtySize, native_pty_system};
use std::{
    io::{Read, Write},
    sync::{Arc, Mutex},
};
use tokio::sync::mpsc;
use tracing::{info, warn};
use webrtc::data_channel::RTCDataChannel;

pub fn attach_pty_channel(dc: Arc<RTCDataChannel>) {
    let dc_for_open = Arc::clone(&dc);
    dc.on_open(Box::new(move || {
        let dc_open = Arc::clone(&dc_for_open);
        Box::pin(async move {
            spawn_pty_bridge(dc_open);
        })
    }));
}

fn spawn_pty_bridge(dc: Arc<RTCDataChannel>) {
    let pty_system = native_pty_system();
    let pair = match pty_system.openpty(PtySize {
        rows: 24,
        cols: 80,
        pixel_width: 0,
        pixel_height: 0,
    }) {
        Ok(p) => p,
        Err(e) => {
            warn!("Failed to open PTY: {e}");
            return;
        }
    };

    let shell = std::env::var("SHELL").unwrap_or_else(|_| {
        if cfg!(windows) {
            "powershell.exe".into()
        } else {
            "/bin/bash".into()
        }
    });

    let mut cmd = CommandBuilder::new(&shell);
    cmd.env("TERM", "xterm-256color");

    let mut child = match pair.slave.spawn_command(cmd) {
        Ok(c) => c,
        Err(e) => {
            warn!("Failed to spawn shell '{shell}': {e}");
            return;
        }
    };
    drop(pair.slave);
    info!(shell = %shell, "PTY session opened on terminal DataChannel");

    let reader = match pair.master.try_clone_reader() {
        Ok(r) => r,
        Err(e) => {
            warn!("Failed to clone PTY reader: {e}");
            return;
        }
    };
    let writer = match pair.master.take_writer() {
        Ok(w) => Arc::new(Mutex::new(w)),
        Err(e) => {
            warn!("Failed to take PTY writer: {e}");
            return;
        }
    };
    let master: Arc<Mutex<Box<dyn MasterPty + Send>>> = Arc::new(Mutex::new(pair.master));

    let (out_tx, mut out_rx) = mpsc::unbounded_channel::<String>();

    // Blocking PTY stdout reader thread
    std::thread::spawn(move || {
        let mut reader = reader;
        let mut buf = [0u8; 4096];
        loop {
            match reader.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    let text = String::from_utf8_lossy(&buf[..n]).into_owned();
                    if out_tx.send(text).is_err() {
                        break;
                    }
                }
            }
        }
        let _ = child.kill();
    });

    // Forward PTY output -> WebRTC DataChannel
    let dc_out = Arc::clone(&dc);
    tokio::spawn(async move {
        while let Some(chunk) = out_rx.recv().await {
            if let Ok(payload) = serde_json::to_string(&TerminalControl::Data { data: chunk })
                && dc_out.send_text(payload).await.is_err()
            {
                break;
            }
        }
    });

    // Handle WebRTC DataChannel -> PTY stdin / resize
    dc.on_message(Box::new(move |msg| {
        let writer = Arc::clone(&writer);
        let master = Arc::clone(&master);
        Box::pin(async move {
            let Ok(text) = std::str::from_utf8(&msg.data) else {
                return;
            };
            let Ok(ctrl) = serde_json::from_str::<TerminalControl>(text) else {
                return;
            };
            match ctrl {
                TerminalControl::Data { data } => {
                    if let Ok(mut w) = writer.lock() {
                        let _ = w.write_all(data.as_bytes());
                        let _ = w.flush();
                    }
                }
                TerminalControl::Resize { cols, rows } => {
                    if let Ok(m) = master.lock() {
                        let _ = m.resize(PtySize {
                            rows,
                            cols,
                            pixel_width: 0,
                            pixel_height: 0,
                        });
                    }
                }
            }
        })
    }));
}
