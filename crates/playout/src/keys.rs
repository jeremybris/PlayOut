//! Windows' virtual key codes as the DOM's `KeyboardEvent.key`, which is what `before-input-event` reported.

/// The DOM name of a key that writes nothing, or the lower-case character of a letter or digit key (upper case with
/// Shift). `None` for a key nobody asks about here (its character depends on the keyboard layout).
pub fn dom_key(virtual_key: u32, shift: bool) -> Option<String> {
    let name = match virtual_key {
        0x08 => "Backspace",
        0x09 => "Tab",
        0x0D => "Enter",
        0x10 | 0xA0 | 0xA1 => "Shift",
        0x11 | 0xA2 | 0xA3 => "Control",
        0x12 | 0xA4 | 0xA5 => "Alt",
        0x13 => "Pause",
        0x14 => "CapsLock",
        0x1B => "Escape",
        0x20 => " ",
        0x21 => "PageUp",
        0x22 => "PageDown",
        0x23 => "End",
        0x24 => "Home",
        0x25 => "ArrowLeft",
        0x26 => "ArrowUp",
        0x27 => "ArrowRight",
        0x28 => "ArrowDown",
        0x2C => "PrintScreen",
        0x2D => "Insert",
        0x2E => "Delete",
        0x5B | 0x5C => "Meta",
        0x5D => "ContextMenu",
        0x90 => "NumLock",
        0x91 => "ScrollLock",
        0xA6 => "BrowserBack",
        0xA7 => "BrowserForward",
        0xA8 => "BrowserRefresh",
        0xAD => "AudioVolumeMute",
        0xAE => "AudioVolumeDown",
        0xAF => "AudioVolumeUp",
        0xB0 => "MediaTrackNext",
        0xB1 => "MediaTrackPrevious",
        0xB2 => "MediaStop",
        0xB3 => "MediaPlayPause",
        0x70..=0x87 => return Some(format!("F{}", virtual_key - 0x6F)),
        0x60..=0x69 => return Some((virtual_key - 0x60).to_string()),
        0x30..=0x39 if !shift => return Some((virtual_key - 0x30).to_string()),
        0x41..=0x5A => {
            let letter = char::from_u32(virtual_key)?;
            return Some(if shift {
                letter.to_string()
            } else {
                letter.to_ascii_lowercase().to_string()
            });
        }
        _ => return None,
    };
    Some(name.to_string())
}

#[cfg(test)]
#[path = "keys_tests.rs"]
mod tests;
