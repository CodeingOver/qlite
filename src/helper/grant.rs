//! The grant rule for a Viewer in an AppContainer: which file the Helper may open for it
//! (`handover::FILE_REQUEST`), and which of its given files the Viewer names as the anchor.
//!
//! Such a Viewer opens nothing of the user's by name. It names an *anchor*, a handle it was
//! given, and the Helper reads where that file really is from the handle; this module then
//! says what the request may reach from there. Pure: the Helper's broker (`win/container.rs`)
//! reads the anchor's path, opens what is granted and shows the one question, and the Viewer
//! picks its anchor with [`anchor_for`], so both sides follow one rule.
//!
//! Paths are Windows paths written as text (`C:\x\a.txt`, `\\server\share\a.txt`), split on
//! `\` and `/` here, so the rule reads the same on any platform the tests run on.

use std::path::{Path, PathBuf};

use crate::handover::FileKind;

/// The anchor, as the Helper found it from the handle: where it really is, and whether it is a
/// folder.
#[derive(Clone, Copy, Debug)]
pub struct Anchor<'a> {
    pub real: &'a str,
    pub is_dir: bool,
}

/// What the Helper may do for a request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Grant {
    /// Open this file or folder as it is (it was given by this Helper before, or it is the
    /// anchor's own folder).
    Open(PathBuf),
    /// Open a subfolder strictly inside the folder anchor `root`, refusing symbolic links,
    /// junctions, and any final path that escapes `root`.
    OpenSubfolder { root: PathBuf, path: PathBuf },
    /// Open a regular file strictly inside the folder anchor `root`, refusing symbolic links,
    /// junctions, and any final path that escapes `root`.
    OpenChildFile { root: PathBuf, path: PathBuf },
    /// Open this file beside the anchor, refusing a symbolic link or junction there.
    OpenBeside(PathBuf),
    /// Resolve `link` from the document `from` by the link rules; open it only if the target
    /// still names a picture ([`is_picture`]).
    Picture { from: PathBuf, link: PathBuf },
    /// Ask the user whether the document `from` may load pictures from other computers.
    AskUser { from: PathBuf },
    /// Nothing, and why (for the debug log).
    Refuse(Refusal),
}

/// Why a request was refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refusal {
    /// The request named no anchor, or a handle that is no file on a disk.
    NoAnchor,
    /// A file that is neither the anchor, its Mark of the Web nor a checksum file for it.
    NotBeside,
    /// A folder other than the anchor's own.
    OtherFolder,
    /// Pictures asked for by a file that doesn't link pictures by path.
    LinksNoPictures,
    /// A "picture" that isn't one, by its extension.
    NotAPicture,
}

impl Refusal {
    /// A short reason for the debug log.
    pub fn reason(self) -> &'static str {
        match self {
            Refusal::NoAnchor => "no anchor",
            Refusal::NotBeside => "not beside the anchor",
            Refusal::OtherFolder => "not the anchor's folder",
            Refusal::LinksNoPictures => "the anchor links no pictures",
            Refusal::NotAPicture => "not a picture",
        }
    }
}

/// The rule: what request `kind` for `request` (a path, or for
/// [`FileKind::AllowServers`] the computers) may reach from `anchor`. `given_by_us` says the
/// Helper gave the Viewer `request` itself before (a pinned window's file, asked for again by
/// name after an editor replaced it).
pub fn grant(kind: FileKind, request: &str, anchor: Option<Anchor<'_>>, given_by_us: bool) -> Grant {
    use Refusal::*;
    match kind {
        FileKind::File | FileKind::Folder | FileKind::Any if given_by_us => Grant::Open(PathBuf::from(request)),
        // One question where a file and then a folder would be two waits: the file's rule,
        // and where that refuses, the folder's.
        FileKind::Any => match grant(FileKind::File, request, anchor, false) {
            Grant::Refuse(_) => grant(FileKind::Folder, request, anchor, false),
            granted => granted,
        },
        FileKind::File => {
            let Some(anchor) = anchor else { return Grant::Refuse(NoAnchor) };
            let Some((dir, own)) = split(anchor.real) else { return Grant::Refuse(NoAnchor) };
            if anchor.is_dir {
                let folder = trim(anchor.real);
                return match descendant_rel(folder, request) {
                    Some(rel) => Grant::OpenChildFile {
                        root: PathBuf::from(folder),
                        path: PathBuf::from(join(folder, &rel)),
                    },
                    None => Grant::Refuse(NotBeside),
                };
            }
            // Only the name is taken from the request: the folder is always the anchor's.
            let Some((_, name)) = split(request) else { return Grant::Refuse(NotBeside) };
            if !beside(own, name) {
                return Grant::Refuse(NotBeside);
            }
            Grant::OpenBeside(PathBuf::from(join(dir, name)))
        }
        FileKind::Folder => {
            let Some(anchor) = anchor else { return Grant::Refuse(NoAnchor) };
            let folder = match anchor.is_dir {
                true => trim(anchor.real),
                false => match split(anchor.real) {
                    Some((dir, _)) => dir,
                    None => return Grant::Refuse(NoAnchor),
                },
            };
            // Only ever that folder (by last name, for mapped drives), or — when the anchor
            // itself is a previewed folder — a strict subfolder beneath it (no `..`, no links).
            let name = |p: &str| split(p).map(|(_, n)| n.to_lowercase()).filter(|n| !n.is_empty());
            match name(folder) {
                Some(n) if name(request).as_ref() == Some(&n) => Grant::Open(PathBuf::from(folder)),
                Some(_) if anchor.is_dir => match descendant_rel(folder, request) {
                    Some(rel) => Grant::OpenSubfolder {
                        root: PathBuf::from(folder),
                        path: PathBuf::from(join(folder, &rel)),
                    },
                    None => Grant::Refuse(OtherFolder),
                },
                _ => Grant::Refuse(OtherFolder),
            }
        }
        FileKind::Picture => {
            let Some(anchor) = anchor else { return Grant::Refuse(NoAnchor) };
            if !links_pictures(Path::new(anchor.real)) {
                return Grant::Refuse(LinksNoPictures);
            }
            if !is_picture(Path::new(request)) {
                return Grant::Refuse(NotAPicture);
            }
            Grant::Picture { from: PathBuf::from(anchor.real), link: PathBuf::from(request) }
        }
        FileKind::AllowServers => {
            let Some(anchor) = anchor else { return Grant::Refuse(NoAnchor) };
            match links_pictures(Path::new(anchor.real)) {
                true => Grant::AskUser { from: PathBuf::from(anchor.real) },
                false => Grant::Refuse(LinksNoPictures),
            }
        }
    }
}

/// Whether `name` is a file the anchor `own` may reach beside it: itself (a pinned window's
/// file, saved again), its Mark of the Web, or a checksum file listing it.
fn beside(own: &str, name: &str) -> bool {
    let zone = format!("{own}{}", crate::copy_out::ZONE_STREAM);
    name.eq_ignore_ascii_case(own) || name.eq_ignore_ascii_case(&zone) || crate::documents::program::hash::is_sums_file(own, name)
}

/// Whether the file at `path` is a document that links pictures by path.
pub fn links_pictures(path: &Path) -> bool {
    let ext = crate::documents::extension(path);
    crate::documents::markdown::EXTENSIONS.contains(&ext.as_str()) || matches!(ext.as_str(), "svg" | "ipynb")
}

/// Whether `path` names a picture, by its extension.
pub fn is_picture(path: &Path) -> bool {
    let ext = crate::documents::extension(path);
    crate::documents::image::EXTENSIONS.contains(&ext.as_str()) || ext == "svg"
}

/// The relative backslash-joined path of `target` strictly beneath `root`, or `None` if it is
/// not a descendant or contains traversal segments (`.`, `..`, empty, drive colon).
pub fn descendant_rel(root: &str, target: &str) -> Option<String> {
    let root = trim(root);
    let target = trim(target);
    let mut rc = root.chars();
    let mut tc = target.chars();
    for r in rc.by_ref() {
        let t = tc.next()?;
        let eq = r == t || (is_sep(r) && is_sep(t)) || r.to_lowercase().eq(t.to_lowercase());
        if !eq {
            return None;
        }
    }
    let rest = tc.as_str();
    let rest = if root.ends_with(is_sep) { rest } else { rest.strip_prefix(is_sep)? };
    let parts: Vec<&str> = rest.split(is_sep).collect();
    if parts.is_empty() || parts.iter().any(|p| p.is_empty() || *p == "." || *p == ".." || p.contains(':')) {
        return None;
    }
    Some(parts.join("\\"))
}

/// The Viewer's side: which of its given files (`given`, newest last) to name as the anchor
/// for request `kind` of `path`, as an index into `given`. The one the Helper's rule judges
/// from: the file itself; for a folder, a file directly inside it or an ancestor folder; for a
/// file, one beside it (for either kind, one beside it, else one inside it); for anything else,
/// or when none fits (the path may reach the file another way, a mapped drive say, which the
/// Helper sees through), the newest.
pub fn anchor_for(given: &[&Path], kind: FileKind, path: &Path) -> Option<usize> {
    let path = path.to_string_lossy();
    let texts: Vec<_> = given.iter().map(|p| p.to_string_lossy()).collect();
    let newest = |f: &dyn Fn(&str) -> bool| texts.iter().rposition(|t| f(t));
    let parent = |p: &str| split(p).map(|(d, _)| d.to_string());
    let itself = newest(&|t| same(t, &path));
    let inside = || newest(&|t| parent(t).is_some_and(|d| same(&d, &path)));
    let ancestor = || newest(&|t| descendant_rel(t, &path).is_some());
    let beside = || newest(&|t| parent(t).zip(parent(&path)).is_some_and(|(a, b)| same(&a, &b)));
    let near = match kind {
        FileKind::Folder => inside().or_else(ancestor),
        FileKind::File => beside().or_else(ancestor),
        FileKind::Any => beside().or_else(inside).or_else(ancestor),
        _ => None,
    };
    itself.or(near).or(given.len().checked_sub(1))
}

/// Whether two paths name the same file, ignoring case and a trailing separator.
pub fn same(a: &str, b: &str) -> bool {
    let (a, b) = (trim(a), trim(b));
    a.len() == b.len() && a.chars().zip(b.chars()).all(|(x, y)| x == y || (is_sep(x) && is_sep(y)) || x.to_lowercase().eq(y.to_lowercase()))
}

/// The paths a broker remembers giving: at most `cap`, newest last, matched by [`same`].
#[derive(Debug, Default)]
pub struct Given {
    paths: Vec<String>,
}

impl Given {
    pub const CAP: usize = 32;

    pub const fn new() -> Self {
        Given { paths: Vec::new() }
    }

    pub fn note(&mut self, path: &str) {
        self.paths.retain(|p| !same(p, path));
        if self.paths.len() >= Self::CAP {
            self.paths.remove(0);
        }
        self.paths.push(path.to_string());
    }

    pub fn contains(&self, path: &str) -> bool {
        self.paths.iter().any(|p| same(p, path))
    }
}

/// `name` in folder `dir`.
fn join(dir: &str, name: &str) -> String {
    match dir.ends_with(is_sep) {
        true => format!("{dir}{name}"),
        false => format!("{dir}\\{name}"),
    }
}

fn is_sep(c: char) -> bool {
    c == '\\' || c == '/'
}

/// `path` without a trailing separator, unless it is a drive's root (`C:\`).
fn trim(path: &str) -> &str {
    let t = path.trim_end_matches(is_sep);
    if t.len() == 2 && t.ends_with(':') {
        path
    } else {
        t
    }
}

/// The folder and the last name of `path`, or None when it has no folder part.
fn split(path: &str) -> Option<(&str, &str)> {
    let path = trim(path);
    let at = path.rfind(is_sep)?;
    let (dir, name) = (&path[..at], &path[at + 1..]);
    // `C:\a` splits as `C:` + `a`: the folder is the root, `C:\`.
    let dir = if dir.len() == 2 && dir.ends_with(':') { &path[..at + 1] } else { dir };
    (!dir.is_empty() && !name.is_empty()).then_some((dir, name))
}
