//! Platform detection.

use std::env;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Platform {
    MacOs,
    Linux,
    Wsl,
    Windows,
    Unknown,
}

impl Platform {
    pub fn detect() -> Self {
        // Test seam, compiled out of release builds: lets the suite exercise
        // the macOS code paths (against a fake Keychain) on any host, and the
        // file-backend paths on a Mac.
        #[cfg(debug_assertions)]
        if let Ok(v) = env::var("CSWAP_TEST_PLATFORM") {
            match v.as_str() {
                "macos" => return Platform::MacOs,
                "linux" => return Platform::Linux,
                "wsl" => return Platform::Wsl,
                "windows" => return Platform::Windows,
                _ => {}
            }
        }
        if cfg!(target_os = "macos") {
            Platform::MacOs
        } else if cfg!(windows) {
            Platform::Windows
        } else if cfg!(target_os = "linux") {
            if env::var_os("WSL_DISTRO_NAME").is_some_and(|v| !v.is_empty()) {
                Platform::Wsl
            } else {
                Platform::Linux
            }
        } else {
            Platform::Unknown
        }
    }

    pub fn is_macos(self) -> bool {
        self == Platform::MacOs
    }
}
