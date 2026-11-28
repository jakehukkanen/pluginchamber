use host_core::HostError;

pub const XK_SHIFT_L: u32 = 0xffe1;
pub const XK_CONTROL_L: u32 = 0xffe3;
pub const XK_ALT_L: u32 = 0xffe9;
pub const XK_SUPER_L: u32 = 0xffeb;

pub fn parse_key_to_keysym(key: &str) -> Result<u32, HostError> {
    if key.len() == 1 {
        let ch = key.chars().next().unwrap();
        if ch.is_ascii() && !ch.is_ascii_control() {
            return Ok(ch as u32);
        }
    }

    match key.to_ascii_lowercase().as_str() {
        "return" | "enter" => Ok(0xff0d),
        "escape" | "esc" => Ok(0xff1b),
        "tab" => Ok(0xff09),
        "backspace" => Ok(0xff08),
        "space" => Ok(0x0020),
        "delete" | "del" => Ok(0xffff),
        "insert" => Ok(0xff63),
        "home" => Ok(0xff50),
        "end" => Ok(0xff57),
        "pageup" | "page_up" | "prior" => Ok(0xff55),
        "pagedown" | "page_down" | "next" => Ok(0xff56),
        "left" | "arrowleft" => Ok(0xff51),
        "up" | "arrowup" => Ok(0xff52),
        "right" | "arrowright" => Ok(0xff53),
        "down" | "arrowdown" => Ok(0xff54),
        "f1" => Ok(0xffbe),
        "f2" => Ok(0xffbf),
        "f3" => Ok(0xffc0),
        "f4" => Ok(0xffc1),
        "f5" => Ok(0xffc2),
        "f6" => Ok(0xffc3),
        "f7" => Ok(0xffc4),
        "f8" => Ok(0xffc5),
        "f9" => Ok(0xffc6),
        "f10" => Ok(0xffc7),
        "f11" => Ok(0xffc8),
        "f12" => Ok(0xffc9),
        "shift" => Ok(XK_SHIFT_L),
        "ctrl" | "control" => Ok(XK_CONTROL_L),
        "alt" => Ok(XK_ALT_L),
        "super" | "meta" => Ok(XK_SUPER_L),
        _ => Err(HostError::InvalidArgument(format!("unknown key '{key}'"))),
    }
}
