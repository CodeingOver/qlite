//! Folder listing: contents with name, size and date, folders first, capped at 500.

mod support;

use qlite::documents::{self, folder, Document, FixedMeasure, OpenContext, Viewport};
use std::time::{Duration, SystemTime};
use support::TempDir;

/// Opens with every phase of the listing run there and then.
fn open(p: &std::path::Path) -> Box<dyn Document> {
    documents::open(p, &OpenContext { host: documents::Host::INLINE, ..OpenContext::default() })
}

fn texts(doc: &mut Box<dyn Document>, vp: Viewport) -> Vec<String> {
    doc.view(&vp, &FixedMeasure).texts().into_iter().map(str::to_string).collect()
}

#[test]
fn a_folder_lists_its_contents_folders_first_with_size_and_date() {
    let dir = TempDir::new("folder");
    std::fs::write(dir.join("apple.txt"), vec![b'x'; 2560]).unwrap();
    std::fs::write(dir.join("Zebra.csv"), b"a,b").unwrap();
    std::fs::create_dir(dir.join("zoo")).unwrap();
    std::fs::create_dir(dir.join("Archive")).unwrap();
    // 2021-03-04 12:00:00 UTC
    let when = SystemTime::UNIX_EPOCH + Duration::from_secs(1_614_859_200);
    std::fs::File::options().write(true).open(dir.join("apple.txt")).unwrap().set_modified(when).unwrap();

    let mut doc = open(dir.path());
    assert_eq!(doc.kind(), "folder");
    let t = texts(&mut doc, Viewport::new(600, 400));
    let pos = |name: &str| t.iter().position(|s| s == name).unwrap_or_else(|| panic!("{name} missing: {t:?}"));
    assert!(pos("Archive") < pos("zoo"), "{t:?}");
    assert!(pos("zoo") < pos("apple.txt"), "folders first: {t:?}");
    assert!(pos("apple.txt") < pos("Zebra.csv"), "names ignore case: {t:?}");
    assert!(t.iter().any(|s| s == "2.5 KB"), "size: {t:?}");
    assert!(t.iter().any(|s| s == "3 bytes"), "size: {t:?}");
    assert!(t.iter().any(|s| s.starts_with("2021-03-04")), "date: {t:?}");
}

#[test]
fn a_huge_folder_shows_500_entries_and_n_more() {
    let dir = TempDir::new("folder-big");
    for i in 0..1203 {
        std::fs::write(dir.join(&format!("f{i:04}.txt")), b"").unwrap();
    }
    let mut doc = open(dir.path());
    let vp = Viewport::new(600, 400);
    let frame = doc.view(&vp, &FixedMeasure);
    let visible = frame.texts().iter().filter(|s| s.ends_with(".txt")).count();
    assert!(visible > 0 && visible < 50, "only visible rows are drawn: {:?}", frame.texts());

    let end = vp.scrolled(0, i32::MAX).clamped(frame.extent);
    let t = texts(&mut doc, end);
    assert_eq!(t[t.len() - 2..], ["and 703 more", "Show all"], "{t:?}");

    let all = texts(&mut doc, Viewport::new(600, 1_000_000));
    let names: Vec<&String> = all.iter().filter(|s| s.ends_with(".txt")).collect();
    assert_eq!(names.len(), 500);
    assert!(names.windows(2).all(|w| w[0] < w[1]), "sorted by name");
}

/// A folder that never ends: if the first view read every entry, it would never return.
fn endless() -> impl Iterator<Item = folder::Entry> + Send + 'static {
    (0u64..).map(|i| folder::Entry { name: format!("f{i:07}"), is_dir: false, size: Some(i), modified: None, local: None })
}

#[test]
fn the_first_view_of_a_huge_folder_reads_only_the_first_500_entries() {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut doc = folder::from_entries(endless(), &OpenContext::default());
        let vp = Viewport::new(600, 400);
        let extent = doc.view(&vp, &FixedMeasure).extent;
        let _ = tx.send(texts(&mut doc, vp.scrolled(0, i32::MAX).clamped(extent)));
    });
    let t = rx.recv_timeout(Duration::from_secs(5)).expect("the first view must not wait for the whole folder");
    assert!(t.iter().any(|s| s == "f0000499"), "{t:?}");
    assert!(!t.iter().any(|s| s == "f0000500"), "{t:?}");
    let last = t.last().unwrap();
    assert!(last.starts_with("and ") && last.ends_with("+ more"), "still counting: {t:?}");
}

#[test]
fn a_folder_of_exactly_500_has_no_more_line() {
    let dir = TempDir::new("folder-500");
    for i in 0..500 {
        std::fs::write(dir.join(&format!("f{i:04}")), b"").unwrap();
    }
    let mut doc = open(dir.path());
    let extent = doc.view(&Viewport::new(600, 400), &FixedMeasure).extent;
    let t = texts(&mut doc, Viewport::new(600, 400).scrolled(0, i32::MAX).clamped(extent));
    assert_eq!(t.iter().filter(|s| s.as_str() == "f0499").count(), 1, "{t:?}");
    assert!(!t.iter().any(|s| s.contains("more")), "{t:?}");
}

#[test]
fn an_empty_folder_says_so() {
    let dir = TempDir::new("folder-empty");
    let t = texts(&mut open(dir.path()), Viewport::new(600, 400));
    assert_eq!(t, vec!["This folder is empty"]);
}

#[test]
fn subfolders_show_recursive_sizes_and_expand_on_click() {
    let dir = TempDir::new("folder-tree");
    std::fs::create_dir_all(dir.join("ATTVBMTT").join("sub")).unwrap();
    std::fs::write(dir.join("ATTVBMTT").join("notes.txt"), vec![b'a'; 2048]).unwrap();
    std::fs::write(dir.join("ATTVBMTT").join("sub").join("deep.bin"), vec![b'b'; 1024]).unwrap();
    std::fs::create_dir(dir.join("empty")).unwrap();

    let mut doc = open(dir.path());
    let vp = Viewport::new(600, 400);
    let t = texts(&mut doc, vp);
    assert!(t.iter().any(|s| s == "2 files in 3 folders, 3.0 KB"), "recursive summary: {t:?}");
    assert!(t.iter().any(|s| s == "3.0 KB"), "ATTVBMTT recursive size: {t:?}");
    assert!(t.iter().any(|s| s == "0 bytes"), "empty folder is genuinely 0 bytes: {t:?}");
    assert!(!t.iter().any(|s| s == "notes.txt"), "starts collapsed: {t:?}");

    // Find the y coordinate of ATTVBMTT and click it to expand.
    let frame = doc.view(&vp, &FixedMeasure);
    let row = frame
        .items
        .iter()
        .find_map(|it| match it {
            qlite::documents::Item::Text { rect, text, .. } if text == "ATTVBMTT" => Some(*rect),
            _ => None,
        })
        .expect("ATTVBMTT text rect");
    assert!(doc.click(&vp, &FixedMeasure, row.x + 4, row.y + 4).is_some());
    let expanded = texts(&mut doc, vp);
    assert!(expanded.iter().any(|s| s == "notes.txt"), "expanded child file visible: {expanded:?}");
    assert!(expanded.iter().any(|s| s == "sub"), "expanded child folder visible: {expanded:?}");
    assert!(expanded.iter().any(|s| s == "1.0 KB"), "nested subfolder size already cached: {expanded:?}");
    assert!(expanded.iter().any(|s| s == "2 files in 3 folders, 3.0 KB"), "no double counting: {expanded:?}");

    // Clicking again collapses it.
    assert!(doc.click(&vp, &FixedMeasure, row.x + 4, row.y + 4).is_some());
    let collapsed = texts(&mut doc, vp);
    assert!(!collapsed.iter().any(|s| s == "notes.txt"), "collapsed again: {collapsed:?}");
}

#[cfg(unix)]
#[test]
fn symlink_subfolders_are_skipped_without_looping() {
    let dir = TempDir::new("folder-symlink");
    std::fs::create_dir(dir.join("real")).unwrap();
    std::fs::write(dir.join("real").join("data.bin"), vec![b'z'; 512]).unwrap();
    std::os::unix::fs::symlink(dir.path(), dir.join("loop")).unwrap();
    std::os::unix::fs::symlink(dir.path(), dir.join("real").join("inner_loop")).unwrap();

    let mut doc = open(dir.path());
    let vp = Viewport::new(600, 400);
    let t = texts(&mut doc, vp);
    assert!(t.iter().any(|s| s == "512 bytes"), "real folder size counted: {t:?}");
    // On Unix DirEntry::file_type() does not follow symlinks, so `loop` appears as a link entry
    // (not a directory) while `inner_loop` is skipped entirely by walk_dir; neither recurses.
    assert!(t.iter().any(|s| s == "2 files in 1 folder, 512 bytes"), "symlink loops skipped: {t:?}");
}

/// Minimal valid 40x20 WebP image (decodable on every platform without WIC).
fn tiny_webp() -> Vec<u8> {
    let rgb: Vec<u8> = (0..40 * 20).flat_map(|_| [0u8, 128, 255]).collect();
    let mut out = Vec::new();
    image_webp::WebPEncoder::new(&mut out).encode(&rgb, 40, 20, image_webp::ColorType::Rgb8).unwrap();
    out
}

fn spot(doc: &mut Box<dyn Document>, vp: Viewport, label: &str) -> (i32, i32) {
    let f = doc.view(&vp, &FixedMeasure);
    f.items
        .iter()
        .find_map(|i| match i {
            qlite::documents::Item::Text { rect, text, .. } if text == label => Some((rect.x + 2, rect.y + rect.h / 2)),
            _ => None,
        })
        .unwrap_or_else(|| panic!("{label:?} not found in {:?}", f.texts()))
}

#[test]
fn folders_and_zips_sort_naturally() {
    use std::io::Write;
    let dir = TempDir::new("folder-natural");
    for n in [0, 1, 2, 10, 11, 20] {
        std::fs::write(dir.join(&format!("{n}.txt")), format!("file {n}")).unwrap();
    }
    let mut doc = open(dir.path());
    let t = texts(&mut doc, Viewport::new(600, 600));
    let names: Vec<&str> = t.iter().map(String::as_str).filter(|s| s.ends_with(".txt")).collect();
    assert_eq!(names, vec!["0.txt", "1.txt", "2.txt", "10.txt", "11.txt", "20.txt"]);

    // Archives use the same natural sort order.
    let zip_path = dir.join("pages.zip");
    let mut z = zip::ZipWriter::new(std::fs::File::create(&zip_path).unwrap());
    let opts = zip::write::SimpleFileOptions::default();
    for n in [10, 2, 0, 1, 20, 11] {
        z.start_file(format!("{n}.txt"), opts).unwrap();
        z.write_all(b"hi").unwrap();
    }
    z.finish().unwrap();
    let mut zdoc = open(&zip_path);
    let zt = texts(&mut zdoc, Viewport::new(600, 600));
    let znames: Vec<&str> = zt.iter().map(String::as_str).filter(|s| s.ends_with(".txt")).collect();
    assert_eq!(znames, vec!["0.txt", "1.txt", "2.txt", "10.txt", "11.txt", "20.txt"]);
}

#[test]
fn clicking_folder_files_previews_in_place_steps_siblings_and_never_deletes_originals() {
    let dir = TempDir::new("folder-click-preview");
    let f0 = dir.join("0.txt");
    let f2 = dir.join("2.webp");
    let f10 = dir.join("10.txt");
    std::fs::write(&f0, "first note content").unwrap();
    std::fs::write(&f2, tiny_webp()).unwrap();
    std::fs::write(&f10, "tenth note content").unwrap();

    let mut doc = open(dir.path());
    let vp = Viewport::new(700, 500);
    assert!(!doc.is_inside());
    assert_eq!(doc.active_path(), None);

    // Click 0.txt to preview directly from disk.
    let (x, y) = spot(&mut doc, vp, "0.txt");
    assert!(doc.click(&vp, &FixedMeasure, x, y).is_some());
    assert!(doc.is_inside());
    assert_eq!(doc.kind(), "text");
    assert!(doc.edit_offered(), "disk text file offers Edit");
    assert_eq!(doc.active_path().as_deref(), Some(f0.as_path()));
    assert_eq!(doc.active_breadcrumb().as_deref(), Some("0.txt"));
    let t = texts(&mut doc, vp);
    assert!(t.iter().any(|s| s.contains("first note content")), "{t:?}");
    assert!(t.iter().any(|s| s.contains("Back to the folder") && s.contains("(1 / 3)")), "{t:?}");

    // Step forward -> 2.webp (natural sort order!).
    assert!(doc.step_inside(1, &vp).is_some());
    assert_eq!(doc.kind(), "image");
    assert!(!doc.edit_offered(), "image file does not offer text Edit");
    assert_eq!(doc.active_path().as_deref(), Some(f2.as_path()));
    assert_eq!(doc.active_breadcrumb().as_deref(), Some("2.webp"));

    // Step forward -> 10.txt, then past end returns None.
    assert!(doc.step_inside(1, &vp).is_some());
    assert_eq!(doc.active_path().as_deref(), Some(f10.as_path()));
    assert!(doc.step_inside(1, &vp).is_none());

    // Step back -> 2.webp, then Esc/go_back returns to folder listing.
    assert!(doc.step_inside(-1, &vp).is_some());
    assert_eq!(doc.active_path().as_deref(), Some(f2.as_path()));
    assert!(doc.go_back().is_some());
    assert!(!doc.is_inside());
    assert_eq!(doc.kind(), "folder");
    assert_eq!(doc.active_path(), None);
    assert!(doc.go_back().is_none(), "at root folder, go_back returns None");

    // Re-open 0.txt and drop the document while still inside: real files MUST remain untouched.
    let (x, y) = spot(&mut doc, vp, "0.txt");
    assert!(doc.click(&vp, &FixedMeasure, x, y).is_some());
    drop(doc);
    assert!(f0.exists(), "original disk file 0.txt must never be deleted");
    assert!(f2.exists(), "original disk file 2.webp must never be deleted");
    assert!(f10.exists(), "original disk file 10.txt must never be deleted");
}

#[cfg(unix)]
#[test]
fn clicking_a_symlink_file_in_a_folder_is_refused() {
    let dir = TempDir::new("folder-symlink-file");
    let outside = TempDir::new("folder-symlink-outside");
    let secret = outside.join("secret.txt");
    std::fs::write(&secret, "top secret").unwrap();
    std::os::unix::fs::symlink(&secret, dir.join("escape.txt")).unwrap();

    let mut doc = open(dir.path());
    let vp = Viewport::new(700, 400);
    let (x, y) = spot(&mut doc, vp, "escape.txt");
    assert!(doc.click(&vp, &FixedMeasure, x, y).is_some());
    let t = texts(&mut doc, vp);
    assert!(!t.iter().any(|s| s.contains("top secret")), "must not read symlink target: {t:?}");
    assert!(t.iter().any(|s| s.contains("Symbolic links")), "should explain refusal: {t:?}");
    assert_eq!(doc.active_path(), None);
    assert!(!doc.edit_offered());
}

#[test]
fn folder_grid_mode_renders_thumbnails_drills_into_subfolders_and_pops_back() {
    let dir = TempDir::new("folder-grid");
    std::fs::create_dir(dir.join("Chap 1")).unwrap();
    std::fs::write(dir.join("cover.webp"), tiny_webp()).unwrap();
    std::fs::write(dir.join("Chap 1").join("page.txt"), "chapter one page").unwrap();

    let ctx = OpenContext { host: documents::Host::INLINE, folder_grid: false, ..OpenContext::default() };
    let mut doc = documents::open(dir.path(), &ctx);
    let vp = Viewport::new(760, 500);

    // Click the "Grid" header pill to switch to grid mode and emit a persistence change.
    let (gx, gy) = spot(&mut doc, vp, "Grid");
    assert!(doc.click(&vp, &FixedMeasure, gx, gy).is_some());
    assert_eq!(doc.take_grid_change(), Some(true));

    // First grid paint triggers the inline thumbnail worker; second paint renders the cached bitmap.
    let _ = doc.view(&vp, &FixedMeasure);
    let frame = doc.view(&vp, &FixedMeasure);
    let has_bitmap = frame.items.iter().any(|it| matches!(it, qlite::documents::Item::Bitmap { .. }));
    assert!(has_bitmap, "WebP thumbnail should render as Item::Bitmap in Grid mode");

    // Click subfolder "Chap 1" to drill down.
    let (cx, cy) = spot(&mut doc, vp, "Chap 1");
    assert!(doc.click(&vp, &FixedMeasure, cx, cy).is_some());
    assert!(doc.is_inside());
    assert_eq!(doc.active_breadcrumb().as_deref(), Some("Chap 1"));
    assert_eq!(doc.active_path().as_deref(), Some(dir.join("Chap 1").as_path()));

    // Click "page.txt" inside drilled-down subfolder.
    let (px, py) = spot(&mut doc, vp, "page.txt");
    assert!(doc.click(&vp, &FixedMeasure, px, py).is_some());
    assert_eq!(doc.kind(), "text");
    assert_eq!(doc.active_breadcrumb().as_deref(), Some("Chap 1 \u{203A} page.txt"));
    assert_eq!(doc.active_path().as_deref(), Some(dir.join("Chap 1").join("page.txt").as_path()));

    // Esc #1 -> back to Chap 1 grid; Esc #2 -> back to root grid; Esc #3 -> None (close preview).
    assert!(doc.go_back().is_some());
    assert_eq!(doc.kind(), "folder");
    assert_eq!(doc.active_breadcrumb().as_deref(), Some("Chap 1"));
    assert!(doc.go_back().is_some());
    assert_eq!(doc.active_breadcrumb(), None);
    assert!(!doc.is_inside());
    assert!(doc.go_back().is_none());

    // Toggle back to List via hotkey method.
    assert_eq!(doc.toggle_grid(), Some(false));
    assert_eq!(doc.toggle_grid(), Some(true));
}
