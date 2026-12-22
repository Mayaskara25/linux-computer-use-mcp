pub mod clipboard;
pub mod uinput;
pub mod virtual_input;

use std::str::FromStr;

use anyhow::{Result, bail};

/// Mouse button identifier for pointer actions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum MouseButton {
    #[default]
    Left,
    Right,
    Middle,
}

impl FromStr for MouseButton {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "left" | "l" | "1" => Ok(Self::Left),
            "right" | "r" | "2" => Ok(Self::Right),
            "middle" | "m" | "3" => Ok(Self::Middle),
            other => bail!("Unknown mouse button `{other}` (expected left, right, or middle)"),
        }
    }
}
