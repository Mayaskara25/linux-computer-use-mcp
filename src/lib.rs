// The `tools/list` schema is one large `json!` literal.
#![recursion_limit = "256"]

/// `eprintln!` that ignores a log that can't be written (full disk, closed terminal): the one in `std`
/// panics, which ended the session or the whole server.
macro_rules! eprintln {
    ($($arg:tt)*) => {{
        use std::io::Write as _;
        let _ = writeln!(std::io::stderr(), $($arg)*);
    }};
}

pub mod a11y;
pub mod activity;
pub mod backends;
pub mod doctor;
pub mod input;
pub mod mcp;
pub mod overlay;
pub mod profiles;
pub mod screen;
pub mod screen_view;
pub mod session_lock;
pub mod setup;
pub mod skill;
pub mod types;
pub mod vision;
