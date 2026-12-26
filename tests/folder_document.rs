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
