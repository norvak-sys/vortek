//! Global abort hotkey: pure spec parsing and Win32 key codes.
//!
//! A hotkey is never registered implicitly. Callers opt in with an explicit
//! spec and receive a [`crate::action::CancelToken`] that is cancelled when the
//! hotkey fires. At least two modifiers are required so that a normal key press
//! cannot abort an action by accident.

use std::fmt;

/// Default suggested abort hotkey (not registered unless requested).
pub const DEFAULT_ABORT_HOTKEY: &str = "ctrl+alt+shift+f12";

/// Modifier keys of a hotkey.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct HotkeyModifiers {
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
    pub win: bool,
}

impl HotkeyModifiers {
    pub fn count(&self) -> u8 {
        u8::from(self.ctrl) + u8::from(self.alt) + u8::from(self.shift) + u8::from(self.win)
    }
}

/// Supported non-modifier keys.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HotkeyKey {
    /// Letter A-Z (stored as uppercase ASCII).
    Letter(u8),
    /// Digit 0-9.
    Digit(u8),
    /// Function key F1-F24.
    Function(u8),
    Escape,
}

impl HotkeyKey {
    /// Virtual-key code (Win32 `VK_*`).
    pub fn virtual_key(&self) -> u32 {
        match *self {
            HotkeyKey::Letter(c) => 0x41 + u32::from(c.saturating_sub(b'A')),
            HotkeyKey::Digit(d) => 0x30 + u32::from(d.saturating_sub(b'0')),
            HotkeyKey::Function(n) => 0x70 + u32::from(n.saturating_sub(1)),
            HotkeyKey::Escape => 0x1B,
        }
    }
}

impl fmt::Display for HotkeyKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            HotkeyKey::Letter(c) => write!(f, "{}", (c as char).to_ascii_lowercase()),
            HotkeyKey::Digit(d) => write!(f, "{}", d as char),
            HotkeyKey::Function(n) => write!(f, "f{n}"),
            HotkeyKey::Escape => write!(f, "escape"),
        }
    }
}

/// Parsed hotkey specification.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HotkeySpec {
    pub modifiers: HotkeyModifiers,
    pub key: HotkeyKey,
}

/// Parse error for a hotkey spec.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HotkeyError {
    Empty,
    UnknownToken(String),
    DuplicateModifier(String),
    MissingKey,
    MultipleKeys,
    InsufficientModifiers,
}

impl fmt::Display for HotkeyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            HotkeyError::Empty => f.write_str("hotkey is empty"),
            HotkeyError::UnknownToken(t) => write!(f, "unknown hotkey token '{t}'"),
            HotkeyError::DuplicateModifier(m) => write!(f, "duplicate modifier '{m}'"),
            HotkeyError::MissingKey => f.write_str("hotkey needs a key (letter, digit, F1-F24 or escape)"),
            HotkeyError::MultipleKeys => f.write_str("hotkey has more than one key"),
            HotkeyError::InsufficientModifiers => {
                f.write_str("abort hotkey needs at least two modifiers (ctrl/alt/shift/win)")
            }
        }
    }
}

impl std::error::Error for HotkeyError {}

impl HotkeySpec {
    /// Parse a spec such as `ctrl+alt+shift+f12`. Order and case do not matter.
    pub fn parse(input: &str) -> Result<Self, HotkeyError> {
        let trimmed = input.trim();
        if trimmed.is_empty() {
            return Err(HotkeyError::Empty);
        }
        let mut modifiers = HotkeyModifiers::default();
        let mut key: Option<HotkeyKey> = None;
        for raw in trimmed.split('+') {
            let token = raw.trim().to_ascii_lowercase();
            if token.is_empty() {
                return Err(HotkeyError::UnknownToken(raw.to_string()));
            }
            let modifier = match token.as_str() {
                "ctrl" | "control" => Some((&mut modifiers.ctrl, "ctrl")),
                "alt" => Some((&mut modifiers.alt, "alt")),
                "shift" => Some((&mut modifiers.shift, "shift")),
                "win" | "super" | "meta" => Some((&mut modifiers.win, "win")),
                _ => None,
            };
            if let Some((flag, name)) = modifier {
                if *flag {
                    return Err(HotkeyError::DuplicateModifier(name.to_string()));
                }
                *flag = true;
                continue;
            }
            let parsed_key = parse_key(&token).ok_or(HotkeyError::UnknownToken(raw.to_string()))?;
            if key.is_some() {
                return Err(HotkeyError::MultipleKeys);
            }
            key = Some(parsed_key);
        }
        let key = key.ok_or(HotkeyError::MissingKey)?;
        if modifiers.count() < 2 {
            return Err(HotkeyError::InsufficientModifiers);
        }
        Ok(Self { modifiers, key })
    }

    /// Modifier mask and virtual-key code for Win32 `RegisterHotKey`.
    /// Raw values: MOD_ALT=1, MOD_CONTROL=2, MOD_SHIFT=4, MOD_WIN=8.
    pub fn win32_codes(&self) -> (u32, u32) {
        let mut mods = 0u32;
        if self.modifiers.alt {
            mods |= 0x0001;
        }
        if self.modifiers.ctrl {
            mods |= 0x0002;
        }
        if self.modifiers.shift {
            mods |= 0x0004;
        }
        if self.modifiers.win {
            mods |= 0x0008;
        }
        (mods, self.key.virtual_key())
    }
}

fn parse_key(token: &str) -> Option<HotkeyKey> {
    if token == "escape" || token == "esc" {
        return Some(HotkeyKey::Escape);
    }
    let bytes = token.as_bytes();
    if bytes.len() == 1 && bytes[0].is_ascii_alphabetic() {
        return Some(HotkeyKey::Letter(bytes[0].to_ascii_uppercase()));
    }
    if bytes.len() == 1 && bytes[0].is_ascii_digit() {
        return Some(HotkeyKey::Digit(bytes[0]));
    }
    if let Some(rest) = token.strip_prefix('f') {
        if !rest.is_empty() && rest.len() <= 2 && rest.bytes().all(|b| b.is_ascii_digit()) {
            let n: u8 = rest.parse().ok()?;
            if (1..=24).contains(&n) {
                return Some(HotkeyKey::Function(n));
            }
        }
    }
    None
}

impl fmt::Display for HotkeySpec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut parts: Vec<String> = Vec::new();
        if self.modifiers.ctrl {
            parts.push("ctrl".into());
        }
        if self.modifiers.alt {
            parts.push("alt".into());
        }
        if self.modifiers.shift {
            parts.push("shift".into());
        }
        if self.modifiers.win {
            parts.push("win".into());
        }
        parts.push(self.key.to_string());
        f.write_str(&parts.join("+"))
    }
}
