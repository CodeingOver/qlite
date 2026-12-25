//! Offline build: WinHTTP and all GitHub update requests are removed.
//! Only browser URL opening (`open_url`) for explicit user clicks and the
//! packaged-app check remain; `--admin-update` still supports local zip files
//! and rollbacks without any network access.

use qlite::update::run::{Progress, ReleaseSource};
use qlite::update::{Channel, Files, Version};
use windows::{
    core::{w, PCWSTR},
    Win32::{
        System::Com::{CoInitializeEx, COINIT_APARTMENTTHREADED},
        UI::{Shell::ShellExecuteW, WindowsAndMessaging::SW_SHOWNORMAL},
    },
};

/// Whether this is a Microsoft Store (MSIX) copy, which the Store updates.
pub fn packaged() -> bool {
    super::package::packaged()
}

/// Opens `url` in the user's browser.
pub fn open_url(url: &str) {
    let url: Vec<u16> = url.encode_utf16().chain(Some(0)).collect();
    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        ShellExecuteW(None, w!("open"), PCWSTR(url.as_ptr()), PCWSTR::null(), PCWSTR::null(), SW_SHOWNORMAL);
    }
}

/// Disabled in offline builds: refuses online release checks or downloads.
pub struct GitHub {
    pub known: Option<Version>,
    pub channel: Channel,
}

impl ReleaseSource for GitHub {
    fn name(&self) -> String {
        "GitHub (disabled)".to_string()
    }

    fn chosen(&self) -> bool {
        false
    }

    fn version(&mut self, _progress: &mut dyn FnMut(Progress)) -> Result<Version, String> {
        let _ = (self.known, self.channel);
        Err("online updates are disabled in this offline build; pass a local zip instead".to_string())
    }

    fn files(&mut self, _version: Version, _progress: &mut dyn FnMut(Progress)) -> Result<Files, String> {
        Err("online updates are disabled in this offline build; pass a local zip instead".to_string())
    }
}
