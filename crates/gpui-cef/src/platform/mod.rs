//! Backend selection. `init` / `Runtime` / `Webview` are swapped per platform.

#[cfg(target_os = "macos")]
#[path = "cef/mod.rs"]
mod imp;

#[cfg(target_os = "windows")]
#[path = "wry/mod.rs"]
mod imp;

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
#[path = "unsupported.rs"]
mod imp;

pub use imp::{init, EphemeralStore, Runtime, Webview};

#[cfg(target_os = "macos")]
pub use imp::devtools_pipe as devtools;
#[cfg(target_os = "macos")]
pub use imp::profile_ready;

/// Whether sign-ins can be saved: the CEF in use is one built with the patches
/// in `patches/cef`, and [`Webview::password_prompt`] can have something to
/// say. Known once [`Runtime::start`] has returned.
pub fn saves_passwords() -> bool {
    #[cfg(target_os = "macos")]
    return imp::passwords::connected();
    #[cfg(not(target_os = "macos"))]
    false
}

/// Whether the browser can float a page's video by itself, with no click
/// given to the page: the CEF in use is one built with the patches in
/// `patches/cef`. Known once [`Runtime::start`] has returned.
pub fn floats_videos() -> bool {
    #[cfg(target_os = "macos")]
    return imp::float::connected();
    #[cfg(not(target_os = "macos"))]
    false
}

/// The engine's versions, CEF's and then Chromium's: `("156.0.31+ge603d97",
/// "156.0.8078.100")`. They are the ones the `cef` crate's bindings were made
/// for, which the framework in the bundle has to match to load at all. `None`
/// where the backend is not Chromium.
pub fn engine_version() -> Option<(&'static str, &'static str)> {
    #[cfg(target_os = "macos")]
    return std::ffi::CStr::from_bytes_until_nul(cef::sys::CEF_VERSION)
        .ok()
        .and_then(|version| version.to_str().ok())
        .and_then(split_cef_version);
    #[cfg(not(target_os = "macos"))]
    None
}

/// `156.0.31+ge603d97+chromium-156.0.8078.100`, CEF's way of writing both, as
/// `("156.0.31+ge603d97", "156.0.8078.100")`.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn split_cef_version(version: &str) -> Option<(&str, &str)> {
    let (cef, chromium) = version.split_once("+chromium-")?;
    (!cef.is_empty() && !chromium.is_empty()).then_some((cef, chromium))
}

/// Only the CEF backend has profiles, so there is nothing to wait for.
#[cfg(not(target_os = "macos"))]
pub fn profile_ready(_path: &std::path::Path) -> bool {
    true
}

/// Extensions are a Chromium feature, and only the CEF backend has Chromium.
#[cfg(not(target_os = "macos"))]
pub mod devtools {
    use std::path::{Path, PathBuf};

    const UNSUPPORTED: &str = "extensions are not supported on this platform";

    pub fn load(_path: &Path) -> Result<String, String> {
        Err(UNSUPPORTED.into())
    }

    pub fn unload(_id: &str) -> Result<(), String> {
        Err(UNSUPPORTED.into())
    }

    pub fn loaded() -> Result<Vec<(String, PathBuf)>, String> {
        Err(UNSUPPORTED.into())
    }

    pub fn capture_page(
        _target: &str,
        _format: &str,
        _quality: Option<u8>,
    ) -> Result<String, String> {
        Err(UNSUPPORTED.into())
    }

    /// There is no page to attach to: see the CEF backend's.
    pub struct Session {
        _never: (),
    }

    impl Session {
        pub fn attach(_target: &str) -> Result<Self, String> {
            Err("DevTools is not supported on this platform".into())
        }

        pub fn id(&self) -> &str {
            ""
        }

        pub fn call(
            &self,
            _method: &str,
            _params: serde_json::Value,
            _timeout: std::time::Duration,
        ) -> Result<serde_json::Value, String> {
            Err("DevTools is not supported on this platform".into())
        }

        pub fn events(
            &self,
        ) -> Result<std::sync::mpsc::Receiver<crate::devtools_router::Event>, String> {
            Err("DevTools is not supported on this platform".into())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cef_and_chromium_versions_come_apart() {
        assert_eq!(
            split_cef_version("156.0.31+ge603d97+chromium-156.0.8078.100"),
            Some(("156.0.31+ge603d97", "156.0.8078.100"))
        );
        assert_eq!(split_cef_version("156.0.31"), None);
        assert_eq!(split_cef_version("+chromium-1"), None);
    }
}
