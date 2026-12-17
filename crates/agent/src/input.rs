use edgeconnect_protocol::InputEvent;
use std::process::Stdio;
use tokio::{
    io::AsyncWriteExt,
    process::{Child, ChildStdin, Command},
};
use tracing::{debug, warn};

/// Injects mouse and keyboard events into the target display with minimal overhead
/// by keeping a persistent `xdotool -` stdin stream open (avoiding per-event fork).
pub struct InputInjector {
    width: u32,
    height: u32,
    _child: Option<Child>,
    stdin: Option<ChildStdin>,
}

impl InputInjector {
    pub async fn new(display: &str, width: u32, height: u32) -> Self {
        let mut child = match Command::new("xdotool")
            .env("DISPLAY", display)
            .arg("-")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
        {
            Ok(c) => Some(c),
            Err(e) => {
                warn!("xdotool unavailable ({e}); input injection disabled on this host");
                None
            }
        };

        let stdin = child.as_mut().and_then(|c| c.stdin.take());
        Self {
            width,
            height,
            _child: child,
            stdin,
        }
    }

    pub async fn handle_event(&mut self, ev: &InputEvent) {
        let cmd = match ev {
            InputEvent::MouseAbs { x, y } => {
                let px = (x.clamp(0.0, 1.0) * self.width as f32).round() as i32;
                let py = (y.clamp(0.0, 1.0) * self.height as f32).round() as i32;
                Some(format!("mousemove {px} {py}\n"))
            }
            InputEvent::MouseRel { dx, dy } => {
                Some(format!("mousemove_relative -- {dx} {dy}\n"))
            }
            InputEvent::MouseBtn { button, down } => {
                // Browser: 0=left, 1=middle, 2=right -> X11: 1=left, 2=middle, 3=right
                let x_btn = match button {
                    0 => 1,
                    1 => 2,
                    2 => 3,
                    _ => return,
                };
                let verb = if *down { "mousedown" } else { "mouseup" };
                Some(format!("{verb} {x_btn}\n"))
            }
            InputEvent::MouseWheel { dy, .. } => {
                if *dy == 0 {
                    None
                } else {
                    let btn = if *dy < 0 { 4 } else { 5 };
                    Some(format!("click {btn}\n"))
                }
            }
            InputEvent::Key { code, down } => {
                let keysym = w3c_code_to_x11_keysym(code);
                let verb = if *down { "keydown" } else { "keyup" };
                Some(format!("{verb} {keysym}\n"))
            }
            InputEvent::RequestKeyframe | InputEvent::Ping { .. } | InputEvent::Pong { .. } => None,
        };

        if let (Some(line), Some(stdin)) = (cmd, self.stdin.as_mut()) {
            debug!(cmd = %line.trim_end(), "Injecting input");
            if let Err(e) = stdin.write_all(line.as_bytes()).await {
                warn!("Failed writing to xdotool stdin: {e}");
                self.stdin = None;
            }
        }
    }
}

/// Maps W3C `KeyboardEvent.code` values to X11 keysyms for `xdotool`.
fn w3c_code_to_x11_keysym(code: &str) -> &str {
    if let Some(letter) = code.strip_prefix("Key")
        && letter.len() == 1
    {
        return match letter {
            "A" => "a", "B" => "b", "C" => "c", "D" => "d", "E" => "e",
            "F" => "f", "G" => "g", "H" => "h", "I" => "i", "J" => "j",
            "K" => "k", "L" => "l", "M" => "m", "N" => "n", "O" => "o",
            "P" => "p", "Q" => "q", "R" => "r", "S" => "s", "T" => "t",
            "U" => "u", "V" => "v", "W" => "w", "X" => "x", "Y" => "y",
            "Z" => "z",
            _ => code,
        };
    }
    if let Some(digit) = code.strip_prefix("Digit")
        && digit.len() == 1
    {
        return digit;
    }

    match code {
        "Enter" | "NumpadEnter" => "Return",
        "Escape" => "Escape",
        "Backspace" => "BackSpace",
        "Tab" => "Tab",
        "Space" => "space",
        "ShiftLeft" => "Shift_L",
        "ShiftRight" => "Shift_R",
        "ControlLeft" => "Control_L",
        "ControlRight" => "Control_R",
        "AltLeft" => "Alt_L",
        "AltRight" => "Alt_R",
        "MetaLeft" => "Super_L",
        "MetaRight" => "Super_R",
        "CapsLock" => "Caps_Lock",
        "ArrowUp" => "Up",
        "ArrowDown" => "Down",
        "ArrowLeft" => "Left",
        "ArrowRight" => "Right",
        "Home" => "Home",
        "End" => "End",
        "PageUp" => "Page_Up",
        "PageDown" => "Page_Down",
        "Insert" => "Insert",
        "Delete" => "Delete",
        "Minus" => "minus",
        "Equal" => "equal",
        "BracketLeft" => "bracketleft",
        "BracketRight" => "bracketright",
        "Backslash" => "backslash",
        "Semicolon" => "semicolon",
        "Quote" => "apostrophe",
        "Backquote" => "grave",
        "Comma" => "comma",
        "Period" => "period",
        "Slash" => "slash",
        "F1" => "F1", "F2" => "F2", "F3" => "F3", "F4" => "F4",
        "F5" => "F5", "F6" => "F6", "F7" => "F7", "F8" => "F8",
        "F9" => "F9", "F10" => "F10", "F11" => "F11", "F12" => "F12",
        other => other,
    }
}
