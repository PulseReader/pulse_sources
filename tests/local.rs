use std::{
    fs,
    io::Write,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicU32, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use bzip2::write::BzEncoder;
use flate2::write::GzEncoder;
use liblzma::write::XzEncoder;
use lz4_flex::frame::FrameEncoder;
use pulse_core::{FileInfo, Place, ProblemKind, Reader, group_files};
use pulse_sources::{LIMIT, LocalFiles, Unpacked};

struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Self {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let path =
            std::env::temp_dir().join(format!("pulse_sources-test-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(path.join("logs")).unwrap();
        Self(path)
    }

    fn logs(&self) -> String {
        self.0.join("logs").to_str().unwrap().into()
    }

    fn write(&self, name: &str, bytes: &[u8]) {
        fs::write(self.0.join("logs").join(name), bytes).unwrap();
    }

    fn rename(&self, from: &str, to: &str) {
        fs::rename(self.0.join("logs").join(from), self.0.join("logs").join(to)).unwrap();
    }

    fn remove(&self, name: &str) {
        fs::remove_file(self.0.join("logs").join(name)).unwrap();
    }

    fn unpacked(&self) -> PathBuf {
        self.0.join("unpacked")
    }

    fn files(&self, limit: u64) -> LocalFiles {
        LocalFiles::unpacking_into(Arc::new(Unpacked::at(self.unpacked(), limit)))
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn gz(text: &str) -> Vec<u8> {
    let mut encoder = GzEncoder::new(Vec::new(), flate2::Compression::fast());
    encoder.write_all(text.as_bytes()).unwrap();
    encoder.finish().unwrap()
}

fn bz2(text: &str) -> Vec<u8> {
    let mut encoder = BzEncoder::new(Vec::new(), bzip2::Compression::fast());
    encoder.write_all(text.as_bytes()).unwrap();
    encoder.finish().unwrap()
}

fn zst(text: &str) -> Vec<u8> {
    zstd::encode_all(text.as_bytes(), 1).unwrap()
}

fn xz(text: &str) -> Vec<u8> {
    let mut encoder = XzEncoder::new(Vec::new(), 1);
    encoder.write_all(text.as_bytes()).unwrap();
    encoder.finish().unwrap()
}

fn lz4(text: &str) -> Vec<u8> {
    let mut encoder = FrameEncoder::new(Vec::new());
    encoder.write_all(text.as_bytes()).unwrap();
    encoder.finish().unwrap()
}

type Pack = fn(&str) -> Vec<u8>;

const FORMATS: [(&str, Pack); 5] = [
    ("gz", gz),
    ("bz2", bz2),
    ("xz", xz),
    ("zst", zst),
    ("lz4", lz4),
];

fn open(place: &LocalFiles, folder: &str, name: &str) -> (Box<dyn Reader>, Vec<FileInfo>) {
    let set = group_files(place.list(folder).unwrap())
        .into_iter()
        .find(|set| set.name == name)
        .unwrap();
    (place.reader(&set).unwrap(), set.files)
}

fn read(reader: &mut Box<dyn Reader>, file: &FileInfo, from: u64) -> String {
    let mut buffer = [0; 1024];
    let count = reader.read(file, from, &mut buffer).unwrap();
    String::from_utf8_lossy(&buffer[..count]).into_owned()
}

fn copies(folder: &Path) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(folder) else {
        return Vec::new();
    };
    entries
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| path.is_dir())
        .flat_map(|path| fs::read_dir(path).unwrap())
        .map(|entry| entry.unwrap().path())
        .filter(|path| !path.ends_with("lock"))
        .collect()
}

#[test]
fn a_folder_lists_its_files_only() {
    let scratch = Scratch::new();
    scratch.write("a.log", b"one\n");
    scratch.write("a.log.1", b"");
    fs::create_dir(scratch.0.join("logs/nested")).unwrap();
    let files = scratch.files(LIMIT).list(&scratch.logs()).unwrap();
    let names: Vec<_> = files.iter().map(|file| file.name.as_str()).collect();
    assert_eq!(names, ["a.log", "a.log.1"]);
    assert_eq!(files[0].size, 4);
    assert!(files[0].can_read && files[0].identity.is_some() && files[0].modified.is_some());

    let missing = scratch.files(LIMIT).list("/nowhere/at/all").unwrap_err();
    assert_eq!(missing.kind, ProblemKind::NotFound);
}

#[test]
fn a_renamed_log_is_still_read_as_itself() {
    let scratch = Scratch::new();
    scratch.write("a.log", b"old\n");
    scratch.write("b.log", b"other\n");
    let place = scratch.files(LIMIT);
    let (mut reader, files) = open(&place, &scratch.logs(), "a.log");
    scratch.rename("a.log", "a.log.1");
    scratch.write("a.log", b"new\n");

    assert_eq!(read(&mut reader, &files[0], 0), "old\n");
    let names: Vec<_> = reader.files().unwrap();
    assert_eq!(names.len(), 2);

    scratch.remove("a.log.1");
    assert_eq!(read(&mut reader, &files[0], 0), "");
}

#[test]
fn a_removed_older_copy_is_reported() {
    let scratch = Scratch::new();
    scratch.write("a.log", b"new\n");
    scratch.write("a.log.1", b"old\n");
    let place = scratch.files(LIMIT);
    let (mut reader, files) = open(&place, &scratch.logs(), "a.log");
    scratch.remove("a.log.1");
    let problem = reader.read(&files[0], 0, &mut [0; 8]).unwrap_err();
    assert_eq!(problem.kind, ProblemKind::NotFound);
}

#[test]
fn a_removed_folder_lists_as_empty() {
    let scratch = Scratch::new();
    scratch.write("a.log", b"x\n");
    let place = scratch.files(LIMIT);
    let (mut reader, _) = open(&place, &scratch.logs(), "a.log");
    fs::remove_dir_all(scratch.0.join("logs")).unwrap();
    assert!(reader.files().unwrap().is_empty());
}

#[test]
fn every_format_is_read_from_any_point() {
    for (extension, pack) in FORMATS {
        let scratch = Scratch::new();
        let mut joined = pack("first\n");
        joined.extend(pack("second\n"));
        let name = format!("a.log.1.{extension}");
        scratch.write(&name, &joined);
        scratch.write("a.log", b"live\n");
        let place = scratch.files(LIMIT);
        let (mut reader, files) = open(&place, &scratch.logs(), "a.log");
        let [packed, live] = &files[..] else {
            panic!("{files:?}");
        };

        assert_eq!(reader.unpacked_size(packed).unwrap(), Some(13), "{name}");
        assert_eq!(read(&mut reader, packed, 6), "second\n", "{name}");
        assert_eq!(read(&mut reader, packed, 0), "first\nsecond\n", "{name}");
        assert_eq!(reader.unpacked_size(live).unwrap(), None);
    }
}

#[test]
fn every_format_refuses_a_file_that_is_cut_short_or_wrong() {
    let text: String = (0..60_000).map(|n| format!("{n} line\n")).collect();
    for (extension, pack) in FORMATS {
        let whole = pack(&text);
        let name = format!("a.log.1.{extension}");
        let cuts = [
            3,
            12,
            whole.len() / 2,
            whole.len() - 4,
            whole.len() - 1,
            whole.len(),
        ];
        for cut in cuts {
            let scratch = Scratch::new();
            let mut bytes = whole[..cut].to_vec();
            if cut == whole.len() {
                bytes = b"this is not compressed at all".to_vec();
            }
            scratch.write(&name, &bytes);
            scratch.write("a.log", b"");
            let place = scratch.files(LIMIT);
            let (mut reader, files) = open(&place, &scratch.logs(), "a.log");
            let problem = reader.unpacked_size(&files[0]);
            let problem = problem.expect_err(&format!("{name} cut at {cut}"));
            assert_eq!(problem.kind, ProblemKind::Unreadable);
            assert!(copies(&scratch.unpacked()).is_empty());
        }
    }
}

#[test]
fn a_copy_is_made_once_and_made_again_if_it_goes_missing() {
    let scratch = Scratch::new();
    scratch.write("a.log.1.gz", &gz("kept\n"));
    scratch.write("a.log", b"");
    let place = scratch.files(LIMIT);
    for _ in 0..2 {
        let (mut reader, files) = open(&place, &scratch.logs(), "a.log");
        assert_eq!(read(&mut reader, &files[0], 0), "kept\n");
    }
    let made = copies(&scratch.unpacked());
    assert_eq!(made.len(), 1);

    fs::remove_file(&made[0]).unwrap();
    let (mut reader, files) = open(&place, &scratch.logs(), "a.log");
    assert_eq!(read(&mut reader, &files[0], 0), "kept\n");
}

#[test]
fn copies_are_private_and_removed_on_quit() {
    let scratch = Scratch::new();
    scratch.write("a.log.1.gz", &gz("secret\n"));
    scratch.write("a.log", b"");
    let place = scratch.files(LIMIT);
    let (mut reader, files) = open(&place, &scratch.logs(), "a.log");
    read(&mut reader, &files[0], 0);
    let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
    let copy = copies(&scratch.unpacked()).remove(0);
    assert_eq!(mode(&copy), 0o600);
    assert_eq!(mode(copy.parent().unwrap()), 0o700);
    assert_eq!(mode(&scratch.unpacked()), 0o700);

    drop((reader, place));
    assert!(!copy.exists() && !copy.parent().unwrap().exists());
}

#[test]
fn leftovers_are_removed_at_start_but_not_copies_in_use() {
    let scratch = Scratch::new();
    scratch.write("a.log.1.gz", &gz("mine\n"));
    scratch.write("a.log", b"");
    let place = scratch.files(LIMIT);
    let (mut reader, files) = open(&place, &scratch.logs(), "a.log");
    read(&mut reader, &files[0], 0);
    let crashed = scratch.unpacked().join("999999-0");
    fs::create_dir(&crashed).unwrap();
    fs::write(crashed.join("1"), "left behind").unwrap();
    fs::write(crashed.join("lock"), "").unwrap();

    let _other = scratch.files(LIMIT);
    assert!(!crashed.exists());
    assert_eq!(copies(&scratch.unpacked()).len(), 1);
}

#[test]
fn the_oldest_copy_makes_room_and_one_too_big_is_refused() {
    let scratch = Scratch::new();
    scratch.write("a.log.1.gz", &gz(&"a".repeat(600)));
    scratch.write("a.log.2.gz", &gz(&"b".repeat(600)));
    scratch.write("a.log.3.gz", &gz(&"c".repeat(1001)));
    scratch.write("a.log", b"");
    let place = scratch.files(1000);
    let (mut reader, files) = open(&place, &scratch.logs(), "a.log");
    let [huge, second, first, _] = &files[..] else {
        panic!("{files:?}");
    };

    assert_eq!(reader.unpacked_size(first).unwrap(), Some(600));
    assert_eq!(reader.unpacked_size(second).unwrap(), Some(600));
    assert_eq!(copies(&scratch.unpacked()).len(), 1);
    let problem = reader.unpacked_size(huge).unwrap_err();
    assert!(problem.what.contains("too big"), "{problem:?}");
    assert!(copies(&scratch.unpacked()).len() <= 1);
    assert!(read(&mut reader, first, 0).starts_with('a'));
}

fn waited(reader: &mut Box<dyn Reader>, longest: Duration) -> Duration {
    let started = Instant::now();
    reader.wait(longest);
    started.elapsed()
}

#[test]
fn waiting_ends_as_soon_as_the_live_file_is_written() {
    let scratch = Scratch::new();
    scratch.write("app.log", b"one\n");
    let place = LocalFiles::new();
    let (mut reader, _) = open(&place, &scratch.logs(), "app.log");
    let long = Duration::from_secs(10);
    let soon = Duration::from_secs(2);
    let append = |name: &str, after: u64| {
        let path = scratch.0.join("logs").join(name);
        thread::spawn(move || {
            thread::sleep(Duration::from_millis(after));
            let mut file = fs::OpenOptions::new().append(true).open(path).unwrap();
            file.write_all(b"more\n").unwrap();
        })
    };
    reader.wait(long);
    assert!(waited(&mut reader, Duration::from_millis(400)) >= Duration::from_millis(390));

    let writer = append("app.log", 200);
    let took = waited(&mut reader, long);
    assert!(
        took >= Duration::from_millis(150) && took < soon,
        "{took:?}"
    );
    writer.join().unwrap();

    scratch.rename("app.log", "app.log.1");
    assert!(waited(&mut reader, long) < soon);
    scratch.write("app.log", b"new\n");
    reader.wait(long);
    reader.wait(Duration::from_millis(200));
    let writer = append("app.log", 200);
    assert!(waited(&mut reader, long) < soon);
    writer.join().unwrap();
}

#[test]
fn reading_does_not_end_a_wait() {
    let scratch = Scratch::new();
    scratch.write("app.log", b"one\n");
    let place = LocalFiles::new();
    let (mut reader, files) = open(&place, &scratch.logs(), "app.log");
    reader.wait(Duration::from_secs(10));
    reader.wait(Duration::from_millis(100));
    assert_eq!(read(&mut reader, &files[0], 0), "one\n");
    reader.files().unwrap();
    assert!(waited(&mut reader, Duration::from_millis(400)) >= Duration::from_millis(390));
}
