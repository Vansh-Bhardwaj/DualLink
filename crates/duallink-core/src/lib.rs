//! Shared DualLink logic: the connection model, link discovery, the router that spreads
//! connections over links, and the messages the app and the service exchange.

pub mod handover;
pub mod ipc;
pub mod limiter;
pub mod links;
pub mod model;
pub mod nat;
pub mod packet;
pub mod process;
pub mod relay;
pub mod router;

pub use model::*;

use std::ffi::OsString;
use std::path::PathBuf;

/// The shared DualLink data directory (`%ProgramData%\DualLink`, falling back to `C:\ProgramData\DualLink`).
pub fn data_dir() -> PathBuf {
    data_dir_from(std::env::var_os("ProgramData"))
}

fn data_dir_from(program_data: Option<OsString>) -> PathBuf {
    let base = program_data.map_or_else(|| PathBuf::from(r"C:\ProgramData"), PathBuf::from);
    base.join("DualLink")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn data_dir_uses_program_data_when_set() {
        let dir = data_dir_from(Some(OsString::from(r"D:\CustomData")));
        assert_eq!(dir, PathBuf::from(r"D:\CustomData").join("DualLink"));
    }

    #[test]
    fn data_dir_falls_back_to_default_program_data() {
        let dir = data_dir_from(None);
        assert_eq!(dir, PathBuf::from(r"C:\ProgramData").join("DualLink"));
    }

    #[test]
    fn data_dir_ends_with_duallink() {
        assert_eq!(data_dir().file_name().and_then(|name| name.to_str()), Some("DualLink"));
    }
}
