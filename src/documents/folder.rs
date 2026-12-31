//! Folders: a [`listing`] of the folder's contents (name, size, date). `open` only opens the
//! directory; the listing reads its first entries when first viewed and counts the rest on a
//! thread, so a network folder with 100,000 files neither stalls the Preview nor fills its
//! memory.

use std::{path::Path, sync::Arc};

use super::{
    listing::{self, Cost, Whole},
    Document, Format, OpenContext,
};

pub use super::listing::{Entry, CAP};

pub const EXTENSIONS: &[&str] = &[];

pub const FORMAT: Format = Format { name: "folder", extensions: EXTENSIONS, folders: true, open };

fn open(path: &Path, ctx: &OpenContext) -> Result<Box<dyn Document>, String> {
    let root_links = Arc::new(std::sync::Mutex::new(std::collections::HashSet::new()));
    let entries = list(path, Some(Arc::clone(&root_links)))?;
    let p = path.to_path_buf();
    let again: listing::Again = Arc::new(move || list(&p, None));
    let root = path.to_path_buf();
    let list_sub: listing::ListSub = Arc::new(move |rel, limit| list_children(&root, rel, limit));
    Ok(listing::new_folder(path.to_path_buf(), entries, list_sub, root_links, ctx, again))
}

/// The folder's entries, in the order the directory gives them.
fn list(
    path: &Path,
    links: Option<Arc<std::sync::Mutex<std::collections::HashSet<String>>>>,
) -> Result<Box<dyn listing::Entries>, String> {
    let entries = super::file_access::list_folder(path).map_err(|e| format!("This folder can't be read: {e}"))?;
    Ok(Box::new(Whole(entries.map(move |e| {
        if e.is_link {
            if let Some(links) = &links {
                links.lock().unwrap_or_else(|p| p.into_inner()).insert(e.name.clone());
            }
        }
        Entry { name: e.name, is_dir: e.is_dir, size: e.size, modified: e.modified, local: None }
    }))))
}

/// Direct children of subfolder `rel` (slash-separated, relative to `root`), up to `limit`.
fn list_children(root: &Path, rel: &str, limit: usize) -> Result<Vec<listing::DirChild>, String> {
    let mut target = root.to_path_buf();
    if !rel.is_empty() {
        for part in rel.split('/') {
            if part.is_empty() || part == "." || part == ".." || part.contains(['\\', ':']) {
                return Err("Invalid subfolder path".to_string());
            }
            target.push(part);
        }
    }
    let entries = super::file_access::list_folder(&target).map_err(|e| format!("This folder can't be read: {e}"))?;
    Ok(entries
        .take(limit)
        .map(|e| listing::DirChild {
            entry: Entry { name: e.name, is_dir: e.is_dir, size: e.size, modified: e.modified, local: None },
            is_link: e.is_link,
        })
        .collect())
}

/// A folder listing of `entries`, in the order the directory gives them (no "Show all").
pub fn from_entries(entries: impl Iterator<Item = Entry> + Send + 'static, ctx: &OpenContext) -> Box<dyn Document> {
    listing::new(Whole(entries), Cost::Cheap, "folder", "This folder is empty", ctx)
}
