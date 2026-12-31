//! Listings: a folder's contents, or an archive's, as rows of name, size and date, folders
//! first, then by name ignoring case. At most [`CAP`] entries are shown; the rest are counted
//! for "and N more", so a network folder or an archive with 100,000 files neither stalls the
//! Preview nor fills its memory.
//!
//! A listing goes through three phases:
//!
//! - **Reading** the first [`CAP`] entries. Cheap sources (a folder, a zip's directory, a
//!   RAR's headers) are read by the first view, there and then. Slow ones (a tar inside gzip,
//!   which has to be decompressed to reach each header) are read on a thread, and each view
//!   shows what has been read so far, so a big file at the front never holds up the window.
//! - **Counting** what is left, on a thread, as "and N+ more". Not for a slow source: counting
//!   it would mean decompressing all of it (a second of CPU for a 36 MB tar.bz2) only to
//!   say how many more there are, so it ends at "and more" once one entry past [`CAP`] is found.
//!   Nor for a plain tar ([`Cost::Headers`]), whose headers are spread through the whole file.
//!
//! A listing that stopped at [`CAP`] offers "Show all", which reads the source again from the
//! start, on a thread, up to [`ALL_CAP`] entries, and counts the rest. It lasts for that
//! preview only, so the next file opens as fast as ever.
//! - **Done**: "and N more", and a note if the source ended early because it is damaged or
//!   encrypted.
//!
//! The thread wakes the window when it has news (at most every [`NEWS_EVERY`], and at each
//! change of phase), so nothing repaints on a timer. Inside an email nothing would repaint it,
//! so there every phase runs at once, before the first view returns. Threads are started
//! through [`OpenContext::background`], which tests set to run jobs inline so every phase runs
//! to the end without waiting.

use std::{
    cmp::Ordering,
    collections::HashMap,
    sync::{
        atomic::{AtomicBool, AtomicU64, AtomicU8, AtomicUsize, Ordering::Relaxed},
        Arc, Mutex,
    },
    time::{Duration, Instant, SystemTime},
};

use std::{
    fs::File,
    io::{BufWriter, Write as _},
    path::{Path, PathBuf},
};

use super::{
    file_card::{self, date_text, size_text},
    locale::CivilTime,
    picture_decoding::{PictureFile, Reader},
    platform::Host,
    theme, Align, Bitmap, Color, Document, Frame, Item, Measure, OpenContext, Rect, Selectable, Size, Steps, TextStyle, Viewport,
};
use crate::handover::CopyOutcome;
use crate::host_frame::mix;

/// Most entries shown; the rest are counted.
pub const CAP: usize = 500;

/// Most entries shown after "Show all" (about 10 to 15 MB); the rest are counted.
pub const ALL_CAP: usize = 50_000;

/// A listing with up to this many rows opens with every folder open.
pub const OPEN_ALL_UP_TO: usize = 60;

/// One item of a listing.
#[derive(Clone, Debug)]
pub struct Entry {
    pub name: String,
    pub is_dir: bool,
    /// File size in bytes; ignored for folders.
    pub size: Option<u64>,
    pub modified: Option<SystemTime>,
    /// A date already in local wall-clock time (a zip entry's), shown when `modified` is `None`.
    pub local: Option<CivilTime>,
}

/// How a source of entries ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum End {
    /// Every entry was read.
    Complete,
    /// The source broke off: what came before is listed, the rest is not.
    Damaged,
    /// The rest of the names are encrypted.
    Encrypted,
}

/// The entries of a folder or an archive, read one at a time. Once `next` has returned
/// `None`, `end` says why.
pub trait Entries: Iterator<Item = Entry> + Send {
    fn end(&self) -> End {
        End::Complete
    }
}

/// Entries that always end complete: a folder's, or ones already read into memory.
pub struct Whole<I>(pub I);

impl<I: Iterator<Item = Entry>> Iterator for Whole<I> {
    type Item = Entry;
    fn next(&mut self) -> Option<Entry> {
        self.0.next()
    }
}

impl<I: Iterator<Item = Entry> + Send> Entries for Whole<I> {}

impl Entries for Box<dyn Entries> {
    fn end(&self) -> End {
        (**self).end()
    }
}

/// Reads a listing's source again from the start, for "Show all".
pub type Again = Arc<dyn Fn() -> Result<Box<dyn Entries>, String> + Send + Sync>;

/// What it costs to reach each entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Cost {
    /// Headers read straight from the disk or a map: the first view reads the first [`CAP`],
    /// and a thread counts the rest.
    Cheap,
    /// Headers read from a map but spread through the whole file (a plain tar): the first
    /// view reads the first [`CAP`], and the rest isn't counted.
    Headers,
    /// Each entry has to be decompressed to: read on a thread from the start, and only as far
    /// as one entry past [`CAP`] (what is left isn't counted).
    Slow,
}

/// Least time between two wakes while entries come in: about seven paints a second.
pub const NEWS_EVERY: Duration = Duration::from_millis(150);

/// A job that finds the real size of the one file in a [`single`] listing (by decompressing
/// it), giving up with `None` when the flag is set or the data is damaged.
pub type SizeJob = Box<dyn FnOnce(&AtomicBool) -> Result<u64, ()> + Send>;

/// A listing of `entries`. `kind` names the document, and `empty` is the note shown when there
/// are none. Nothing is read until the first view (or, for [`Cost::Slow`], the thread).
pub fn new(entries: impl Entries + 'static, cost: Cost, kind: &'static str, empty: &'static str, ctx: &OpenContext) -> Box<dyn Document> {
    new_with(entries, cost, kind, empty, ctx, None, None)
}

/// [`new`] for an archive whose files can be copied out: a click on a file previews it in
/// the same window (see [`Extract`]). With `again`, a listing that stops at [`CAP`] offers
/// "Show all".
pub fn new_with(
    entries: impl Entries + 'static,
    cost: Cost,
    kind: &'static str,
    empty: &'static str,
    ctx: &OpenContext,
    extract: Option<Extract>,
    again: Option<Again>,
) -> Box<dyn Document> {
    let bg = host(ctx);
    let mut doc = Listing::blank(kind, empty, bg, ctx, extract);
    // Inside an email nothing would repaint the listing as it filled in.
    doc.again = again.filter(|_| ctx.embedded_rows.is_none());
    doc.counts_rest = cost == Cost::Cheap;
    let shared = Arc::clone(&doc.shared);
    match cost {
        Cost::Cheap | Cost::Headers => doc.source = Some(Box::new(entries)),
        Cost::Slow => start(bg, move || read(entries, &shared, &mut News::new(bg.wake), CAP, false)),
    }
    Box::new(doc)
}

/// One direct child of a real filesystem folder, with symlink/junction flag so traversal never
/// follows links or junctions out of the previewed folder.
pub struct DirChild {
    pub entry: Entry,
    pub is_link: bool,
}

/// Lists direct children of a subfolder (slash-separated relative path), up to `limit` entries.
pub type ListSub = Arc<dyn Fn(&str, usize) -> Result<Vec<DirChild>, String> + Send + Sync>;

/// Caps for the background recursive folder size scan.
const MAX_SCAN_ENTRIES: usize = 1_000_000;
const MAX_SCAN_DEPTH: usize = 64;
const MAX_SCAN_MS: u64 = 60_000;
const MAX_STAT_DIRS: usize = 32_768;

/// Maximum RAM held by decoded folder grid thumbnails (4 MB).
const MAX_THUMB_CACHE_BYTES: usize = 4 * 1024 * 1024;
/// Largest image file decoded for a folder grid thumbnail.
const MAX_THUMB_FILE_BYTES: u64 = 64 * 1024 * 1024;

/// A real filesystem folder listing: lists direct children immediately, computes recursive
/// subfolder sizes on a background thread (skipping symlinks/junctions), loads subfolder
/// contents on click, opens child files inline, and optionally displays lazy image thumbnails.
pub fn new_folder(
    root: PathBuf,
    entries: impl Entries + 'static,
    list_sub: ListSub,
    root_links: Arc<Mutex<std::collections::HashSet<String>>>,
    ctx: &OpenContext,
    again: Again,
) -> Box<dyn Document> {
    let bg = host(ctx);
    let mut doc = Listing::blank("folder", "This folder is empty", bg, ctx, None);
    let interactive = ctx.embedded_rows.is_none();
    doc.again = interactive.then_some(again);
    doc.ctx = interactive.then(|| ctx.clone());
    doc.counts_rest = true;
    doc.source = Some(Box::new(entries));
    doc.folder = Some(FolderTree {
        root,
        list_sub,
        scan: Arc::new(FolderScan {
            links: root_links,
            ..FolderScan::default()
        }),
        applied_version: 0,
        started: false,
        grid: interactive && ctx.folder_grid,
        grid_changed: None,
        grid_dir: String::new(),
        grid_stack: Vec::new(),
        grid_items: Vec::new(),
        grid_toggle: None,
        grid_back: None,
        thumbs: Arc::new(ThumbPool::default()),
    });
    Box::new(doc)
}

/// A listing of one file (what a compressed file that holds no tar holds). With `size`, the
/// size column shows "…" until the job has found it.
pub fn single(entry: Entry, size: Option<SizeJob>, kind: &'static str, ctx: &OpenContext) -> Box<dyn Document> {
    single_with(entry, size, kind, ctx, None)
}

/// [`single`] whose one file can be copied out and previewed.
pub fn single_with(entry: Entry, size: Option<SizeJob>, kind: &'static str, ctx: &OpenContext, extract: Option<Extract>) -> Box<dyn Document> {
    let bg = host(ctx);
    let mut doc = Listing::blank(kind, "", bg, ctx, extract);
    doc.late_size = size.is_some();
    let shared = Arc::clone(&doc.shared);
    shared.first.lock().unwrap_or_else(|p| p.into_inner()).push(entry);
    match size {
        Some(job) => {
            shared.phase.store(COUNTING, Relaxed);
            start(bg, move || {
                match job(&shared.stop) {
                    Ok(n) => shared.size.store(n, Relaxed),
                    Err(()) if shared.stop.load(Relaxed) => return,
                    Err(()) => shared.end.store(End::Damaged as u8, Relaxed),
                }
                shared.phase.store(DONE, Relaxed);
                (bg.wake)();
            });
        }
        None => shared.phase.store(DONE, Relaxed),
    }
    Box::new(doc)
}

/// Where [`Extract`] hands each file it finds: its name, and its data or why it can't be
/// read. An error back stops the extract.
pub type Sink<'a> = &'a mut dyn FnMut(&str, Result<&mut dyn std::io::Read, String>) -> Result<(), String>;

/// Copies files out of an archive: those `wanted` names (as [`Entry::name`] gives them), each
/// handed to the sink as it is reached, in the archive's order. A name not handed over isn't
/// in the archive (any more). An error means the archive itself can't be read. Called on the
/// window's thread for a click on a file, and on a thread of its own for "Copy to...".
/// A file over `limit` bytes is handed over as [`too_large`] rather than read.
pub type Extract = Arc<dyn Fn(&[String], u64, Sink<'_>) -> Result<(), String> + Send + Sync>;

/// Copies the one file `name` out into `out`, no more than [`INSIDE_CAP`].
pub fn extract_one(extract: &Extract, name: &str, out: &mut dyn std::io::Write) -> Result<(), String> {
    let mut found = false;
    extract(&[name.to_string()], INSIDE_CAP, &mut |_, data| {
        found = true;
        let mut out = Capped { out: &mut *out, written: 0, cap: INSIDE_CAP };
        std::io::copy(data?, &mut out).map(|_| ()).map_err(|e| unpack_error(&e))
    })?;
    if found { Ok(()) } else { Err("This file isn't in the archive any more".to_string()) }
}

/// Largest file copied out of an archive to preview.
pub const INSIDE_CAP: u64 = 256 << 20;

/// Too large to copy out, said the same way by every archive.
pub fn too_large(limit: u64) -> String {
    if limit >= 1 << 30 {
        format!("Too large to copy out of the archive (over {} GB)", limit >> 30)
    } else {
        format!("Too large to preview from inside the archive (over {} MB)", limit >> 20)
    }
}

/// The message for a failed unpack: the cap's own message when [`Capped`] stopped it.
pub fn unpack_error(e: &std::io::Error) -> String {
    let text = e.to_string();
    if text.starts_with("Too large") { text } else { format!("This file can't be unpacked: {text}") }
}

/// A writer that refuses to go past [`INSIDE_CAP`], so a file that says it is small but
/// decompresses to more (a zip bomb) stops there.
pub struct Capped<'a> {
    pub out: &'a mut dyn std::io::Write,
    pub written: u64,
    pub cap: u64,
}

impl std::io::Write for Capped<'_> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        if self.written + buf.len() as u64 > self.cap {
            return Err(std::io::Error::other(too_large(self.cap)));
        }
        let n = self.out.write(buf)?;
        self.written += n as u64;
        Ok(n)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.out.flush()
    }
}

/// Inside another document (an email) nothing repaints the listing as it fills in, so it is
/// read there and then (attachments are small).
fn host(ctx: &OpenContext) -> Host {
    if ctx.embedded_rows.is_some() {
        ctx.host.inline()
    } else {
        ctx.host
    }
}

/// Starts a listing's job. (No thread to be had leaves the listing at "Reading…": the
/// process is out of resources and has worse problems.)
fn start(bg: Host, job: impl FnOnce() + Send + 'static) {
    let _ = (bg.spawn)("listing", Box::new(job));
}

/// Wakes the window when a listing's thread has news, at most every [`NEWS_EVERY`].
struct News {
    wake: fn(),
    last: Option<Instant>,
}

impl News {
    fn new(wake: fn()) -> News {
        News { wake, last: None }
    }

    /// Something changed: wake the window unless it was woken very recently.
    fn tell(&mut self) {
        let now = Instant::now();
        if self.last.is_none_or(|t| now.duration_since(t) >= NEWS_EVERY) {
            self.last = Some(now);
            (self.wake)();
        }
    }

    /// The phase changed: always wake.
    fn now(&mut self) {
        self.last = Some(Instant::now());
        (self.wake)();
    }
}

const READING: u8 = 0;
const COUNTING: u8 = 1;
const DONE: u8 = 2;

/// What the listing's thread and its views share.
struct Shared {
    phase: AtomicU8,
    /// For a [`Cost::Slow`] source: the first entries, as the thread reads them. A
    /// [`single`] listing's one entry.
    first: Mutex<Vec<Entry>>,
    /// Entries beyond [`CAP`].
    more: AtomicUsize,
    /// Of those, the folders, and the bytes of the files whose size is known.
    more_dirs: AtomicUsize,
    more_bytes: AtomicU64,
    /// An [`End`], once done.
    end: AtomicU8,
    /// A [`single`] file's size, once found ([`u64::MAX`] until then).
    size: AtomicU64,
    /// Set when the document goes away, so the thread stops early.
    stop: AtomicBool,
    /// A [`Cost::Slow`] source had more than [`CAP`] entries, and the rest weren't counted.
    uncounted: AtomicBool,
}

impl Default for Shared {
    fn default() -> Self {
        Shared {
            phase: AtomicU8::new(READING),
            first: Mutex::new(Vec::new()),
            more: AtomicUsize::new(0),
            more_dirs: AtomicUsize::new(0),
            more_bytes: AtomicU64::new(0),
            end: AtomicU8::new(End::Complete as u8),
            size: AtomicU64::new(u64::MAX),
            stop: AtomicBool::new(false),
            uncounted: AtomicBool::new(false),
        }
    }
}

impl Shared {
    /// Counts `e`, one of the entries beyond [`CAP`]; returns how many there are now.
    fn tally(&self, e: &Entry) -> usize {
        if e.is_dir {
            self.more_dirs.fetch_add(1, Relaxed);
        } else if let Some(n) = e.size {
            self.more_bytes.fetch_add(n, Relaxed);
        }
        self.more.fetch_add(1, Relaxed) + 1
    }

    fn finish(&self, end: End) {
        self.end.store(end as u8, Relaxed);
        self.phase.store(DONE, Relaxed);
    }

    fn end(&self) -> End {
        match self.end.load(Relaxed) {
            x if x == End::Damaged as u8 => End::Damaged,
            x if x == End::Encrypted as u8 => End::Encrypted,
            _ => End::Complete,
        }
    }
}

/// The thread of a [`Cost::Slow`] listing, and of "Show all": reads the first `cap` entries
/// into `shared`, then counts the rest, or (without `count_rest`) finds only whether there
/// are more.
fn read(mut entries: impl Entries, shared: &Shared, news: &mut News, cap: usize, count_rest: bool) {
    loop {
        if shared.stop.load(Relaxed) {
            return;
        }
        let Some(e) = entries.next() else {
            shared.finish(entries.end());
            news.now();
            return;
        };
        let mut first = shared.first.lock().unwrap_or_else(|p| p.into_inner());
        first.push(e);
        if first.len() == cap {
            break;
        }
        drop(first);
        news.tell();
    }
    if count_rest {
        shared.phase.store(COUNTING, Relaxed);
        news.now();
        count(&mut entries, shared, news);
        return;
    }
    match entries.next() {
        Some(_) => {
            shared.uncounted.store(true, Relaxed);
            shared.finish(End::Complete);
        }
        None => shared.finish(entries.end()),
    }
    news.now();
}

/// Counts what is left of `entries` into `shared`, stopping early if the document goes away.
fn count(entries: &mut dyn Entries, shared: &Shared, news: &mut News) {
    while let Some(e) = entries.next() {
        if shared.stop.load(Relaxed) {
            return;
        }
        // The clock is read once every 256 entries, not for each.
        if shared.tally(&e) % 256 == 0 {
            news.tell();
        }
    }
    shared.finish(entries.end());
    news.now();
}

/// Recursive statistics for one folder during a background scan.
#[derive(Clone, Copy, Default)]
struct DirStat {
    bytes: u64,
    files: usize,
    dirs: usize,
    truncated: bool,
}

#[derive(Default)]
struct ScanState {
    /// Running sum of completed top-level folders so `summary()` never iterates `stats`.
    top: DirStat,
    stats: HashMap<String, DirStat>,
}

#[derive(Default)]
struct FolderScan {
    state: Mutex<ScanState>,
    /// Relative paths of subfolders that are symlinks/junctions (never traversed).
    links: Arc<Mutex<std::collections::HashSet<String>>>,
    done: AtomicBool,
    stop: AtomicBool,
    version: AtomicU64,
}

/// One tile shown in folder thumbnail grid mode.
#[derive(Clone)]
struct GridItem {
    name: String,
    /// Slash-separated path relative to the folder root.
    rel: String,
    is_dir: bool,
    is_link: bool,
    size: String,
}

enum ThumbEntry {
    Ready(Arc<Bitmap>),
    Failed,
}

struct CachedThumb {
    entry: ThumbEntry,
    bytes: usize,
    used: u64,
}

struct ThumbRequest {
    rel: String,
    path: PathBuf,
    max: Size,
    bg: Color,
    dark: bool,
}

#[derive(Default)]
struct ThumbState {
    /// Keyed by `(rel, max_w, max_h, dark)`.
    cache: HashMap<(String, i32, i32, bool), CachedThumb>,
    bytes: usize,
    tick: u64,
    /// Viewport-ordered decode queue (replaced on each grid paint).
    wanted: Vec<ThumbRequest>,
    worker_running: bool,
}

impl ThumbState {
    fn clear(&mut self) {
        self.cache.clear();
        self.bytes = 0;
        self.wanted.clear();
    }

    fn insert(&mut self, key: (String, i32, i32, bool), entry: ThumbEntry, bytes: usize) {
        self.tick = self.tick.wrapping_add(1);
        let used = self.tick;
        if let Some(old) = self.cache.insert(key, CachedThumb { entry, bytes, used }) {
            self.bytes = self.bytes.saturating_sub(old.bytes);
        }
        self.bytes = self.bytes.saturating_add(bytes);
        while self.bytes > MAX_THUMB_CACHE_BYTES && self.cache.len() > 1 {
            let Some(oldest) = self.cache.iter().min_by_key(|(_, v)| v.used).map(|(k, _)| k.clone()) else { break };
            if let Some(removed) = self.cache.remove(&oldest) {
                self.bytes = self.bytes.saturating_sub(removed.bytes);
            }
        }
    }
}

#[derive(Default)]
struct ThumbPool {
    state: Mutex<ThumbState>,
    stop: AtomicBool,
}

struct FolderTree {
    root: PathBuf,
    list_sub: ListSub,
    scan: Arc<FolderScan>,
    applied_version: u64,
    started: bool,
    /// Thumbnail grid mode (persisted in `[view] folder_grid`).
    grid: bool,
    /// Pending grid toggle from clicking the header button, for Viewer to save.
    grid_changed: Option<bool>,
    /// Current slash-separated subfolder shown in grid mode (`""` = root).
    grid_dir: String,
    /// Saved `(parent_dir, viewport)` stack for Back/Esc out of drilled-down grid subfolders.
    grid_stack: Vec<(String, Viewport)>,
    /// Direct children of `grid_dir`, naturally sorted with folders first.
    grid_items: Vec<GridItem>,
    /// Header List/Grid toggle hit rect, as last drawn.
    grid_toggle: Option<Rect>,
    /// Grid subfolder Back button hit rect, as last drawn.
    grid_back: Option<Rect>,
    /// Lazy background thumbnail decoder + 4 MB LRU cache.
    thumbs: Arc<ThumbPool>,
}

/// One line of the listing: a folder or a file, indented under the folders that hold it.
struct Row {
    /// The last part of the entry's path.
    name: String,
    depth: usize,
    is_dir: bool,
    /// A file's size; for a folder, what the files under it add up to, when every entry was
    /// read (else empty).
    size: String,
    date: String,
    /// A folder's path inside the archive ("a/b"), which keeps it open or closed when the rows
    /// are rebuilt; a file's name as the archive gives it, to copy it out by.
    path: String,
    /// For a real filesystem folder: whether its direct children have been loaded into `rows`.
    loaded: bool,
    /// True once known to hold zero items (or to be a symlink/junction not expanded).
    no_arrow: bool,
}

impl Row {
    /// What keeps a row picked while rows are rebuilt.
    fn key(&self) -> (bool, String) {
        (self.is_dir, self.path.clone())
    }
}

/// What the rows add up to: the line above the column names.
#[derive(Clone, Copy, Default)]
struct Tally {
    files: usize,
    dirs: usize,
    /// The sizes of the files that have one.
    bytes: u64,
}

struct Listing {
    /// A [`Cost::Cheap`] source, until the first view reads it.
    source: Option<Box<dyn Entries>>,
    rows: Vec<Row>,
    /// The rows shown: indexes into `rows` not inside a closed folder. Made by [`Listing::shown`].
    shown: Vec<usize>,
    /// Folders the user opened (true) or closed (false) by clicking, by path. The rest follow
    /// [`Listing::open_by_default`].
    toggled: HashMap<String, bool>,
    /// For each row, whether it is an open folder (its arrow points down).
    opens: Vec<bool>,
    tally: Tally,
    /// `rows` were made from every entry, so folders show their sizes.
    whole: bool,
    /// `rows` came from a [`Cost::Cheap`] source, read by the first view.
    cheap: bool,
    /// How many of [`Shared::first`] `rows` were made from (a cheap source's rows are made
    /// from the source itself, and this stays 0).
    read: usize,
    shared: Arc<Shared>,
    kind: &'static str,
    empty: &'static str,
    bg: Host,
    /// A [`single`] listing whose size is still being found.
    late_size: bool,
    /// Copies a file out of the archive; `None` for a folder or an archive that can't.
    extract: Option<Extract>,
    /// What a copied-out file is opened with.
    ctx: Option<OpenContext>,
    /// The file being previewed in the listing's place.
    inside: Option<Inside>,
    /// This preview's folder for copied-out files.
    temp: Option<PathBuf>,
    /// Files copied out so far, for their names.
    copies: usize,
    /// Rows picked with Ctrl or Shift+click for "Copy to...", by [`Row::key`] (row numbers
    /// change as rows are rebuilt).
    selected: std::collections::BTreeSet<(bool, String)>,
    /// Where a Shift+click range starts.
    anchor: Option<(bool, String)>,
    /// The "Copy to..." under way or last done.
    copy: Option<Arc<CopyJob>>,
    /// Reads the source again for "Show all"; `None` where there is no such link.
    again: Option<Again>,
    /// "Show all" was clicked: the source is being (or was) read again, up to [`ALL_CAP`].
    all: bool,
    /// While "Show all" reads, the rows already shown stay until it has read as many.
    floor: usize,
    /// The "Show all" link, as last drawn.
    show_all: Option<Rect>,
    /// A cheap source's rest is counted (not for [`Cost::Headers`]).
    counts_rest: bool,
    /// The rows were made from every entry the thread read, and those entries let go.
    settled: bool,
    /// The bar's buttons as last drawn: Copy to..., Clear, and the whole bar.
    bar: Option<(Rect, Rect, Rect)>,
    /// Real filesystem folder state (lazy expand + recursive size scan).
    folder: Option<FolderTree>,
}

/// A "Copy to..." in progress: the files are unpacked into a staging folder on a thread,
/// then copied out by the platform ([`super::platform::Platform::copy_out`]), which says
/// when it is done; the staging folder is deleted then.
struct CopyJob {
    state: Mutex<CopyState>,
    /// What the job made in the staging folder, deleted once the copy is over.
    made: Mutex<Made>,
    /// The listing is gone: the job also removes the listing's own temporary folder.
    gone: AtomicBool,
    temp: PathBuf,
    wake: fn(),
}

#[derive(Clone, PartialEq, Eq, Debug)]
enum CopyState {
    Unpacking(usize),
    /// Unpacked; the folder dialog and the copy are the platform's now.
    Waiting,
    Finished(String),
    /// The selection was cleared after a finished copy, whose message stays up.
    Shown(String),
    Cancelled,
}

impl CopyJob {
    fn set(&self, state: CopyState) {
        *self.state.lock().unwrap_or_else(|p| p.into_inner()) = state;
        (self.wake)();
    }

    fn state(&self) -> CopyState {
        self.state.lock().unwrap_or_else(|p| p.into_inner()).clone()
    }

    /// The copy is over: deletes what it unpacked, and the listing's folder if it is gone.
    fn finish(&self, state: CopyState) {
        self.made.lock().unwrap_or_else(|p| p.into_inner()).clean();
        if self.gone.load(Relaxed) {
            let _ = std::fs::remove_dir(&self.temp);
        }
        self.set(state);
    }
}

/// Files and folders a "Copy to..." made, all inside its own new staging folder: the only
/// things it deletes, files first, then folders deepest first, and only when empty.
#[derive(Default)]
struct Made {
    files: Vec<PathBuf>,
    dirs: Vec<PathBuf>,
}

impl Made {
    fn clean(&mut self) {
        for f in self.files.drain(..) {
            let _ = std::fs::remove_file(f);
        }
        for d in self.dirs.drain(..).rev() {
            let _ = std::fs::remove_dir(d);
        }
    }
}

/// Bytes unpacked for one "Copy to..." at most.
pub const COPY_CAP: u64 = 4 << 30;

impl Drop for Listing {
    fn drop(&mut self) {
        self.shared.stop.store(true, Relaxed);
        if let Some(f) = &self.folder {
            f.scan.stop.store(true, Relaxed);
            f.thumbs.stop.store(true, Relaxed);
        }
        self.close_inside();
        // A copy still under way removes its staging folder (and then this one) when done.
        if let Some(job) = &self.copy {
            job.gone.store(true, Relaxed);
        }
        // Only its own folder, and only once empty: never a recursive delete.
        if let Some(t) = &self.temp {
            let _ = std::fs::remove_dir(t);
        }
    }
}

/// Backing file of an [`Inside`] preview: distinguishes disposable archive extracts from real
/// user files on disk so [`Listing::close_inside`] can never delete a user file.
enum InsideFile {
    /// Copied out of an archive into `AC\Temp\qlite-archive-...`: deleted when closed.
    Temp(PathBuf),
    /// Real file on disk inside a previewed folder: NEVER deleted.
    Disk(PathBuf),
    /// Error card with no backing file.
    None,
}

/// A file from a folder or archive, previewed in the listing's place.
struct Inside {
    doc: Box<dyn Document>,
    file: InsideFile,
    /// Relative slash-separated path inside the listing, used for sibling stepping and title.
    rel_path: String,
    /// Leaf display name.
    name: String,
    /// 1-based `(index, total)` among sibling files for the Back pill label.
    pos: Option<(usize, usize)>,
    /// Where the listing was scrolled, to go back to.
    back: Viewport,
    /// The Back button, as last drawn.
    button: Rect,
}

impl Listing {
    fn blank(kind: &'static str, empty: &'static str, bg: Host, ctx: &OpenContext, extract: Option<Extract>) -> Listing {
        // Inside an email a click doesn't reach the listing: nothing is copied out there.
        let extract = extract.filter(|_| ctx.embedded_rows.is_none());
        Listing {
            source: None,
            rows: Vec::new(),
            shown: Vec::new(),
            toggled: HashMap::new(),
            opens: Vec::new(),
            tally: Tally::default(),
            whole: false,
            cheap: false,
            read: 0,
            shared: Arc::new(Shared::default()),
            kind,
            empty,
            bg,
            late_size: false,
            ctx: extract.as_ref().map(|_| ctx.clone()),
            extract,
            inside: None,
            temp: None,
            copies: 0,
            selected: Default::default(),
            anchor: None,
            copy: None,
            bar: None,
            again: None,
            all: false,
            floor: 0,
            show_all: None,
            counts_rest: true,
            settled: false,
            folder: None,
        }
    }

    /// Closes the file being previewed, if any; deletes ONLY temporary archive copies.
    fn close_inside(&mut self) {
        if let Some(inside) = self.inside.take() {
            // The document (and any map of the file) goes first, then any temporary copy.
            drop(inside.doc);
            if let InsideFile::Temp(path) = inside.file {
                if std::fs::remove_file(&path).is_ok() {
                    if let Some(folder) = path.parent() {
                        let _ = std::fs::remove_dir(folder);
                    }
                }
            }
        }
    }

    /// The row shown at window height `y`, if any.
    fn row_at(&self, vp: &Viewport, m: &dyn Measure, y: i32) -> Option<usize> {
        let Layout { row_h, top, .. } = self.layout(vp, m);
        let y = y + vp.scroll_y - top;
        if y < 0 {
            return None;
        }
        self.shown.get((y / row_h) as usize).copied()
    }

    /// True if a click on a file row opens it inline.
    fn opens_files(&self) -> bool {
        (self.extract.is_some() || (self.folder.is_some() && self.ctx.is_some())) && !self.late_size
    }

    /// True if this folder listing is currently showing thumbnail grid mode.
    fn is_grid(&self) -> bool {
        self.folder.as_ref().is_some_and(|f| f.grid)
    }

    /// A folder of this preview's own in the temporary folder, made on first use.
    fn temp_dir(&mut self) -> Result<PathBuf, String> {
        if let Some(t) = &self.temp {
            return Ok(t.clone());
        }
        static N: AtomicUsize = AtomicUsize::new(0);
        let mut err = None;
        for _ in 0..16 {
            let dir = std::env::temp_dir().join(format!("qlite-archive-{}-{}", std::process::id(), N.fetch_add(1, Relaxed)));
            match std::fs::create_dir(&dir) {
                Ok(()) => {
                    self.temp = Some(dir.clone());
                    return Ok(dir);
                }
                Err(e) => err = Some(e),
            }
        }
        Err(format!("Couldn't copy the file out: {}", err.map(|e| e.to_string()).unwrap_or_default()))
    }

    /// Ordered `(rel_path, leaf_name)` list of sibling files in the current list/grid scope.
    fn sibling_files(&self) -> Vec<(String, String)> {
        if let Some(tree) = self.folder.as_ref().filter(|f| f.grid) {
            return tree.grid_items.iter().filter(|i| !i.is_dir).map(|i| (i.rel.clone(), i.name.clone())).collect();
        }
        self.shown
            .iter()
            .filter_map(|&idx| {
                let r = &self.rows[idx];
                (!r.is_dir).then(|| (r.path.clone(), r.name.clone()))
            })
            .collect()
    }

    /// Opens file row `at` in the listing's place.
    fn open_inside(&mut self, at: usize, vp: &Viewport) {
        let (name, rel) = (self.rows[at].name.clone(), self.rows[at].path.clone());
        let siblings = self.sibling_files();
        let pos = siblings.iter().position(|(p, _)| *p == rel).map(|i| (i + 1, siblings.len()));
        self.open_inside_entry(rel, name, pos, *vp);
    }

    /// Opens `rel` (from a folder on disk or copied out of an archive) in the listing's place.
    fn open_inside_entry(&mut self, rel: String, name: String, pos: Option<(usize, usize)>, back: Viewport) {
        self.close_inside();
        if self.folder.is_some() {
            let result = {
                let tree = self.folder.as_ref().unwrap();
                let is_link = tree.scan.links.lock().unwrap_or_else(|p| p.into_inner()).contains(&rel);
                if is_link {
                    Err("Symbolic links aren't opened inside folder previews".to_string())
                } else {
                    join_rel(&tree.root, &rel).and_then(|disk_path| {
                        if super::file_access::by_name()
                            && std::fs::symlink_metadata(&disk_path).is_ok_and(|m| m.file_type().is_symlink())
                        {
                            return Err("Symbolic links aren't opened inside folder previews".to_string());
                        }
                        Ok(disk_path)
                    })
                }
            };
            let ctx = self.ctx.as_ref().expect("a context wherever folder files can be opened");
            let (doc, file) = match result {
                Ok(disk_path) => (super::open(&disk_path, ctx), InsideFile::Disk(disk_path)),
                Err(reason) => (file_card::not_on_disk(Path::new(&name), &reason), InsideFile::None),
            };
            self.inside = Some(Inside { doc, file, rel_path: rel, name, pos, back, button: Rect::new(0, 0, 0, 0) });
            return;
        }
        self.copies += 1;
        let result = self.temp_dir().and_then(|dir| {
            // Each copy in a folder of its own, under (a safe form of) its own name, so a File
            // card or a window title shows the name it has in the archive.
            let folder = dir.join(self.copies.to_string());
            std::fs::create_dir(&folder).map_err(|e| format!("Couldn't copy the file out: {e}"))?;
            let file = folder.join(safe_name(&name));
            // create_new: never write over (or later delete) a file this preview did not make.
            let f = File::options().write(true).create_new(true).open(&file).map_err(|e| format!("Couldn't copy the file out: {e}"))?;
            let mut w = BufWriter::new(f);
            let extract = self.extract.as_ref().ok_or("This archive's files can't be opened")?;
            let copied = extract_one(extract, &rel, &mut w).and_then(|()| w.flush().map_err(|e| format!("Couldn't copy the file out: {e}")));
            drop(w);
            match copied {
                Ok(()) => Ok(file),
                Err(e) => {
                    let _ = std::fs::remove_file(&file);
                    let _ = std::fs::remove_dir(&folder);
                    Err(e)
                }
            }
        });
        let ctx = self.ctx.as_ref().expect("a context wherever files can be copied out");
        let (doc, file) = match result {
            Ok(file) => (super::open(&file, ctx), InsideFile::Temp(file)),
            Err(reason) => (file_card::not_on_disk(Path::new(&name), &reason), InsideFile::None),
        };
        self.inside = Some(Inside { doc, file, rel_path: rel, name, pos, back, button: Rect::new(0, 0, 0, 0) });
    }

    /// Steps to the previous (`delta < 0`) or next (`delta > 0`) sibling file when viewing an
    /// inner file. Preserves the original `back` scroll position for returning to the listing.
    fn step_inside_file(&mut self, delta: isize, vp: &Viewport) -> Option<Viewport> {
        if let Some(inside) = &mut self.inside {
            if let Some(next_vp) = inside.doc.step_inside(delta, vp) {
                return Some(next_vp);
            }
        }
        let (cur_rel, back) = {
            let inside = self.inside.as_ref()?;
            (inside.rel_path.clone(), inside.back)
        };
        let siblings = self.sibling_files();
        let cur = siblings.iter().position(|(p, _)| *p == cur_rel)?;
        let next = cur.checked_add_signed(delta)?;
        let (rel, name) = siblings.get(next)?.clone();
        self.open_inside_entry(rel, name, Some((next + 1, siblings.len())), back);
        Some(vp.scrolled(0, 0).zoomed(1.0))
    }

    /// Steps back one level: nested document -> inner file -> listing (or grid subfolder -> parent).
    fn go_back_one(&mut self) -> Option<Viewport> {
        if let Some(inside) = &mut self.inside {
            if let Some(vp) = inside.doc.go_back() {
                return Some(vp);
            }
            let back = inside.back;
            self.close_inside();
            return Some(back);
        }
        let (prev_dir, prev_vp) = {
            let tree = self.folder.as_mut()?;
            if !tree.grid {
                return None;
            }
            tree.grid_stack.pop()?
        };
        self.load_grid_dir(&prev_dir);
        Some(prev_vp)
    }

    /// Switches a real folder listing between List and Grid mode. Turning Grid off immediately
    /// stops the thumbnail worker and frees cached bitmaps.
    fn set_grid_mode(&mut self, on: bool, record_change: bool) -> bool {
        let Some(tree) = &mut self.folder else { return false };
        if self.ctx.is_none() || tree.grid == on {
            return false;
        }
        tree.grid = on;
        if record_change {
            tree.grid_changed = Some(on);
        }
        if !on {
            tree.thumbs.stop.store(true, Relaxed);
            tree.thumbs.state.lock().unwrap_or_else(|p| p.into_inner()).clear();
            tree.grid_stack.clear();
            tree.grid_dir.clear();
            tree.grid_items.clear();
            tree.grid_back = None;
        } else {
            tree.thumbs.stop.store(false, Relaxed);
            self.sync_grid_root();
        }
        true
    }

    /// Rebuilds root-level `grid_items` from `self.rows` (depth 0) when `grid_dir` is empty.
    fn sync_grid_root(&mut self) {
        let Some(tree) = &mut self.folder else { return };
        if !tree.grid || !tree.grid_dir.is_empty() {
            return;
        }
        let links = tree.scan.links.lock().unwrap_or_else(|p| p.into_inner());
        tree.grid_items = self
            .rows
            .iter()
            .filter(|r| r.depth == 0)
            .map(|r| GridItem {
                name: r.name.clone(),
                rel: r.path.clone(),
                is_dir: r.is_dir,
                is_link: links.contains(&r.path),
                size: r.size.clone(),
            })
            .collect();
    }

    /// Loads direct children of `rel` (slash-separated; `""` for root) into `grid_items`.
    fn load_grid_dir(&mut self, rel: &str) -> bool {
        if rel.is_empty() {
            if let Some(tree) = &mut self.folder {
                tree.grid_dir.clear();
            }
            self.sync_grid_root();
            return true;
        }
        let Some(tree) = &self.folder else { return false };
        let depth = rel.split('/').count();
        if depth > MAX_SCAN_DEPTH {
            return false;
        }
        let list_sub = Arc::clone(&tree.list_sub);
        let scan = Arc::clone(&tree.scan);
        let Ok(mut children) = list_sub(rel, CAP) else { return false };
        children.sort_by(|a, b| b.entry.is_dir.cmp(&a.entry.is_dir).then_with(|| natural_cmp(&a.entry.name, &b.entry.name)));
        let state = scan.state.lock().unwrap_or_else(|p| p.into_inner());
        let mut links = scan.links.lock().unwrap_or_else(|p| p.into_inner());
        let mut items = Vec::with_capacity(children.len());
        for child in children {
            let e = child.entry;
            let child_rel = format!("{rel}/{}", e.name);
            if child.is_link {
                links.insert(child_rel.clone());
            }
            let size = if e.is_dir {
                if child.is_link {
                    String::new()
                } else if let Some(st) = state.stats.get(&child_rel) {
                    let plus = if st.truncated { "+" } else { "" };
                    format!("{}{plus}", size_text(st.bytes))
                } else {
                    String::new()
                }
            } else {
                e.size.map(size_text).unwrap_or_default()
            };
            items.push(GridItem { name: e.name, rel: child_rel, is_dir: e.is_dir, is_link: child.is_link, size });
        }
        drop(links);
        drop(state);
        if let Some(tree) = &mut self.folder {
            tree.grid_dir = rel.to_string();
            tree.grid_items = items;
        }
        true
    }
}

/// Joins slash-separated relative path `rel` onto `root`, rejecting traversal or drive prefixes.
fn join_rel(root: &Path, rel: &str) -> Result<PathBuf, String> {
    let mut p = root.to_path_buf();
    for part in rel.split('/') {
        if part.is_empty() || part == "." || part == ".." || part.contains(['\\', ':']) {
            return Err("Invalid file path".to_string());
        }
        p.push(part);
    }
    Ok(p)
}

/// Formats slash-separated relative path as breadcrumb (`"a/b.jpg"` -> `"a › b.jpg"`).
fn fmt_rel(rel: &str) -> String {
    rel.split('/').filter(|p| !p.is_empty()).collect::<Vec<_>>().join(" \u{203A} ")
}

/// True for image extensions decoded lazily into folder Grid thumbnails (excludes heavy
/// HEIC/HEIF/AVIF formats that spawn a child photo-decoder process).
fn is_thumb_ext(name: &str) -> bool {
    let ext = super::extension(Path::new(name));
    let ext = ext.as_str();
    if matches!(ext, "heic" | "heif" | "avif") {
        return false;
    }
    super::image::EXTENSIONS.contains(&ext) || ext == "svg" || ext == "psd"
}

/// Background worker that decodes viewport-queued image thumbnails into the bounded 4 MB LRU cache.
fn decode_thumbs(pool: &ThumbPool, ctx: &OpenContext, wake: fn()) {
    let mut news = News::new(wake);
    loop {
        if pool.stop.load(Relaxed) {
            pool.state.lock().unwrap_or_else(|p| p.into_inner()).worker_running = false;
            return;
        }
        let next = {
            let mut st = pool.state.lock().unwrap_or_else(|p| p.into_inner());
            if st.wanted.is_empty() {
                st.worker_running = false;
                None
            } else {
                Some(st.wanted.remove(0))
            }
        };
        let Some(req) = next else {
            news.now();
            return;
        };
        let key = (req.rel, req.max.width, req.max.height, req.dark);
        if pool.state.lock().unwrap_or_else(|p| p.into_inner()).cache.contains_key(&key) {
            continue;
        }
        let decoded = decode_one_thumb(&req.path, req.max, req.bg, ctx);
        if pool.stop.load(Relaxed) {
            pool.state.lock().unwrap_or_else(|p| p.into_inner()).worker_running = false;
            return;
        }
        let mut st = pool.state.lock().unwrap_or_else(|p| p.into_inner());
        match decoded {
            Some(bmp) => {
                let bytes = bmp.bgrx.len();
                st.insert(key, ThumbEntry::Ready(Arc::new(bmp)), bytes);
            }
            None => {
                st.insert(key, ThumbEntry::Failed, 0);
            }
        }
        drop(st);
        news.tell();
    }
}

fn decode_one_thumb(path: &Path, max: Size, bg: Color, ctx: &OpenContext) -> Option<Bitmap> {
    let meta = super::file_access::metadata(path).ok()?;
    if meta.is_dir() || meta.len() == 0 || meta.len() > MAX_THUMB_FILE_BYTES {
        return None;
    }
    let pic = PictureFile::new(path, ctx.host.platform);
    if pic.reader() == Reader::Photo {
        return None;
    }
    if super::switched(pic.reader().type_name(), path, ctx).is_some() {
        return None;
    }
    let mut src = pic.open(ctx).ok()?;
    src.decode(max, bg).ok()
}

impl Listing {
    /// Ctrl+click (`range` false) adds or removes row `at`; Shift+click picks the rows shown
    /// from the last one clicked to `at`.
    fn pick(&mut self, at: usize, range: bool) {
        let key = self.rows[at].key();
        if let Some(CopyState::Shown(_) | CopyState::Cancelled) = self.copy.as_ref().map(|j| j.state()) {
            self.copy = None;
        }
        let from = self.anchor.as_ref().and_then(|a| self.shown.iter().position(|&i| self.rows[i].key() == *a));
        match (range, from, self.shown.iter().position(|&i| i == at)) {
            (true, Some(from), Some(to)) => {
                self.selected.clear();
                for &i in &self.shown[from.min(to)..=from.max(to)] {
                    self.selected.insert(self.rows[i].key());
                }
            }
            _ => {
                if !self.selected.remove(&key) {
                    self.selected.insert(key.clone());
                }
                self.anchor = Some(key);
            }
        }
    }

    /// What "Copy to..." unpacks: each picked file under its own name, and every file listed
    /// under each picked folder under its path from that folder (the folder's name first).
    fn copy_plan(&self) -> Vec<(String, Vec<String>)> {
        let mut plan = Vec::new();
        let mut seen = std::collections::HashSet::new();
        for (i, r) in self.rows.iter().enumerate() {
            if !self.selected.contains(&r.key()) {
                continue;
            }
            if !r.is_dir {
                if seen.insert(r.path.clone()) {
                    plan.push((r.path.clone(), vec![safe_name(&r.name)]));
                }
                continue;
            }
            // A folder's rows follow it, deeper, up to the next row as shallow as it.
            for c in self.rows[i + 1..].iter().take_while(|c| c.depth > r.depth).filter(|c| !c.is_dir) {
                if seen.insert(c.path.clone()) {
                    let rel: Vec<String> = parts(&c.path).get(r.depth..).unwrap_or_default().iter().map(|p| safe_name(p)).collect();
                    if !rel.is_empty() {
                        plan.push((c.path.clone(), rel));
                    }
                }
            }
        }
        plan
    }

    /// "Copy to...": unpacks the picked files into a new staging folder on a thread, then
    /// hands them to the platform to copy where the user says.
    fn start_copy(&mut self) {
        let Some(extract) = self.extract.clone() else { return };
        let plan = self.copy_plan();
        let items = self.selected.len();
        let staging = self.temp_dir().and_then(|dir| {
            self.copies += 1;
            let staging = dir.join(format!("out-{}", self.copies));
            std::fs::create_dir(&staging).map(|()| (dir, staging)).map_err(|e| format!("Couldn't unpack the files: {e}"))
        });
        let (temp, staging) = match staging {
            Ok(s) => s,
            Err(e) => {
                let job = CopyJob::new(PathBuf::new(), self.bg.wake, Made::default());
                job.set(CopyState::Shown(e));
                self.copy = Some(Arc::new(job));
                return;
            }
        };
        let job = Arc::new(CopyJob::new(temp, self.bg.wake, Made { files: Vec::new(), dirs: vec![staging.clone()] }));
        job.set(CopyState::Unpacking(plan.len()));
        self.copy = Some(Arc::clone(&job));
        let platform = self.bg.platform;
        start(self.bg, move || {
            let (files, skipped) = match unpack(&extract, &plan, &staging, &job) {
                Ok(done) => done,
                Err(e) => return job.finish(CopyState::Finished(format!("Couldn't unpack the files: {e}"))),
            };
            let note = match skipped.as_slice() {
                [] => String::new(),
                [one] => format!(". Not copied: {one}"),
                [first, rest @ ..] => format!(". {} not copied, such as {first}", rest.len() + 1),
            };
            if files == 0 {
                return job.finish(CopyState::Finished(format!("Nothing was copied{note}")));
            }
            // The Preview moved on while unpacking: no folder dialog for a file no longer
            // shown (whose Mark-of-the-Web the Helper may no longer know).
            if job.gone.load(Relaxed) {
                return job.finish(CopyState::Cancelled);
            }
            job.set(CopyState::Waiting);
            (platform.copy_out)(&staging, items, Box::new(move |outcome| match outcome {
                CopyOutcome::Done(text) => job.finish(CopyState::Finished(format!("{text}{note}"))),
                CopyOutcome::Failed(text) => job.finish(CopyState::Finished(text)),
                CopyOutcome::Cancelled => job.finish(CopyState::Cancelled),
            }));
        });
    }
}

impl CopyJob {
    fn new(temp: PathBuf, wake: fn(), made: Made) -> CopyJob {
        CopyJob { state: Mutex::new(CopyState::Waiting), made: Mutex::new(made), gone: AtomicBool::new(false), temp, wake }
    }
}

/// Unpacks the files of `plan` into `staging`, each at its path there. Returns how many were
/// unpacked, and the ones that couldn't be, with why.
fn unpack(extract: &Extract, plan: &[(String, Vec<String>)], staging: &Path, job: &CopyJob) -> Result<(usize, Vec<String>), String> {
    let names: Vec<String> = plan.iter().map(|(n, _)| n.clone()).collect();
    let (mut files, mut total, mut skipped) = (0usize, 0u64, Vec::new());
    extract(&names, COPY_CAP, &mut |name, data| {
        let Some((_, rel)) = plan.iter().find(|(n, _)| n == name) else { return Ok(()) };
        let shown = rel.join("/");
        let data = match data {
            Ok(d) => d,
            Err(why) => {
                skipped.push(format!("{shown} ({why})"));
                return Ok(());
            }
        };
        let Some((leaf, folders)) = rel.split_last() else { return Ok(()) };
        let mut dir = staging.to_path_buf();
        for part in folders {
            dir = dir.join(part);
            // The staging folder is new: a folder already there was made by this copy.
            match std::fs::create_dir(&dir) {
                Ok(()) => job.made.lock().unwrap_or_else(|p| p.into_inner()).dirs.push(dir.clone()),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(e) => return Err(e.to_string()),
            }
        }
        // create_new: never over a file this copy did not make (two files of one name get " (2)").
        let made = (1..100).find_map(|n| {
            let p = dir.join(crate::copy_out::numbered(leaf, n));
            File::options().write(true).create_new(true).open(&p).ok().map(|f| (p, f))
        });
        let Some((path, f)) = made else { return Err(format!("Couldn't unpack {shown}")) };
        job.made.lock().unwrap_or_else(|p| p.into_inner()).files.push(path.clone());
        let mut w = BufWriter::new(f);
        let mut out = Capped { out: &mut w, written: 0, cap: COPY_CAP - total.min(COPY_CAP) };
        let copied = std::io::copy(data, &mut out).and_then(|_| out.flush());
        total = total.saturating_add(out.written);
        drop(w);
        match copied {
            Ok(()) => files += 1,
            Err(e) => {
                let _ = std::fs::remove_file(&path);
                let mut made = job.made.lock().unwrap_or_else(|p| p.into_inner());
                if made.files.last() == Some(&path) {
                    made.files.pop();
                }
                skipped.push(format!("{shown} ({})", unpack_error(&e)));
            }
        }
        Ok(())
    })?;
    Ok((files, skipped))
}

/// `name` made safe to create on Windows: letters, digits and a few marks kept, anything
/// else (`:`, `\`, control characters) turned into `_`, no trailing dots or spaces, and no
/// device name (CON, NUL, COM1...).
/// Longest name `safe_name` returns, in characters.
const MAX_NAME: usize = 120;

pub(crate) fn safe_name(name: &str) -> String {
    let mut s: String = name
        .chars()
        .map(|c| if c.is_alphanumeric() || " -_.()[],+&'!#$%@~".contains(c) { c } else { '_' })
        .collect();
    // A long name is shortened in the middle of its stem, so the extension still says what it is.
    if s.chars().count() > MAX_NAME {
        let ext_at = s.rfind('.').filter(|&i| s[i..].chars().count() <= 16).unwrap_or(s.len());
        let keep = MAX_NAME.saturating_sub(s[ext_at..].chars().count());
        let cut = s.char_indices().nth(keep).map_or(ext_at, |(i, _)| i.min(ext_at));
        s.replace_range(cut..ext_at, "");
    }
    while s.ends_with(['.', ' ']) {
        s.pop();
    }
    let stem = s.split('.').next().unwrap_or("").trim_end().to_ascii_uppercase();
    if s.is_empty() || s.starts_with(' ') || is_device(&stem) {
        s.insert(0, '_');
    }
    s
}

/// Whether `stem` (upper case, before any dot) is a name Windows keeps for a device: CON,
/// PRN, AUX, NUL, CONIN$, CONOUT$, and COM or LPT with one digit, superscript ¹²³ included.
fn is_device(stem: &str) -> bool {
    let numbered = ["COM", "LPT"].iter().any(|p| {
        let mut rest = stem.strip_prefix(p).unwrap_or("").chars();
        matches!((rest.next(), rest.next()), (Some('0'..='9' | '¹' | '²' | '³'), None))
    });
    numbered || ["CON", "PRN", "AUX", "NUL", "CONIN$", "CONOUT$"].contains(&stem)
}

/// The parts of an entry's path. Archives made on Windows may use backslashes.
fn parts(name: &str) -> Vec<&str> {
    name.split(['/', '\\']).filter(|p| !p.is_empty() && *p != ".").collect()
}

/// Case-insensitive natural comparison: runs of ASCII digits compare by numeric value
/// (`0.jpg, 1.jpg, 2.jpg, ..., 10.jpg`) without overflowing on arbitrarily long digit runs.
pub(crate) fn natural_cmp(a: &str, b: &str) -> Ordering {
    let (ab, bb) = (a.as_bytes(), b.as_bytes());
    let (mut ia, mut ib) = (0usize, 0usize);
    let mut zero_tie = Ordering::Equal;
    while ia < ab.len() && ib < bb.len() {
        if ab[ia].is_ascii_digit() && bb[ib].is_ascii_digit() {
            let sa = ia;
            while ia < ab.len() && ab[ia].is_ascii_digit() {
                ia += 1;
            }
            let sb = ib;
            while ib < bb.len() && bb[ib].is_ascii_digit() {
                ib += 1;
            }
            let na = &ab[sa..ia];
            let nb = &bb[sb..ib];
            let ta = &na[na.iter().position(|&c| c != b'0').unwrap_or(na.len())..];
            let tb = &nb[nb.iter().position(|&c| c != b'0').unwrap_or(nb.len())..];
            match ta.len().cmp(&tb.len()).then_with(|| ta.cmp(tb)) {
                Ordering::Equal => {
                    if zero_tie == Ordering::Equal {
                        zero_tie = na.len().cmp(&nb.len());
                    }
                }
                ord => return ord,
            }
        } else {
            let ca = a[ia..].chars().next().unwrap();
            let cb = b[ib..].chars().next().unwrap();
            ia += ca.len_utf8();
            ib += cb.len_utf8();
            let ord = ca.to_lowercase().cmp(cb.to_lowercase());
            if ord != Ordering::Equal {
                return ord;
            }
        }
    }
    ab.len().cmp(&bb.len()).then(zero_tie).then_with(|| a.cmp(b))
}

/// Tree order: at each level folders first, then natural order ignoring case. A path that is a
/// folder of the other comes first.
fn order(a: &(Vec<&str>, bool), b: &(Vec<&str>, bool)) -> Ordering {
    for i in 0.. {
        match (a.0.get(i), b.0.get(i)) {
            (None, None) => return b.1.cmp(&a.1),
            (None, Some(_)) => return Ordering::Less,
            (Some(_), None) => return Ordering::Greater,
            (Some(x), Some(y)) if x == y => {}
            (Some(x), Some(y)) => {
                let a_dir = i + 1 < a.0.len() || a.1;
                let b_dir = i + 1 < b.0.len() || b.1;
                return b_dir.cmp(&a_dir).then_with(|| natural_cmp(x, y));
            }
        }
    }
    Ordering::Equal
}

fn date(e: &Entry) -> String {
    match (e.modified, e.local) {
        (Some(t), _) => date_text(t),
        (None, Some(c)) => format!("{:04}-{:02}-{:02} {:02}:{:02}", c.year, c.month, c.day, c.hour, c.minute),
        (None, None) => String::new(),
    }
}

/// Deepest folder nesting expanded into synthetic parent rows (bounds quadratic path growth).
const MAX_FOLDER_DEPTH: usize = 64;
/// Total synthetic folder path bytes allowed when building the listing tree.
const MAX_TREE_PATH_BYTES: usize = 64 << 20;

/// The rows of `entries` as a tree: each folder once, above what it holds, whether or not
/// the archive has an entry of its own for it. `complete` (every entry was read) lets
/// folders show the size of what they hold.
fn rows(entries: &[Entry], complete: bool) -> (Vec<Row>, Tally) {
    let mut keyed: Vec<((Vec<&str>, bool), &Entry)> = entries.iter().map(|e| ((parts(&e.name), e.is_dir), e)).collect();
    keyed.sort_by(|a, b| order(&a.0, &b.0));
    let mut rows: Vec<Row> = Vec::with_capacity(keyed.len());
    let mut sizes: Vec<Option<u64>> = Vec::with_capacity(keyed.len());
    let mut tally = Tally::default();
    let mut path_bytes = 0usize;
    let max_rows = keyed.len().saturating_add(65_536);
    // The folders the last row is in: their path parts and row index.
    let mut open: Vec<(&str, usize)> = Vec::new();
    for ((p, is_dir), e) in &keyed {
        if p.is_empty() {
            continue; // "/" or "./": nothing to show
        }
        let raw_folders = if *is_dir { &p[..] } else { &p[..p.len() - 1] };
        let folders = &raw_folders[..raw_folders.len().min(MAX_FOLDER_DEPTH)];
        let same = open.iter().zip(folders).take_while(|((a, _), b)| a == *b).count();
        open.truncate(same);
        for (k, part) in folders.iter().enumerate().skip(same) {
            if rows.len() >= max_rows || path_bytes >= MAX_TREE_PATH_BYTES {
                break;
            }
            let own = *is_dir && k + 1 == raw_folders.len();
            let path = folders[..=k].join("/");
            path_bytes = path_bytes.saturating_add(path.len()).saturating_add(part.len());
            open.push((part, rows.len()));
            tally.dirs += 1;
            sizes.push(Some(0));
            rows.push(Row { name: part.to_string(), depth: open.len() - 1, is_dir: true, size: String::new(), date: if own { date(e) } else { String::new() }, path, loaded: false, no_arrow: false });
        }
        if *is_dir {
            continue;
        }
        tally.files += 1;
        let size = e.size;
        if let Some(n) = size {
            tally.bytes = tally.bytes.saturating_add(n);
            for &(_, at) in &open {
                if let Some(total) = &mut sizes[at] {
                    *total = total.saturating_add(n);
                }
            }
        } else {
            for &(_, at) in &open {
                sizes[at] = None;
            }
        }
        sizes.push(size);
        let leaf = if raw_folders.len() > MAX_FOLDER_DEPTH {
            p[MAX_FOLDER_DEPTH..].join("/")
        } else {
            p[p.len() - 1].to_string()
        };
        rows.push(Row { name: leaf, depth: open.len(), is_dir: false, size: String::new(), date: date(e), path: e.name.clone(), loaded: true, no_arrow: false });
    }
    for (row, size) in rows.iter_mut().zip(sizes) {
        if let Some(n) = size.filter(|_| complete || !row.is_dir) {
            row.size = size_text(n);
        }
    }
    (rows, tally)
}

impl Listing {
    /// Brings `rows` up to date with the source: the first view reads a cheap one; each view
    /// takes what the thread of a slow one has read since the last.
    fn catch_up(&mut self) {
        if let Some(mut source) = self.source.take() {
            let first: Vec<Entry> = source.by_ref().take(CAP).collect();
            let next = if first.len() < CAP { None } else { source.next() };
            (self.rows, self.tally) = rows(&first, next.is_none() && source.end() == End::Complete);
            self.shown();
            self.cheap = true;
            let shared = &self.shared;
            match next {
                None => shared.finish(source.end()),
                Some(_) if !self.counts_rest => {
                    shared.uncounted.store(true, Relaxed);
                    shared.finish(End::Complete);
                }
                Some(e) => {
                    shared.tally(&e);
                    shared.phase.store(COUNTING, Relaxed);
                    let shared = Arc::clone(shared);
                    let wake = self.bg.wake;
                    start(self.bg, move || count(&mut *source, &shared, &mut News::new(wake)));
                }
            }
            if let Some(tree) = &mut self.folder {
                if !tree.started {
                    tree.started = true;
                    let links = tree.scan.links.lock().unwrap_or_else(|p| p.into_inner());
                    let top_dirs: Vec<String> = self
                        .rows
                        .iter()
                        .filter(|r| r.is_dir && !links.contains(&r.path))
                        .map(|r| r.path.clone())
                        .collect();
                    drop(links);
                    if top_dirs.is_empty() {
                        tree.scan.done.store(true, Relaxed);
                    } else {
                        let list_sub = Arc::clone(&tree.list_sub);
                        let scan = Arc::clone(&tree.scan);
                        let wake = self.bg.wake;
                        start(self.bg, move || scan_folder(&top_dirs, &list_sub, &scan, &mut News::new(wake)));
                    }
                }
            }
            self.sync_folder_stats();
            self.sync_grid_root();
            return;
        }
        if self.cheap {
            self.sync_folder_stats();
            return;
        }
        let shared = Arc::clone(&self.shared);
        let mut first = shared.first.lock().unwrap_or_else(|p| p.into_inner());
        // The rows were made from every entry read, after the thread was done with them.
        if self.settled {
            drop(first);
        } else {
            let done = shared.phase.load(Relaxed) == DONE;
            let complete = done && shared.more.load(Relaxed) == 0 && !shared.uncounted.load(Relaxed) && shared.end() == End::Complete;
            // Rebuilt when entries came in, and once more at the end, for the folders' sizes.
            // While "Show all" reads again, the rows shown stay until it has read past them.
            let behind = first.len() < self.floor && shared.phase.load(Relaxed) == READING;
            if !behind && (first.len() != self.read || complete != self.whole) {
                self.read = first.len();
                self.whole = complete;
                (self.rows, self.tally) = rows(&first, complete);
                self.shown();
                self.sync_grid_root();
            }
            // Once read (and counted) for good, the entries are only kept as rows. (Not for a
            // single file, whose row gets its size below.)
            if done && !self.late_size {
                self.settled = true;
                *first = Vec::new();
            }
            drop(first);
        }
        if self.late_size && self.shared.phase.load(Relaxed) == DONE {
            self.late_size = false;
            if let (Some(row), n) = (self.rows.iter_mut().find(|r| !r.is_dir), self.shared.size.load(Relaxed)) {
                row.size = if n == u64::MAX { String::new() } else { size_text(n) };
                self.tally.bytes = if n == u64::MAX { 0 } else { n };
            }
        }
    }

    /// Updates folder rows' sizes and arrow flags from completed background scan entries.
    fn sync_folder_stats(&mut self) {
        let Some(tree) = &mut self.folder else { return };
        let version = tree.scan.version.load(Relaxed);
        let done = tree.scan.done.load(Relaxed);
        if version == tree.applied_version && !done {
            return;
        }
        tree.applied_version = version;
        let state = tree.scan.state.lock().unwrap_or_else(|p| p.into_inner());
        let stats = &state.stats;
        let links = tree.scan.links.lock().unwrap_or_else(|p| p.into_inner());
        for row in &mut self.rows {
            if !row.is_dir {
                continue;
            }
            if links.contains(&row.path) {
                row.size = String::new();
                row.no_arrow = true;
            } else if let Some(st) = stats.get(&row.path) {
                let plus = if st.truncated { "+" } else { "" };
                row.size = format!("{}{plus}", size_text(st.bytes));
                if st.files == 0 && st.dirs == 0 && !st.truncated {
                    row.no_arrow = true;
                }
            } else if !done && !row.path.contains('/') {
                row.size = "\u{2026}".to_string();
            }
        }
        for item in &mut tree.grid_items {
            if !item.is_dir || item.is_link {
                continue;
            }
            if let Some(st) = stats.get(&item.rel) {
                let plus = if st.truncated { "+" } else { "" };
                item.size = format!("{}{plus}", size_text(st.bytes));
            }
        }
    }

    /// Loads direct children of real filesystem folder row `at` and inserts them indented under it.
    fn expand_folder(&mut self, at: usize) {
        let Some(tree) = &self.folder else { return };
        if self.rows[at].loaded {
            return;
        }
        let parent_path = self.rows[at].path.clone();
        let depth = self.rows[at].depth + 1;
        if depth > MAX_SCAN_DEPTH {
            self.rows[at].loaded = true;
            self.rows[at].no_arrow = true;
            return;
        }
        let list_sub = Arc::clone(&tree.list_sub);
        let scan = Arc::clone(&tree.scan);
        let Ok(mut children) = list_sub(&parent_path, CAP) else {
            self.rows[at].loaded = true;
            self.rows[at].no_arrow = true;
            return;
        };
        children.sort_by(|a, b| b.entry.is_dir.cmp(&a.entry.is_dir).then_with(|| natural_cmp(&a.entry.name, &b.entry.name)));
        let state = scan.state.lock().unwrap_or_else(|p| p.into_inner());
        let stats = &state.stats;
        let mut links = scan.links.lock().unwrap_or_else(|p| p.into_inner());
        let mut inserted = Vec::with_capacity(children.len());
        for child in children {
            let e = child.entry;
            let rel = format!("{parent_path}/{}", e.name);
            let is_link = child.is_link;
            if is_link {
                links.insert(rel.clone());
            }
            let (size, no_arrow) = if e.is_dir {
                if is_link {
                    (String::new(), true)
                } else if let Some(st) = stats.get(&rel) {
                    let plus = if st.truncated { "+" } else { "" };
                    (format!("{}{plus}", size_text(st.bytes)), st.files == 0 && st.dirs == 0 && !st.truncated)
                } else {
                    (String::new(), false)
                }
            } else {
                (e.size.map(size_text).unwrap_or_default(), false)
            };
            let modified = date(&e);
            inserted.push(Row {
                name: e.name,
                depth,
                is_dir: e.is_dir,
                size,
                date: modified,
                path: rel,
                loaded: !e.is_dir,
                no_arrow,
            });
        }
        drop(links);
        drop(state);
        self.rows[at].loaded = true;
        if inserted.is_empty() {
            self.rows[at].no_arrow = true;
        } else {
            self.rows.splice(at + 1..at + 1, inserted);
        }
    }

    /// True if the listing stopped short of the source's end and can read it all.
    fn can_show_all(&self) -> bool {
        let shared = &self.shared;
        self.again.is_some() && !self.all && (shared.uncounted.load(Relaxed) || shared.more.load(Relaxed) > 0)
    }

    /// "Show all": reads the source again from the start, on a thread, up to [`ALL_CAP`]
    /// entries, and counts the rest. The rows shown stay until it has read past them.
    fn show_all(&mut self) {
        let Some(again) = self.again.clone() else { return };
        self.shared.stop.store(true, Relaxed);
        let shared = Arc::new(Shared::default());
        self.shared = Arc::clone(&shared);
        self.all = true;
        self.cheap = false;
        self.source = None;
        // The rows shown came from the first CAP entries (a listing that can show all has more).
        self.floor = CAP;
        self.read = 0;
        self.whole = false;
        self.show_all = None;
        self.settled = false;
        let wake = self.bg.wake;
        start(self.bg, move || match again() {
            Ok(entries) => read(entries, &shared, &mut News::new(wake), ALL_CAP, true),
            Err(_) => {
                shared.finish(End::Damaged);
                wake();
            }
        });
    }

    /// Whether a folder starts open: real filesystem folders start collapsed until clicked;
    /// archive listings open every folder when short, else only a single root folder.
    fn open_by_default(&self, row: &Row, roots: usize) -> bool {
        if self.folder.is_some() {
            return false;
        }
        self.rows.len() <= OPEN_ALL_UP_TO || (roots == 1 && row.depth == 0)
    }

    fn is_open(&self, row: &Row, roots: usize) -> bool {
        self.toggled.get(&row.path).copied().unwrap_or_else(|| self.open_by_default(row, roots))
    }

    /// Recomputes [`Listing::shown`] from the rows and which folders are open.
    fn shown(&mut self) {
        let roots = self.rows.iter().filter(|r| r.depth == 0).count();
        let mut shown = Vec::with_capacity(self.rows.len());
        // Rows deeper than this are inside a closed folder.
        let mut closed_below = usize::MAX;
        for (i, r) in self.rows.iter().enumerate() {
            if r.depth > closed_below {
                continue;
            }
            closed_below = usize::MAX;
            shown.push(i);
            if r.is_dir && !self.is_open(r, roots) {
                closed_below = r.depth;
            }
        }
        self.shown = shown;
        self.opens = self.rows.iter().map(|r| r.is_dir && self.is_open(r, roots)).collect();
    }

    /// The line above the column names: how many files and folders, and their size.
    fn summary(&self) -> String {
        let more = self.shared.more.load(Relaxed);
        let more_dirs = self.shared.more_dirs.load(Relaxed).min(more);
        let counting = self.shared.phase.load(Relaxed) != DONE;
        let uncounted = self.shared.uncounted.load(Relaxed);
        let mut files = self.tally.files.saturating_add(more - more_dirs);
        let mut dirs = self.tally.dirs.saturating_add(more_dirs);
        let mut bytes = self.tally.bytes.saturating_add(self.shared.more_bytes.load(Relaxed));
        let mut truncated = false;
        let mut scanning = false;
        if let Some(tree) = &self.folder {
            scanning = !tree.scan.done.load(Relaxed);
            let top = tree.scan.state.lock().unwrap_or_else(|p| p.into_inner()).top;
            files = files.saturating_add(top.files);
            dirs = dirs.saturating_add(top.dirs);
            bytes = bytes.saturating_add(top.bytes);
            truncated |= top.truncated;
        }
        let plus = if (counting && more > 0) || uncounted || truncated || scanning { "+" } else { "" };
        let count = |n: usize, one: &str, many: &str| format!("{n}{plus} {}", if n == 1 { one } else { many });
        let mut s = count(files, "file", "files");
        if dirs > 0 {
            s = format!("{s} in {}", count(dirs, "folder", "folders"));
        }
        if bytes > 0 && !self.late_size {
            s = format!("{s}, {}{plus}", size_text(bytes));
        }
        s
    }

    /// The line after the entries, if any.
    fn footer(&self) -> Option<String> {
        let more = self.shared.more.load(Relaxed);
        let some = !self.rows.is_empty();
        match self.shared.phase.load(Relaxed) {
            READING => Some("Reading\u{2026}".to_string()),
            COUNTING if self.late_size => None,
            COUNTING if more > 0 => Some(format!("and {more}+ more")),
            COUNTING => Some("Reading\u{2026}".to_string()),
            _ => match self.shared.end() {
                End::Damaged if some => Some(format!("{}The rest of this archive is damaged", and_more(more))),
                End::Damaged => Some("This archive is damaged".to_string()),
                End::Encrypted if some => Some(format!("{}The rest of this archive's file names are encrypted", and_more(more))),
                End::Encrypted => Some("This archive's file names are encrypted, so they can't be listed".to_string()),
                End::Complete if self.shared.uncounted.load(Relaxed) => Some("and more".to_string()),
                End::Complete if more > 0 => Some(format!("and {more} more")),
                End::Complete if !some => Some(self.empty.to_string()),
                End::Complete => None,
            },
        }
    }
}

/// The link at the end of a listing that stopped at [`CAP`].
const SHOW_ALL: &str = "Show all";

/// "and N more. " ahead of a note, when there are more.
fn and_more(more: usize) -> String {
    if more > 0 {
        format!("and {more} more. ")
    } else {
        String::new()
    }
}

struct ScanBudget {
    entries: usize,
    started: Instant,
}

/// Computes recursive sizes for each top-level subfolder in `top_dirs`, respecting entry,
/// depth, and wall-time caps, and skipping symbolic links/junctions.
fn scan_folder(top_dirs: &[String], list_sub: &ListSub, scan: &FolderScan, news: &mut News) {
    let mut budget = ScanBudget { entries: 0, started: Instant::now() };
    for rel in top_dirs {
        if scan.stop.load(Relaxed) {
            return;
        }
        let stat = walk_dir(rel, 1, list_sub, scan, &mut budget, news);
        if scan.stop.load(Relaxed) {
            return;
        }
        let mut state = scan.state.lock().unwrap_or_else(|p| p.into_inner());
        state.top.files = state.top.files.saturating_add(stat.files);
        state.top.dirs = state.top.dirs.saturating_add(stat.dirs);
        state.top.bytes = state.top.bytes.saturating_add(stat.bytes);
        state.top.truncated |= stat.truncated;
        state.stats.insert(rel.clone(), stat);
        drop(state);
        scan.version.fetch_add(1, Relaxed);
        news.tell();
    }
    scan.done.store(true, Relaxed);
    scan.version.fetch_add(1, Relaxed);
    news.now();
}

fn walk_dir(rel: &str, depth: usize, list_sub: &ListSub, scan: &FolderScan, budget: &mut ScanBudget, news: &mut News) -> DirStat {
    if scan.stop.load(Relaxed) {
        return DirStat::default();
    }
    if depth > MAX_SCAN_DEPTH || budget.entries >= MAX_SCAN_ENTRIES || budget.started.elapsed().as_millis() as u64 >= MAX_SCAN_MS {
        return DirStat { truncated: true, ..DirStat::default() };
    }
    let remain = MAX_SCAN_ENTRIES.saturating_sub(budget.entries);
    let Ok(children) = list_sub(rel, remain.saturating_add(1)) else {
        return DirStat { truncated: true, ..DirStat::default() };
    };
    let mut stat = DirStat::default();
    for child in children {
        if scan.stop.load(Relaxed) {
            return stat;
        }
        if budget.entries >= MAX_SCAN_ENTRIES || budget.started.elapsed().as_millis() as u64 >= MAX_SCAN_MS {
            stat.truncated = true;
            break;
        }
        budget.entries += 1;
        if child.is_link {
            if child.entry.is_dir {
                let child_rel = format!("{rel}/{}", child.entry.name);
                scan.links.lock().unwrap_or_else(|p| p.into_inner()).insert(child_rel);
            }
            continue;
        }
        if child.entry.is_dir {
            stat.dirs = stat.dirs.saturating_add(1);
            let child_rel = format!("{rel}/{}", child.entry.name);
            let sub = walk_dir(&child_rel, depth + 1, list_sub, scan, budget, news);
            stat.bytes = stat.bytes.saturating_add(sub.bytes);
            stat.files = stat.files.saturating_add(sub.files);
            stat.dirs = stat.dirs.saturating_add(sub.dirs);
            stat.truncated |= sub.truncated;
            if depth <= 8 && !scan.stop.load(Relaxed) {
                let mut state = scan.state.lock().unwrap_or_else(|p| p.into_inner());
                if state.stats.len() < MAX_STAT_DIRS {
                    state.stats.insert(child_rel, sub);
                    scan.version.fetch_add(1, Relaxed);
                }
                drop(state);
                news.tell();
            }
        } else {
            stat.files = stat.files.saturating_add(1);
            stat.bytes = stat.bytes.saturating_add(child.entry.size.unwrap_or(0));
        }
    }
    stat
}

/// A folder in box `r`, from flat fills only (shapes would start GDI+ for every listing, about
/// 10 ms on the first paint): a tab on the top left, then the body.
fn folder_icon(f: &mut Frame, r: Rect, color: Color) {
    let tab_h = (r.h / 5).max(1);
    f.fill(Rect::new(r.x, r.y, r.w * 2 / 5, tab_h + 1), color);
    f.fill(Rect::new(r.x, r.y + tab_h, r.w, r.h - tab_h), color);
}

/// A page in box `r`: its outline, `pen` thick, and two lines of "text".
fn file_icon(f: &mut Frame, r: Rect, color: Color, pen: i32) {
    f.fill(Rect::new(r.x, r.y, r.w, pen), color);
    f.fill(Rect::new(r.x, r.bottom() - pen, r.w, pen), color);
    f.fill(Rect::new(r.x, r.y, pen, r.h), color);
    f.fill(Rect::new(r.right() - pen, r.y, pen, r.h), color);
    let inner = r.w - 4 * pen;
    if inner > 0 {
        f.fill(Rect::new(r.x + 2 * pen, r.y + r.h / 3, inner, pen), color);
        f.fill(Rect::new(r.x + 2 * pen, r.y + r.h * 2 / 3 - pen / 2, inner * 2 / 3, pen), color);
    }
}

impl Document for Listing {
    fn kind(&self) -> &'static str {
        match &self.inside {
            Some(i) => i.doc.kind(),
            None => self.kind,
        }
    }

    fn edit_offered(&self) -> bool {
        match &self.inside {
            Some(i) if matches!(i.file, InsideFile::Disk(_)) => i.doc.edit_offered(),
            _ => false,
        }
    }

    fn view(&mut self, vp: &Viewport, m: &dyn Measure) -> Frame {
        if let Some(inside) = &mut self.inside {
            let is_folder = self.folder.is_some();
            let pos = inside.pos;
            let mut f = inside.doc.view(vp, m);
            if !vp.text_only {
                inside.button = back_button(&mut f, vp, m, is_folder, pos);
            }
            return f;
        }
        self.catch_up();
        if self.is_grid() {
            return self.view_grid(vp, m);
        }
        if let Some(tree) = &mut self.folder {
            tree.grid_toggle = None;
            tree.grid_back = None;
        }
        let footer = self.footer();
        let show_all = self.can_show_all();
        self.show_all = None;
        let colors = theme::surround();
        let style = TextStyle::sized(vp.px(12)).colored(colors.text);
        let dir_style = TextStyle { bold: true, ..style };
        let dim = style.colored(colors.dim);
        let Layout { pad, row_h, top } = self.layout(vp, m);
        let date_w = m.text_width("0000-00-00 00:00", &dim) + vp.px(4);
        let size_w = m.text_width("000.0 KB", &dim) + vp.px(4);
        let gap = vp.px(16);
        let date_x = (vp.width - pad - date_w).max(pad);
        let size_x = (date_x - gap - size_w).max(pad);
        let name_w = (size_x - gap - pad).max(0);
        let indent = vp.px(16);
        let arrow_w = vp.px(14);
        let icon_w = vp.px(14);
        let icon_h = vp.px(11);
        let icon_gap = vp.px(6);
        let dark = theme::is_dark();
        let folder_color = if dark { Color::hex(0xD8A545) } else { Color::hex(0xE0A93A) };
        let stripe = mix(colors.bg, colors.text, if dark { 0.05 } else { 0.035 });
        let rule = mix(colors.bg, colors.text, 0.18);
        let picked = if dark { Color::hex(0x2E4A66) } else { Color::hex(0xCCE4F7) };

        // A finished copy clears the picks; its message stays in the bar until the next click.
        let state = self.copy.as_ref().map(|j| j.state());
        if let (Some(CopyState::Finished(text)), Some(job)) = (&state, &self.copy) {
            self.selected.clear();
            self.anchor = None;
            *job.state.lock().unwrap_or_else(|p| p.into_inner()) = CopyState::Shown(text.clone());
        }
        let state = self.copy.as_ref().map(|j| j.state());
        let bar_text = match &state {
            Some(CopyState::Unpacking(n)) => Some(format!("Unpacking {n} {}\u{2026}", if *n == 1 { "file" } else { "files" })),
            Some(CopyState::Waiting) => Some("Pick a folder to copy to\u{2026}".to_string()),
            Some(CopyState::Shown(text)) if self.selected.is_empty() => Some(text.clone()),
            _ if !self.selected.is_empty() => Some(format!("{} selected", self.selected.len())),
            _ => None,
        };
        let bar_h = if bar_text.is_some() && !vp.text_only { 2 * row_h } else { 0 };

        let count = self.shown.len() + usize::from(footer.is_some());
        let extent = Size { width: vp.width, height: top + pad + count as i32 * row_h + bar_h };
        let line = row_h;
        let steps = Steps { line_x: line, line_y: line, page_y: (vp.height - line).max(line), wheel_y: 3 * line };
        let mut f = Frame::new(colors.bg, extent, steps);

        // A summary line and the column names above the rows, once there are rows.
        if !self.rows.is_empty() && vp.scroll_y < top {
            let y = pad - vp.scroll_y;
            let toggle_rect = if self.folder.is_some() && self.ctx.is_some() && !vp.text_only {
                let r = draw_grid_toggle(&mut f, vp, m, vp.width - pad, y, row_h, false);
                if let Some(tree) = &mut self.folder {
                    tree.grid_toggle = Some(r);
                }
                Some(r)
            } else {
                None
            };
            let summary_w = toggle_rect.map_or((vp.width - 2 * pad).max(0), |r| (r.x - pad - vp.px(8)).max(0));
            f.text(Rect::new(pad, y, summary_w, row_h), self.summary(), style.colored(colors.soft));
            let y = y + row_h;
            f.text(Rect::new(pad, y, name_w, row_h), "Name", dim);
            f.text(Rect::new(size_x, y, size_w, row_h), "Size", TextStyle { align: Align::Right, ..dim });
            f.text(Rect::new(date_x, y, date_w, row_h), "Modified", dim);
            f.fill(Rect::new(pad, y + row_h + vp.px(2), (vp.width - 2 * pad).max(0), vp.px(1)), rule);
        }

        let first = ((vp.scroll_y - top).max(0) / row_h) as usize;
        let last = ((vp.scroll_y + vp.height - top).max(0) / row_h) as usize + 1;
        for i in first..last.min(count) {
            let y = top + i as i32 * row_h - vp.scroll_y;
            match self.shown.get(i).map(|&at| (at, &self.rows[at])) {
                Some((at, r)) => {
                    if self.selected.contains(&r.key()) {
                        f.fill(Rect::new(pad / 2, y, (vp.width - pad).max(0), row_h), picked);
                    } else if i % 2 == 1 {
                        f.fill(Rect::new(pad / 2, y, (vp.width - pad).max(0), row_h), stripe);
                    }
                    let x = pad + r.depth.min(32) as i32 * indent;
                    if r.is_dir && !r.no_arrow {
                        arrow(&mut f, x + arrow_w / 2, y + row_h / 2, vp.px(4), self.opens[at], colors.dim);
                    }
                    let x = x + arrow_w;
                    if r.is_dir {
                        folder_icon(&mut f, Rect::new(x, y + (row_h - icon_h) / 2, icon_w, icon_h), folder_color);
                    } else {
                        let h = icon_h + vp.px(2);
                        let w = (h as f32 * 0.78).round() as i32;
                        file_icon(&mut f, Rect::new(x + (icon_w - w) / 2, y + (row_h - h) / 2, w, h), colors.dim, vp.px(1));
                    }
                    let text_x = x + icon_w + icon_gap;
                    let s = if r.is_dir { dir_style } else { style };
                    f.text(Rect::new(text_x, y + vp.px(3), (pad + name_w - text_x).max(0), row_h), r.name.clone(), s);
                    let size = if self.late_size && !r.is_dir { "\u{2026}" } else { r.size.as_str() };
                    if !size.is_empty() {
                        f.text(Rect::new(size_x, y + vp.px(3), size_w, row_h), size.to_string(), TextStyle { align: Align::Right, ..dim });
                    }
                    if !r.date.is_empty() {
                        f.text(Rect::new(date_x, y + vp.px(3), date_w, row_h), r.date.clone(), dim);
                    }
                }
                None => {
                    if let Some(text) = &footer {
                        f.text(Rect::new(pad, y + vp.px(3), (vp.width - 2 * pad).max(0), row_h), text.clone(), dim);
                        if show_all && !vp.text_only {
                            let link = TextStyle { underline: true, ..style.colored(theme::palette().link) };
                            let x = pad + m.text_width(text, &dim) + vp.px(12);
                            let w = m.text_width(SHOW_ALL, &link);
                            f.text(Rect::new(x, y + vp.px(3), w, row_h), SHOW_ALL, link);
                            self.show_all = Some(Rect::new(x - vp.px(4), y, w + vp.px(8), row_h));
                        }
                    }
                }
            }
        }
        self.bar = None;
        if let (Some(text), true) = (bar_text, bar_h > 0) {
            let y = vp.height - bar_h;
            f.fill(Rect::new(0, y, vp.width, bar_h), mix(colors.bg, colors.text, 0.08));
            f.fill(Rect::new(0, y, vp.width, vp.px(1)), rule);
            let busy = matches!(state, Some(CopyState::Unpacking(_) | CopyState::Waiting));
            let button = |f: &mut Frame, right: i32, label: &str, dark_fill: bool| -> Rect {
                let st = if dark_fill { style.colored(Color::hex(0xFFFFFF)) } else { style };
                let w = m.text_width(label, &st) + vp.px(24);
                let h = m.line_height(&st) + vp.px(10);
                let r = Rect::new(right - w, y + (bar_h - h) / 2, w, h);
                f.fill(r, if dark_fill { Color::hex(0x2B6CB0) } else { mix(colors.bg, colors.text, 0.16) });
                f.text(Rect::new(r.x + vp.px(12), r.y + vp.px(5), w - vp.px(24), h), label.to_string(), st);
                r
            };
            let none = Rect::new(0, 0, 0, 0);
            let (copy, clear) = if busy {
                (none, none)
            } else if self.selected.is_empty() {
                (none, button(&mut f, vp.width - pad, "OK", false))
            } else {
                let clear = button(&mut f, vp.width - pad, "Clear", false);
                (button(&mut f, clear.x - vp.px(8), "Copy to\u{2026}", true), clear)
            };
            let text_right = if copy.w > 0 { copy.x } else if clear.w > 0 { clear.x } else { vp.width - pad };
            f.text(Rect::new(pad, y + (bar_h - row_h) / 2 + vp.px(3), (text_right - pad - vp.px(8)).max(0), row_h), text, style);
            self.bar = Some((copy, clear, Rect::new(0, y, vp.width, bar_h)));
        }
        f
    }

    /// A click on a folder's row opens or closes it (or drills into it in Grid mode); on a
    /// file's, previews it in the listing's place, where Back or Esc returns as it was.
    fn click(&mut self, vp: &Viewport, m: &dyn Measure, x: i32, y: i32) -> Option<Viewport> {
        if let Some(inside) = &mut self.inside {
            let b = inside.button;
            if x >= b.x && x < b.right() && y >= b.y && y < b.bottom() {
                let back = inside.back;
                self.close_inside();
                return Some(back);
            }
            return inside.doc.click(vp, m, x, y);
        }
        if self.folder.as_ref().and_then(|f| f.grid_toggle).is_some_and(|r| inside(r, x, y)) {
            let next = !self.is_grid();
            self.set_grid_mode(next, true);
            return Some(vp.scrolled(0, 0));
        }
        if self.is_grid() {
            if self.folder.as_ref().and_then(|f| f.grid_back).is_some_and(|r| inside(r, x, y)) {
                return self.go_back_one();
            }
            if self.show_all.is_some_and(|r| inside(r, x, y)) {
                self.show_all();
                return Some(*vp);
            }
            let idx = self.grid_tile_at(vp, m, x, y)?;
            let item = self.folder.as_ref()?.grid_items.get(idx)?.clone();
            if item.is_dir {
                if item.is_link {
                    return None;
                }
                let prev_dir = self.folder.as_ref()?.grid_dir.clone();
                if self.load_grid_dir(&item.rel) {
                    if let Some(tree) = &mut self.folder {
                        tree.grid_stack.push((prev_dir, *vp));
                    }
                    return Some(vp.scrolled(0, 0));
                }
                return None;
            }
            let siblings = self.sibling_files();
            let pos = siblings.iter().position(|(p, _)| *p == item.rel).map(|i| (i + 1, siblings.len()));
            self.open_inside_entry(item.rel, item.name, pos, *vp);
            return Some(vp.scrolled(0, 0).zoomed(1.0));
        }
        if self.bar.is_some_and(|(_, _, bar)| inside(bar, x, y)) {
            return None;
        }
        if self.show_all.is_some_and(|r| inside(r, x, y)) {
            self.show_all();
            return Some(*vp);
        }
        let at = self.row_at(vp, m, y)?;
        if !self.rows[at].is_dir {
            if !self.opens_files() {
                return None;
            }
            self.open_inside(at, vp);
            return Some(vp.scrolled(0, 0).zoomed(1.0));
        }
        let path = self.rows[at].path.clone();
        let open = !self.opens[at];
        if open && !self.rows[at].loaded && self.folder.is_some() {
            self.expand_folder(at);
        }
        self.toggled.insert(path, open);
        self.shown();
        Some(*vp)
    }

    /// Ctrl+click picks a row (or drops it), Shift+click picks a run of rows; the bar at the
    /// bottom then offers "Copy to..." (archives only).
    fn click_with(&mut self, vp: &Viewport, m: &dyn Measure, x: i32, y: i32, ctrl: bool, shift: bool) -> Option<Viewport> {
        if self.inside.is_some() || self.extract.is_none() || self.late_size {
            return self.click(vp, m, x, y);
        }
        if let Some((copy, clear, bar)) = self.bar {
            if inside(bar, x, y) {
                let state = self.copy.as_ref().map(|j| j.state());
                let busy = matches!(state, Some(CopyState::Unpacking(_) | CopyState::Waiting));
                if inside(copy, x, y) && !busy && !self.selected.is_empty() {
                    self.start_copy();
                } else if inside(clear, x, y) && !busy {
                    self.selected.clear();
                    self.anchor = None;
                    self.copy = None;
                }
                return Some(*vp);
            }
        }
        if !(ctrl || shift) {
            return self.click(vp, m, x, y);
        }
        let at = self.row_at(vp, m, y)?;
        self.pick(at, shift);
        Some(*vp)
    }

    fn clickable_at(&mut self, vp: &Viewport, m: &dyn Measure, x: i32, y: i32) -> bool {
        if let Some(inside) = &mut self.inside {
            let b = inside.button;
            return (x >= b.x && x < b.right() && y >= b.y && y < b.bottom()) || inside.doc.clickable_at(vp, m, x, y);
        }
        if self.folder.as_ref().and_then(|f| f.grid_toggle).is_some_and(|r| inside(r, x, y)) {
            return true;
        }
        if self.is_grid() {
            if self.folder.as_ref().and_then(|f| f.grid_back).is_some_and(|r| inside(r, x, y)) {
                return true;
            }
            if self.show_all.is_some_and(|r| inside(r, x, y)) {
                return true;
            }
            return self.grid_tile_at(vp, m, x, y).is_some_and(|idx| {
                self.folder.as_ref().and_then(|f| f.grid_items.get(idx)).is_some_and(|i| !i.is_dir || !i.is_link)
            });
        }
        if self.bar.is_some_and(|(_, _, bar)| inside(bar, x, y)) {
            return true;
        }
        if self.show_all.is_some_and(|r| inside(r, x, y)) {
            return true;
        }
        self.row_at(vp, m, y).is_some_and(|at| self.rows[at].is_dir || self.opens_files())
    }

    fn tabs(&self) -> Vec<String> {
        self.inside.as_ref().map_or_else(Vec::new, |i| i.doc.tabs())
    }

    fn active_tab(&self) -> usize {
        self.inside.as_ref().map_or(0, |i| i.doc.active_tab())
    }

    fn select_tab(&mut self, index: usize) -> bool {
        self.inside.as_mut().is_some_and(|i| i.doc.select_tab(index))
    }

    fn selectable(&mut self) -> Selectable<'_> {
        let grid = self.is_grid();
        match &mut self.inside {
            Some(i) => i.doc.selectable(),
            None if grid => Selectable::Nothing,
            None => Selectable::Text,
        }
    }

    fn busy(&self) -> bool {
        self.inside.as_ref().is_some_and(|i| i.doc.busy())
    }

    fn capped(&self) -> bool {
        self.inside.as_ref().is_some_and(|i| i.doc.capped())
    }

    fn view_key(&self) -> Option<&'static str> {
        self.inside.as_ref().and_then(|i| i.doc.view_key())
    }

    fn stop_before_exit(&self) -> bool {
        self.inside.as_ref().is_some_and(|i| i.doc.stop_before_exit())
    }

    fn page_at(&self, vp: &Viewport) -> Option<usize> {
        self.inside.as_ref().and_then(|i| i.doc.page_at(vp))
    }

    fn page_count(&self) -> Option<usize> {
        self.inside.as_ref().and_then(|i| i.doc.page_count())
    }

    fn page_shape(&self, page: usize) -> Option<(f32, f32)> {
        self.inside.as_ref().and_then(|i| i.doc.page_shape(page))
    }

    fn draw_thumbnail(&mut self, f: &mut Frame, page: usize, rect: Rect, m: &dyn Measure) {
        if let Some(i) = &mut self.inside {
            i.doc.draw_thumbnail(f, page, rect, m);
        }
    }

    fn thumbnails_costly(&self) -> bool {
        self.inside.as_ref().is_some_and(|i| i.doc.thumbnails_costly())
    }

    fn page_scroll(&self, vp: &Viewport, page: usize) -> Option<i32> {
        self.inside.as_ref().and_then(|i| i.doc.page_scroll(vp, page))
    }

    fn media_key(&mut self, key: super::media::PlayKey) -> bool {
        self.inside.as_mut().is_some_and(|i| i.doc.media_key(key))
    }

    fn drag(&mut self, vp: &Viewport, x: i32, y: i32) -> bool {
        self.inside.as_mut().is_some_and(|i| i.doc.drag(vp, x, y))
    }

    fn take_volume(&mut self) -> Option<u8> {
        self.inside.as_mut().and_then(|i| i.doc.take_volume())
    }

    fn repaint_after(&self) -> Option<u32> {
        self.inside.as_ref().and_then(|i| i.doc.repaint_after())
    }

    fn servers_answered(&mut self, ask: u32, yes: bool) -> bool {
        self.inside.as_mut().is_some_and(|i| i.doc.servers_answered(ask, yes))
    }

    fn active_path(&self) -> Option<PathBuf> {
        if let Some(inside) = &self.inside {
            if let Some(nested) = inside.doc.active_path() {
                return Some(nested);
            }
            return match &inside.file {
                InsideFile::Disk(p) => Some(p.clone()),
                InsideFile::Temp(_) | InsideFile::None => None,
            };
        }
        if let Some(tree) = self.folder.as_ref().filter(|f| f.grid && !f.grid_dir.is_empty()) {
            return join_rel(&tree.root, &tree.grid_dir).ok();
        }
        None
    }

    fn active_breadcrumb(&self) -> Option<String> {
        if let Some(inside) = &self.inside {
            let own = if inside.rel_path.is_empty() { inside.name.clone() } else { fmt_rel(&inside.rel_path) };
            return match inside.doc.active_breadcrumb() {
                Some(nested) if !nested.is_empty() => Some(format!("{own} \u{203A} {nested}")),
                _ => Some(own),
            };
        }
        if let Some(tree) = self.folder.as_ref().filter(|f| f.grid && !f.grid_dir.is_empty()) {
            return Some(fmt_rel(&tree.grid_dir));
        }
        None
    }

    fn is_inside(&self) -> bool {
        self.inside.is_some() || self.folder.as_ref().is_some_and(|f| f.grid && !f.grid_dir.is_empty())
    }

    fn step_inside(&mut self, delta: isize, vp: &Viewport) -> Option<Viewport> {
        self.step_inside_file(delta, vp)
    }

    fn go_back(&mut self) -> Option<Viewport> {
        self.go_back_one()
    }

    fn set_grid(&mut self, on: bool) -> bool {
        self.set_grid_mode(on, false)
    }

    fn toggle_grid(&mut self) -> Option<bool> {
        if self.inside.is_some() || self.folder.is_none() || self.ctx.is_none() {
            return None;
        }
        let next = !self.is_grid();
        self.set_grid_mode(next, false).then_some(next)
    }

    fn take_grid_change(&mut self) -> Option<bool> {
        self.folder.as_mut().and_then(|f| f.grid_changed.take())
    }
}

/// The "Back" button over a file previewed from an archive or folder: top centre, like a tab, so
/// it stays clear of a PDF's page label (top left), the Pin and Fill/Fit buttons (top right) and
/// a workbook's sheet tabs (bottom). Returns where it was drawn.
fn back_button(f: &mut Frame, vp: &Viewport, m: &dyn Measure, is_folder: bool, pos: Option<(usize, usize)>) -> Rect {
    let style = TextStyle::sized(vp.px(12)).colored(Color::hex(0xFFFFFF));
    let text = if is_folder {
        match pos {
            Some((i, n)) if n > 1 => format!("\u{2039}  Back to the folder  ({i} / {n})"),
            _ => "\u{2039}  Back to the folder".to_string(),
        }
    } else {
        "\u{2039}  Back to the archive".to_string()
    };
    let w = m.text_width(&text, &style) + vp.px(20);
    let h = m.line_height(&style) + vp.px(8);
    let r = Rect::new((vp.width - w) / 2, vp.px(8), w, h);
    f.fill(r, Color::hex(0x2B2B2B));
    f.text(Rect::new(r.x + vp.px(10), r.y + vp.px(4), w - vp.px(20), h), text, style);
    r
}

/// Draws the segmented `List | Grid` button right-aligned at `right`, vertically centered in `row_h`.
fn draw_grid_toggle(f: &mut Frame, vp: &Viewport, m: &dyn Measure, right: i32, y: i32, row_h: i32, grid: bool) -> Rect {
    let colors = theme::surround();
    let dark = theme::is_dark();
    let st = TextStyle::sized(vp.px(11)).colored(colors.dim);
    let active_st = TextStyle::sized(vp.px(11)).colored(colors.text);
    let pad_x = vp.px(8);
    let list_w = m.text_width("List", &active_st) + 2 * pad_x;
    let grid_w = m.text_width("Grid", &active_st) + 2 * pad_x;
    let h = (m.line_height(&st) + vp.px(6)).min(row_h);
    let w = list_w + grid_w;
    let r = Rect::new((right - w).max(0), y + (row_h - h) / 2, w, h);
    let bg = mix(colors.bg, colors.text, if dark { 0.08 } else { 0.06 });
    let active_bg = mix(colors.bg, colors.text, if dark { 0.22 } else { 0.16 });
    f.fill(r, bg);
    let list_r = Rect::new(r.x, r.y, list_w, h);
    let grid_r = Rect::new(r.x + list_w, r.y, grid_w, h);
    f.fill(if grid { grid_r } else { list_r }, active_bg);
    let ty = r.y + (h - m.line_height(&st)) / 2;
    f.text(Rect::new(list_r.x + pad_x, ty, list_w - 2 * pad_x, h), "List", if grid { st } else { active_st });
    f.text(Rect::new(grid_r.x + pad_x, ty, grid_w - 2 * pad_x, h), "Grid", if grid { active_st } else { st });
    r
}

fn inside(r: Rect, x: i32, y: i32) -> bool {
    x >= r.x && x < r.right() && y >= r.y && y < r.bottom()
}

/// Fits a `src_w x src_h` bitmap inside `box_r` preserving aspect ratio, centered, never enlarging.
fn fit_thumb(box_r: Rect, src_w: i32, src_h: i32) -> Rect {
    if src_w <= 0 || src_h <= 0 || box_r.w <= 0 || box_r.h <= 0 {
        return box_r;
    }
    let scale = (box_r.w as f32 / src_w as f32).min(box_r.h as f32 / src_h as f32).min(1.0);
    let w = ((src_w as f32 * scale).round() as i32).clamp(1, box_r.w);
    let h = ((src_h as f32 * scale).round() as i32).clamp(1, box_r.h);
    Rect::new(box_r.x + (box_r.w - w) / 2, box_r.y + (box_r.h - h) / 2, w, h)
}

/// Splits `name` into at most 2 lines fitting within `max_w` (ellipsizing line 2 if needed).
fn wrap_tile_name(name: &str, max_w: i32, m: &dyn Measure, style: &TextStyle) -> (String, Option<String>) {
    if max_w <= 0 || m.text_width(name, style) <= max_w {
        return (name.to_string(), None);
    }
    let chars: Vec<char> = name.chars().collect();
    let mut split = 1usize;
    for i in 1..=chars.len() {
        let s: String = chars[..i].iter().collect();
        if m.text_width(&s, style) > max_w {
            break;
        }
        split = i;
    }
    let line1: String = chars[..split].iter().collect();
    let rest: String = chars[split..].iter().collect();
    if m.text_width(&rest, style) <= max_w {
        return (line1, Some(rest));
    }
    let rest_chars: Vec<char> = rest.chars().collect();
    let mut take = 0usize;
    for i in 1..=rest_chars.len() {
        let mut s: String = rest_chars[..i].iter().collect();
        s.push('\u{2026}');
        if m.text_width(&s, style) > max_w {
            break;
        }
        take = i;
    }
    let mut line2: String = rest_chars[..take].iter().collect();
    line2.push('\u{2026}');
    (line1, Some(line2))
}

/// Where the rows go in a viewport.
struct Layout {
    pad: i32,
    row_h: i32,
    /// The top of the first row, below the summary line and the column names.
    top: i32,
}

/// Grid geometry for a viewport (medium ~140px thumbnail boxes).
struct GridLayout {
    pad: i32,
    gap: i32,
    header_h: i32,
    top: i32,
    thumb_w: i32,
    thumb_h: i32,
    tile_pad: i32,
    tile_w: i32,
    tile_h: i32,
    cols: usize,
    left: i32,
}

impl Listing {
    fn layout(&self, vp: &Viewport, m: &dyn Measure) -> Layout {
        let style = TextStyle::sized(vp.px(12));
        let pad = vp.px(16);
        let row_h = m.line_height(&style) + vp.px(6);
        let head_h = if self.rows.is_empty() { 0 } else { 2 * row_h + vp.px(4) };
        Layout { pad, row_h, top: pad + head_h }
    }

    fn grid_layout(&self, vp: &Viewport, m: &dyn Measure) -> GridLayout {
        let style = TextStyle::sized(vp.px(12));
        let label_style = TextStyle::sized(vp.px(11));
        let pad = vp.px(16);
        let gap = vp.px(12);
        let row_h = m.line_height(&style) + vp.px(6);
        let header_h = row_h + vp.px(16);
        let top = header_h + vp.px(12);
        let thumb_w = vp.px(140);
        let thumb_h = vp.px(112);
        let tile_pad = vp.px(6);
        let label_h = m.line_height(&label_style) * 2 + vp.px(4);
        let tile_w = thumb_w + 2 * tile_pad;
        let tile_h = tile_pad + thumb_h + vp.px(4) + label_h + tile_pad;
        let avail = (vp.width - 2 * pad).max(tile_w);
        let cols = ((avail + gap) / (tile_w + gap)).max(1) as usize;
        let grid_w = cols as i32 * tile_w + (cols as i32 - 1) * gap;
        let left = ((vp.width - grid_w) / 2).max(pad);
        GridLayout { pad, gap, header_h, top, thumb_w, thumb_h, tile_pad, tile_w, tile_h, cols, left }
    }

    fn grid_tile_at(&self, vp: &Viewport, m: &dyn Measure, x: i32, y: i32) -> Option<usize> {
        let gl = self.grid_layout(vp, m);
        if y < gl.header_h {
            return None;
        }
        let gx = x - gl.left;
        let gy = y + vp.scroll_y - gl.top;
        if gx < 0 || gy < 0 {
            return None;
        }
        let step_x = gl.tile_w + gl.gap;
        let step_y = gl.tile_h + gl.gap;
        let col = (gx / step_x) as usize;
        let row = (gy / step_y) as usize;
        if col >= gl.cols || (gx % step_x) >= gl.tile_w || (gy % step_y) >= gl.tile_h {
            return None;
        }
        let idx = row * gl.cols + col;
        let len = self.folder.as_ref()?.grid_items.len();
        (idx < len).then_some(idx)
    }

    fn view_grid(&mut self, vp: &Viewport, m: &dyn Measure) -> Frame {
        self.sync_grid_root();
        let show_all = self.folder.as_ref().is_some_and(|f| f.grid_dir.is_empty()) && self.can_show_all();
        let footer = if self.folder.as_ref().is_some_and(|f| f.grid_dir.is_empty()) { self.footer() } else { None };
        self.show_all = None;
        self.bar = None;

        let colors = theme::surround();
        let dark = theme::is_dark();
        let style = TextStyle::sized(vp.px(12)).colored(colors.text);
        let label_style = TextStyle::sized(vp.px(11)).colored(colors.text);
        let dim = TextStyle::sized(vp.px(11)).colored(colors.dim);
        let folder_color = if dark { Color::hex(0xD8A545) } else { Color::hex(0xE0A93A) };
        let card_bg = mix(colors.bg, colors.text, if dark { 0.055 } else { 0.04 });
        let box_bg = mix(colors.bg, colors.text, if dark { 0.09 } else { 0.065 });
        let rule = mix(colors.bg, colors.text, 0.18);
        let gl = self.grid_layout(vp, m);

        let items = self.folder.as_ref().map(|f| f.grid_items.clone()).unwrap_or_default();
        let grid_dir = self.folder.as_ref().map(|f| f.grid_dir.clone()).unwrap_or_default();
        let root = self.folder.as_ref().map(|f| f.root.clone()).unwrap_or_default();
        let total_rows = items.len().div_ceil(gl.cols);
        let step_y = gl.tile_h + gl.gap;
        let footer_h = if footer.is_some() || items.is_empty() { m.line_height(&style) + vp.px(16) } else { 0 };
        let content_h = if total_rows == 0 { 0 } else { total_rows as i32 * gl.tile_h + (total_rows as i32 - 1) * gl.gap };
        let extent = Size { width: vp.width, height: gl.top + content_h + footer_h + gl.pad };
        let steps = Steps { line_x: gl.tile_w, line_y: step_y / 2, page_y: (vp.height - gl.header_h).max(step_y), wheel_y: step_y };
        let mut f = Frame::new(colors.bg, extent, steps);

        let first_row = ((vp.scroll_y - gl.top).max(0) / step_y) as usize;
        let last_row = (((vp.scroll_y + vp.height - gl.top).max(0) / step_y) as usize + 1).min(total_rows);
        let preload_end = (last_row + 1).min(total_rows);
        let thumb_max = Size { width: gl.thumb_w, height: gl.thumb_h };
        let mut wanted: Vec<ThumbRequest> = Vec::new();
        let label_lh = m.line_height(&label_style);

        if let Some(tree) = &self.folder {
            let mut st = tree.thumbs.state.lock().unwrap_or_else(|p| p.into_inner());
            for row in first_row..preload_end {
                for col in 0..gl.cols {
                    let idx = row * gl.cols + col;
                    let Some(item) = items.get(idx) else { break };
                    let visible = row < last_row;
                    let tile_x = gl.left + col as i32 * (gl.tile_w + gl.gap);
                    let tile_y = gl.top + row as i32 * step_y - vp.scroll_y;
                    let thumb_r = Rect::new(tile_x + gl.tile_pad, tile_y + gl.tile_pad, gl.thumb_w, gl.thumb_h);
                    let mut cached_bmp: Option<Arc<Bitmap>> = None;
                    if !item.is_dir && !item.is_link && is_thumb_ext(&item.name) {
                        let key = (item.rel.clone(), thumb_max.width, thumb_max.height, dark);
                        if st.cache.contains_key(&key) {
                            st.tick = st.tick.wrapping_add(1);
                            let tick = st.tick;
                            if let Some(entry) = st.cache.get_mut(&key) {
                                entry.used = tick;
                                if let ThumbEntry::Ready(bmp) = &entry.entry {
                                    cached_bmp = Some(Arc::clone(bmp));
                                }
                            }
                        } else if wanted.len() < 64 {
                            if let Ok(path) = join_rel(&root, &item.rel) {
                                wanted.push(ThumbRequest { rel: item.rel.clone(), path, max: thumb_max, bg: box_bg, dark });
                            }
                        }
                    }
                    if !visible {
                        continue;
                    }
                    f.fill(Rect::new(tile_x, tile_y, gl.tile_w, gl.tile_h), card_bg);
                    f.fill(thumb_r, box_bg);
                    if item.is_dir {
                        let fw = vp.px(48);
                        let fh = vp.px(38);
                        folder_icon(&mut f, Rect::new(thumb_r.x + (thumb_r.w - fw) / 2, thumb_r.y + (thumb_r.h - fh) / 2 - vp.px(4), fw, fh), folder_color);
                        if !item.size.is_empty() {
                            f.text(Rect::new(thumb_r.x + vp.px(4), thumb_r.bottom() - label_lh - vp.px(2), thumb_r.w - vp.px(8), label_lh), item.size.clone(), TextStyle { align: Align::Center, ..dim });
                        }
                    } else if let Some(bmp) = cached_bmp {
                        let fitted = fit_thumb(thumb_r, bmp.width, bmp.height);
                        f.items.push(Item::Bitmap { rect: fitted, bitmap: bmp });
                    } else {
                        let iw = vp.px(30);
                        let ih = vp.px(38);
                        file_icon(&mut f, Rect::new(thumb_r.x + (thumb_r.w - iw) / 2, thumb_r.y + (thumb_r.h - ih) / 2 - vp.px(8), iw, ih), colors.dim, vp.px(2));
                        let ext = super::extension(Path::new(&item.name)).to_ascii_uppercase();
                        if !ext.is_empty() && ext.len() <= 6 {
                            f.text(Rect::new(thumb_r.x + vp.px(4), thumb_r.y + (thumb_r.h + ih) / 2 - vp.px(2), thumb_r.w - vp.px(8), label_lh), ext, TextStyle { align: Align::Center, bold: true, ..dim });
                        }
                    }
                    let (l1, l2) = wrap_tile_name(&item.name, gl.thumb_w, m, &label_style);
                    let ly = thumb_r.bottom() + vp.px(4);
                    let centered = TextStyle { align: Align::Center, ..label_style };
                    f.text(Rect::new(thumb_r.x, ly, gl.thumb_w, label_lh), l1, centered);
                    if let Some(l2) = l2 {
                        f.text(Rect::new(thumb_r.x, ly + label_lh, gl.thumb_w, label_lh), l2, centered);
                    }
                }
            }
            if !wanted.is_empty() {
                st.wanted = wanted;
                if !st.worker_running {
                    st.worker_running = true;
                    tree.thumbs.stop.store(false, Relaxed);
                    if let Some(ctx) = self.ctx.clone() {
                        let pool = Arc::clone(&tree.thumbs);
                        let wake = self.bg.wake;
                        drop(st);
                        start(self.bg, move || decode_thumbs(&pool, &ctx, wake));
                    } else {
                        st.worker_running = false;
                    }
                }
            }
        }

        if items.is_empty() {
            f.text(Rect::new(gl.pad, gl.top + vp.px(4), (vp.width - 2 * gl.pad).max(0), m.line_height(&style) + vp.px(4)), self.empty, dim);
        } else if let Some(text) = &footer {
            let fy = gl.top + content_h + vp.px(12) - vp.scroll_y;
            let row_h = m.line_height(&style) + vp.px(6);
            f.text(Rect::new(gl.pad, fy, (vp.width - 2 * gl.pad).max(0), row_h), text.clone(), dim);
            if show_all && !vp.text_only {
                let link = TextStyle { underline: true, ..style.colored(theme::palette().link) };
                let x = gl.pad + m.text_width(text, &dim) + vp.px(12);
                let w = m.text_width(SHOW_ALL, &link);
                f.text(Rect::new(x, fy, w, row_h), SHOW_ALL, link);
                self.show_all = Some(Rect::new(x - vp.px(4), fy, w + vp.px(8), row_h));
            }
        }

        // Fixed header bar drawn last so scrolled tiles clip cleanly beneath it.
        f.fill(Rect::new(0, 0, vp.width, gl.header_h), colors.bg);
        f.fill(Rect::new(gl.pad, gl.header_h - vp.px(1), (vp.width - 2 * gl.pad).max(0), vp.px(1)), rule);
        let hy = vp.px(8);
        let row_h = gl.header_h - vp.px(16);
        let toggle_rect = if !vp.text_only {
            let r = draw_grid_toggle(&mut f, vp, m, vp.width - gl.pad, hy, row_h, true);
            if let Some(tree) = &mut self.folder {
                tree.grid_toggle = Some(r);
            }
            Some(r)
        } else {
            None
        };
        let mut left_x = gl.pad;
        if let Some(tree) = &mut self.folder {
            tree.grid_back = None;
        }
        if !grid_dir.is_empty() && !vp.text_only {
            let back_st = style;
            let label = "\u{2039} Back";
            let bw = m.text_width(label, &back_st) + vp.px(16);
            let bh = (m.line_height(&back_st) + vp.px(6)).min(row_h);
            let br = Rect::new(left_x, hy + (row_h - bh) / 2, bw, bh);
            f.fill(br, mix(colors.bg, colors.text, if dark { 0.14 } else { 0.10 }));
            f.text(Rect::new(br.x + vp.px(8), br.y + (bh - m.line_height(&back_st)) / 2, bw - vp.px(16), bh), label, back_st);
            if let Some(tree) = &mut self.folder {
                tree.grid_back = Some(br);
            }
            left_x = br.right() + vp.px(10);
        }
        let header_text = if grid_dir.is_empty() {
            self.summary()
        } else {
            let n = items.len();
            format!("{} ({n} {})", fmt_rel(&grid_dir), if n == 1 { "item" } else { "items" })
        };
        let right_edge = toggle_rect.map_or(vp.width - gl.pad, |r| r.x - vp.px(8));
        f.text(Rect::new(left_x, hy + vp.px(2), (right_edge - left_x).max(0), row_h), header_text, style.colored(colors.soft));
        f
    }
}

/// A small solid triangle centred on (`cx`, `cy`), `s` from centre to tip: pointing down for
/// an open folder, right for a closed one. Drawn as one-pixel strips, so no shapes.
fn arrow(f: &mut Frame, cx: i32, cy: i32, s: i32, open: bool, color: Color) {
    if open {
        for j in 0..=s {
            let half = s - j;
            f.fill(Rect::new(cx - half, cy - s / 2 + j, 2 * half + 1, 1), color);
        }
    } else {
        for j in -s..=s {
            let w = s - j.abs() + 1;
            f.fill(Rect::new(cx - s / 2, cy + j, w, 1), color);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{natural_cmp, safe_name, ThumbEntry, ThumbState, MAX_THUMB_CACHE_BYTES};

    #[test]
    fn device_names_get_a_prefix() {
        for name in ["con", "NUL.txt", "CONIN$", "conout$.log", "COM1", "lpt9.zip", "COM¹", "LPT³.txt", "COM0"] {
            assert!(safe_name(name).starts_with('_'), "{name} -> {}", safe_name(name));
        }
        for name in ["CONSOLE", "COM10", "COMa", "LPT", "config.txt", "COM¹x"] {
            assert_eq!(safe_name(name), name);
        }
    }

    #[test]
    fn long_names_keep_their_extension() {
        let long = format!("{}.pdf", "a".repeat(300));
        let short = safe_name(&long);
        assert_eq!(short.chars().count(), 120);
        assert!(short.ends_with(".pdf"));
        let no_ext = safe_name(&"b".repeat(300));
        assert_eq!(no_ext.chars().count(), 120);
        let wide = safe_name(&format!("{}.jpg", "é".repeat(200)));
        assert!(wide.ends_with(".jpg") && wide.chars().count() <= 120);
    }

    #[test]
    fn natural_sort_orders_numbers_case_blind_without_overflow() {
        let mut names = vec!["10.jpg", "2.jpg", "0.jpg", "11.jpg", "1.jpg", "20.jpg", "3.jpg"];
        names.sort_by(|a, b| natural_cmp(a, b));
        assert_eq!(names, vec!["0.jpg", "1.jpg", "2.jpg", "3.jpg", "10.jpg", "11.jpg", "20.jpg"]);

        let mut chap = vec!["Chap 10", "chap 2", "Chap 02", "CHAP 1"];
        chap.sort_by(|a, b| natural_cmp(a, b));
        assert_eq!(chap, vec!["CHAP 1", "chap 2", "Chap 02", "Chap 10"]);

        // Arbitrarily long digit runs (> u64::MAX) never panic or overflow.
        let a = "img_99999999999999999999999999999999999999998.jpg";
        let b = "img_99999999999999999999999999999999999999999.jpg";
        assert_eq!(natural_cmp(a, b), std::cmp::Ordering::Less);
    }

    #[test]
    fn thumb_cache_evicts_lru_within_cap_and_clears_completely() {
        let mut st = ThumbState::default();
        let chunk = MAX_THUMB_CACHE_BYTES / 3;
        for i in 0..8 {
            st.insert((format!("{i}.png"), 140, 112, false), ThumbEntry::Failed, chunk);
            assert!(st.bytes <= MAX_THUMB_CACHE_BYTES, "bytes {} exceeded cap {}", st.bytes, MAX_THUMB_CACHE_BYTES);
        }
        assert!(st.cache.len() <= 3, "only recent entries fit: {}", st.cache.len());
        assert!(!st.cache.contains_key(&("0.png".to_string(), 140, 112, false)), "oldest evicted");
        assert!(st.cache.contains_key(&("7.png".to_string(), 140, 112, false)), "newest retained");
        st.clear();
        assert_eq!(st.bytes, 0);
        assert!(st.cache.is_empty());
    }
}
