//! "Open in its default app" (see `qlite::open_file`): the Viewer asks the Helper, which
//! opens the file only if it handed that Viewer that very file and Windows doesn't count its
//! type as dangerous.

use std::{path::Path, sync::Mutex};

use qlite::open_file::{self, OpenRequest, EDIT_IN_NOTEPAD, OPEN_FILE};
use windows::{
    core::{w, PCWSTR},
    Win32::{
        Foundation::HWND,
        Storage::FileSystem::{GetFileAttributesW, FILE_ATTRIBUTE_DIRECTORY, INVALID_FILE_ATTRIBUTES},
        System::Com::{CoInitializeEx, COINIT_APARTMENTTHREADED},
        UI::{
            Shell::{AssocIsDangerous, ShellExecuteW},
            WindowsAndMessaging::{AllowSetForegroundWindow, GetWindowThreadProcessId, SW_SHOWNORMAL},
        },
    },
};

/// Configured custom text and folder editors (`[view] editor`, `[view] folder_editor`) held by
/// the Helper (or standalone Viewer). Never taken from a sandboxed Viewer's IPC payload.
static EDITOR: Mutex<Option<String>> = Mutex::new(None);
static FOLDER_EDITOR: Mutex<Option<String>> = Mutex::new(None);

/// Updates the custom text and folder editor paths from settings.
pub fn set_editors(editor: Option<String>, folder_editor: Option<String>) {
    *EDITOR.lock().unwrap_or_else(|p| p.into_inner()) = editor.and_then(|e| open_file::valid_editor(&e));
    *FOLDER_EDITOR.lock().unwrap_or_else(|p| p.into_inner()) = folder_editor.and_then(|e| open_file::valid_editor(&e));
}

fn configured_editor() -> Option<String> {
    EDITOR.lock().unwrap_or_else(|p| p.into_inner()).clone()
}

fn configured_folder_editor() -> Option<String> {
    FOLDER_EDITOR.lock().unwrap_or_else(|p| p.into_inner()).clone()
}

/// Whether the title bar offers Open for `path`.
pub fn offered(path: &Path) -> bool {
    open_file::offered(path)
}

/// Whether `path` may be opened by Edit (`E`) in an editor executable.
pub fn edit_offered(path: &Path) -> bool {
    open_file::edit_offered(path)
}

/// The Viewer: asks the Helper to open `path`, which this window shows. True if it was taken
/// (or, with no Helper and no sandbox, opened here).
pub fn ask(hwnd: HWND, path: &Path) -> bool {
    ask_tag(hwnd, path, OPEN_FILE, offered, |p| spawn_open(p, None))
}

/// The Viewer: asks the Helper to open text file `path` in the configured text editor, or
/// folder `path` in the configured folder editor.
pub fn ask_edit(hwnd: HWND, path: &Path) -> bool {
    ask_tag(hwnd, path, EDIT_IN_NOTEPAD, edit_offered, |p| spawn_edit(p, None))
}

fn ask_tag(hwnd: HWND, path: &Path, tag: usize, allow: fn(&Path) -> bool, direct: fn(std::path::PathBuf) -> bool) -> bool {
    if !allow(path) {
        return false;
    }
    if let Some(helper) = super::instance::helper_window() {
        unsafe {
            // The app that opens may come to the front: the click that asked was the user's.
            let mut pid = 0;
            GetWindowThreadProcessId(helper, Some(&mut pid));
            let _ = AllowSetForegroundWindow(pid);
        }
        let data = open_file::request(hwnd.0 as isize, path);
        if super::instance::send(helper, tag, Some(Path::new(&data))) {
            return true;
        }
    }
    // No Helper took it: a Viewer with the user's full rights may open it itself.
    if super::sandbox::active() || super::container::active() {
        return false;
    }
    direct(path.to_path_buf())
}

/// The Helper got [`OPEN_FILE`] (spelling checked): opens the file if `req.hwnd` is a Preview
/// of ours that it handed `req.path` (or a verified descendant inside a shown folder). On the
/// keyboard hook's thread: quick checks only; verification and opening run on a thread of its own.
pub fn requested(req: OpenRequest) -> bool {
    let Some(pid) = super::copy_out::our_preview(HWND(req.hwnd as *mut _)) else { return false };
    let Some(root) = super::copy_out::authorized_root(pid, &req.path) else { return false };
    spawn_open(req.path, root)
}

/// The Helper got [`EDIT_IN_NOTEPAD`] (spelling checked): opens `req.path` in the configured
/// text editor (or Notepad by default), or configured folder editor for directories, if
/// `req.hwnd` is a Preview of ours that it handed `req.path` (or a verified descendant).
pub fn requested_edit(req: OpenRequest) -> bool {
    let Some(pid) = super::copy_out::our_preview(HWND(req.hwnd as *mut _)) else { return false };
    let Some(root) = super::copy_out::authorized_root(pid, &req.path) else { return false };
    spawn_edit(req.path, root)
}

/// Opens `path` in the configured editor on a background thread: for directories, uses only
/// `[view] folder_editor` (never Notepad); for files, passes `path` as data to the editor
/// executable (never `ShellExecuteW`), falling back to `System32\notepad.exe`.
fn spawn_edit(path: std::path::PathBuf, root: Option<std::path::PathBuf>) -> bool {
    if !open_file::edit_offered(&path) {
        return false;
    }
    let editor = configured_editor();
    let folder_editor = configured_folder_editor();
    std::thread::Builder::new()
        .name("edit-text".into())
        .stack_size(256 << 10)
        .spawn(move || unsafe {
            let path = match root {
                Some(ref r) => match super::container::verify_descendant(r, &path) {
                    Some(real) if open_file::edit_offered(&real) => real,
                    _ => return,
                },
                None => path,
            };
            let file: Vec<u16> = path.as_os_str().to_string_lossy().encode_utf16().chain(Some(0)).collect();
            let attrs = GetFileAttributesW(PCWSTR(file.as_ptr()));
            if attrs == INVALID_FILE_ATTRIBUTES {
                return;
            }
            if attrs & FILE_ATTRIBUTE_DIRECTORY.0 != 0 {
                if folder_editor.is_some() {
                    super::tray::open_folder_in_editor(folder_editor.as_deref(), &path);
                }
                return;
            }
            super::tray::open_in_editor(editor.as_deref(), &path);
        })
        .is_ok()
}

/// Opens `path` with its type's default app, on a thread of its own (starting an app can be
/// slow), unless Windows counts the type as dangerous.
fn spawn_open(path: std::path::PathBuf, root: Option<std::path::PathBuf>) -> bool {
    if !open_file::offered(&path) {
        return false;
    }
    // ShellExecute needs more than the usual small stack.
    std::thread::Builder::new()
        .name("open-file".into())
        .stack_size(256 << 10)
        .spawn(move || unsafe {
            let path = match root {
                Some(ref r) => match super::container::verify_descendant(r, &path) {
                    Some(real) if open_file::offered(&real) => real,
                    _ => return,
                },
                None => path,
            };
            let file: Vec<u16> = path.as_os_str().to_string_lossy().encode_utf16().chain(Some(0)).collect();
            let attrs = GetFileAttributesW(PCWSTR(file.as_ptr()));
            if attrs == INVALID_FILE_ATTRIBUTES {
                return;
            }
            let is_dir = attrs & FILE_ATTRIBUTE_DIRECTORY.0 != 0;
            let verb = if is_dir {
                // Always open folders with "explore" so a sibling `folder.exe` can never run.
                w!("explore")
            } else {
                // Extensionless regular files can resolve to a sibling `name.exe`/`name.bat`
                // via PATHEXT inside ShellExecuteW; require a normalized non-dangerous extension.
                let Some(raw_ext) = path.extension().and_then(|e| e.to_str()) else { return };
                let clean = raw_ext.trim_end_matches(['.', ' ']);
                if clean.is_empty() {
                    return;
                }
                let ext: Vec<u16> = format!(".{clean}").encode_utf16().chain(Some(0)).collect();
                if AssocIsDangerous(PCWSTR(ext.as_ptr())).as_bool() {
                    return;
                }
                PCWSTR::null()
            };
            let dir: Vec<u16> = path.parent().map(|p| p.as_os_str().to_string_lossy().into_owned()).unwrap_or_default().encode_utf16().chain(Some(0)).collect();
            let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
            ShellExecuteW(None, verb, PCWSTR(file.as_ptr()), PCWSTR::null(), PCWSTR(dir.as_ptr()), SW_SHOWNORMAL);
        })
        .is_ok()
}
