//! "Open in its default app" from a Preview's title bar. Platform-free: which files are
//! offered, and the message a Viewer sends the Helper to ask.
//!
//! A sandboxed Viewer can't start programs, so the Helper opens the file. A Viewer that a
//! harmful file has taken over could send that message too, so what the Helper may do is
//! narrow: open the one file it handed that Viewer, with that file type's default app, and
//! never a program or script (opening one runs it). This list keeps the button off such
//! files; the Helper checks again with Windows' own list of dangerous types.

use std::path::{Path, PathBuf};

/// Viewer -> Helper: open the file this Preview shows in its default app. The data is
/// [`request`]. Answered 1 if taken.
pub const OPEN_FILE: usize = 0x716c_6f66; // "qlof"

/// Viewer -> Helper: open the text file this Preview shows in Notepad. The data is
/// [`request`]. Answered 1 if taken.
pub const EDIT_IN_NOTEPAD: usize = 0x716c_656e; // "qlen"

/// Document kinds shown as plain/formatted text where "Edit in Notepad" makes sense.
pub fn editable_kind(kind: &str) -> bool {
    matches!(kind, "text" | "markdown" | "csv")
}

/// Types whose default action runs code, or hands the file to something that does. Lower
/// case, without the dot. Windows' `AssocIsDangerous` is asked as well, in the Helper.
const PROGRAMS: &[&str] = &[
    "exe", "com", "scr", "pif", "cpl", "msc", "msi", "msp", "mst", "msu", "appx", "msix", "appxbundle", "msixbundle", "appinstaller", "bat", "cmd",
    "ps1", "ps1xml", "ps2", "ps2xml", "psc1", "psc2", "psd1", "psm1", "vb", "vbe", "vbs", "js", "jse", "ws", "wsc", "wsf", "wsh", "hta", "jar", "lnk",
    "url", "website", "scf", "shb", "shs", "reg", "inf", "ins", "isp", "application", "appref-ms", "appcontent-ms", "gadget", "settingcontent-ms",
    "msh", "msh1", "msh2", "mshxml", "msh1xml", "msh2xml", "chm", "hlp", "dll", "ocx", "sys", "drv", "library-ms", "search-ms", "searchconnector-ms",
    "diagcab", "xbap", "xll", "py", "pyw", "pyc", "pyo", "pyz", "pyzw", "pl", "rb", "sh", "bash", "ade", "adp", "mde", "mdb", "accde", "grp", "crt",
    "der", "cer", "p7b", "pfx", "iqy", "slk", "theme", "themepack", "deskthemepack", "mof", "jnlp", "vhd", "vhdx", "iso", "img", "rdp", "sct",
];

/// Whether the title bar offers Open for `path`: not a program or script (by name only:
/// nothing is read). A folder is offered: it opens in Explorer.
pub fn offered(path: &Path) -> bool {
    let Some(raw) = path.to_str() else { return false };
    // Refuse verbatim/device prefixes and NTFS alternate data streams (`:` past the drive).
    if raw.starts_with(r"\\?\") || raw.starts_with(r"\\.\") || raw.contains('\0') {
        return false;
    }
    let after_drive = if raw.as_bytes().get(1) == Some(&b':') { &raw[2..] } else { raw };
    if after_drive.contains(':') {
        return false;
    }
    // Windows strips trailing dots and spaces when resolving names in ShellExecuteW; reject
    // them so `evil.exe.` or `evil.exe ` can't slip past the extension check.
    let trimmed = raw.trim_end_matches(['\\', '/']);
    let leaf = trimmed.rsplit(['\\', '/']).next().unwrap_or(trimmed);
    if leaf.ends_with(['.', ' ']) {
        return false;
    }
    match Path::new(leaf).extension().and_then(|e| e.to_str()) {
        Some(ext) => {
            let ext = ext.trim_end_matches(['.', ' ']).to_ascii_lowercase();
            !ext.is_empty() && !PROGRAMS.contains(&ext.as_str())
        }
        None => true,
    }
}

/// What an [`OPEN_FILE`] message asks for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OpenRequest {
    /// The Viewer's window: the Helper finds its process, and opens only what it handed it.
    pub hwnd: isize,
    pub path: PathBuf,
}

/// The data of an [`OPEN_FILE`] message: `hwnd|path`.
pub fn request(hwnd: isize, path: &Path) -> String {
    format!("{hwnd}|{}", path.display())
}

/// The request in an [`OPEN_FILE`] message, or `None`: malformed, a path not spelled like a
/// previewed file, or a type that isn't [`offered`]. Spelling only: nothing is opened here.
pub fn parse(data: &str) -> Option<OpenRequest> {
    let (hwnd, path) = data.split_once('|')?;
    let hwnd = hwnd.parse().ok().filter(|&h: &isize| h != 0)?;
    let path = crate::helper::intake::preview_path(path)?;
    offered(&path).then_some(OpenRequest { hwnd, path })
}

/// Validates and normalizes a configured custom text editor path: must be an absolute path on
/// a local drive ending in `.exe` (no UNC/network shares, relative names, scripts like
/// `.bat`/`.cmd`, alternate data streams, `..` segments, quotes, or control characters).
pub fn valid_editor(raw: &str) -> Option<String> {
    if raw.bytes().any(|b| b < 0x20 || b == 0x7f || b == b'"') {
        return None;
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > 1024 {
        return None;
    }
    let norm = trimmed.replace('/', "\\");
    let b = norm.as_bytes();
    if b.len() <= 3 || !b[0].is_ascii_alphabetic() || b[1] != b':' || b[2] != b'\\' {
        return None;
    }
    let rest = &norm[3..];
    if rest.contains(':') {
        return None;
    }
    let parts: Vec<&str> = rest.split('\\').collect();
    if parts.is_empty() || parts.iter().any(|p| p.is_empty() || *p == "." || *p == "..") {
        return None;
    }
    let leaf = *parts.last()?;
    if leaf.ends_with(['.', ' ']) {
        return None;
    }
    let (stem, ext) = leaf.rsplit_once('.')?;
    if stem.is_empty() || !ext.eq_ignore_ascii_case("exe") {
        return None;
    }
    Some(norm)
}

/// Short display name of a configured editor path (its file stem without `.exe`), e.g.
/// `C:\Program Files\Notepad++\notepad++.exe` -> `Some("notepad++")`.
pub fn editor_name(path: &str) -> Option<&str> {
    let trimmed = path.trim().trim_end_matches(['\\', '/']);
    let leaf = trimmed.rsplit(['\\', '/']).next().unwrap_or(trimmed);
    let (stem, ext) = leaf.rsplit_once('.')?;
    (!stem.is_empty() && ext.eq_ignore_ascii_case("exe")).then_some(stem)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn documents_are_offered_and_programs_are_not() {
        for ok in [r"C:\a\report.pdf", r"C:\a\Deck.PPTX", r"C:\a\notes", r"\\fs01\share\photo.jpg"] {
            assert!(offered(Path::new(ok)), "{ok}");
        }
        for no in [r"C:\a\setup.exe", r"C:\a\run.CMD", r"C:\a\x.ps1", r"C:\a\link.lnk", r"C:\a\page.hta", r"C:\a\pkg.msi", r"C:\a\x.js"] {
            assert!(!offered(Path::new(no)), "{no}");
        }
    }

    #[test]
    fn a_request_round_trips_and_refuses_programs_and_odd_paths() {
        let data = request(1234, Path::new(r"C:\docs\a|b.pdf"));
        assert_eq!(parse(&data), Some(OpenRequest { hwnd: 1234, path: PathBuf::from(r"C:\docs\a|b.pdf") }));
        assert_eq!(parse(r"1234|C:\docs\setup.exe"), None);
        assert_eq!(parse(r"0|C:\docs\a.pdf"), None);
        assert_eq!(parse(r"1234|docs\a.pdf"), None);
        assert_eq!(parse(r"1234|\\?\C:\a.pdf"), None);
        assert_eq!(parse("1234"), None);
    }

    #[test]
    fn offered_refuses_ads_trailing_dots_spaces_device_paths_and_extra_programs() {
        for no in [
            r"C:\a\report.pdf:evil.exe",
            r"C:\a\doc.txt:$DATA",
            r"C:\a\evil.exe.",
            r"C:\a\evil.exe ",
            r"C:\a\report.pdf.",
            r"\\?\C:\a\report.pdf",
            r"\\.\C:\a\report.pdf",
            r"C:\a\remote.rdp",
            r"C:\a\script.sct",
            r"C:\a\update.msu",
            r"C:\a\pkg.pyz",
            r"C:\a\pkg.pyzw",
            r"C:\a\item.appcontent-ms",
        ] {
            assert!(!offered(Path::new(no)), "should refuse {no}");
        }
    }

    #[test]
    fn editable_kinds_only_cover_text_documents() {
        for ok in ["text", "markdown", "csv"] {
            assert!(editable_kind(ok), "{ok}");
        }
        for no in ["pdf", "image", "folder", "zip", "video", "audio", "docx", "file-card", "sqlite", "svg"] {
            assert!(!editable_kind(no), "{no}");
        }
        assert_ne!(EDIT_IN_NOTEPAD, OPEN_FILE);
    }

    #[test]
    fn custom_editor_accepts_local_exe_and_refuses_unsafe_paths() {
        assert_eq!(
            valid_editor(r"C:\Program Files\Notepad++\notepad++.exe").as_deref(),
            Some(r"C:\Program Files\Notepad++\notepad++.exe")
        );
        assert_eq!(
            valid_editor("C:/Users/me/AppData/Local/Programs/Microsoft VS Code/Code.EXE").as_deref(),
            Some(r"C:\Users\me\AppData\Local\Programs\Microsoft VS Code\Code.EXE")
        );
        assert_eq!(editor_name(r"C:\Program Files\Notepad++\notepad++.exe"), Some("notepad++"));
        assert_eq!(editor_name(r"C:\Programs\VS Code\Code.exe"), Some("Code"));
        for bad in [
            "",
            "   ",
            "notepad.exe",
            r"bin\code.exe",
            r"C:\Users\me\bin\code.cmd",
            r"C:\tools\edit.bat",
            r"C:\tools\edit.ps1",
            r"C:\tools\edit.lnk",
            r"\\server\share\editor.exe",
            r"\\?\C:\Windows\notepad.exe",
            r"\\.\C:\Windows\notepad.exe",
            r"C:\tools\..\evil.exe",
            r"C:\tools\\evil.exe",
            r"C:\tools\edit.exe:$DATA",
            r"C:\tools\edit.exe.",
            r"C:\tools\.exe",
            "C:\\tools\\edit.exe\n",
            "C:\\tools\\\"edit\".exe",
        ] {
            assert_eq!(valid_editor(bad), None, "should refuse {bad:?}");
        }
    }
}
