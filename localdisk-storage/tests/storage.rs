use std::{
    fs::{File, create_dir_all, read_dir, set_permissions, write},
    io::{self, ErrorKind},
    path::{MAIN_SEPARATOR, Path, PathBuf},
    sync::Mutex,
};

use hardy_bpa::{
    Bytes, async_trait,
    storage::BundleStorage,
    stream::{SendError, Sender},
};
use hardy_localdisk_storage::LocalDiskStorage;
use tempfile::{TempDir, tempdir};

struct VecSink<T>(Mutex<Vec<T>>);

impl<T> VecSink<T> {
    fn new() -> Self {
        Self(Mutex::new(Vec::new()))
    }

    fn into_inner(self) -> Vec<T> {
        self.0.into_inner().unwrap()
    }
}

#[async_trait]
impl<T: Send + Sync + 'static> Sender<T> for VecSink<T> {
    async fn send(&self, item: T) -> Result<(), SendError<T>> {
        self.0.lock().unwrap().push(item);
        Ok(())
    }
}

fn new_store(fsync: bool) -> (TempDir, LocalDiskStorage) {
    let dir = tempdir().unwrap();
    let store = LocalDiskStorage::new(Some(dir.path().to_path_buf()), Some(fsync), false);
    (dir, store)
}

// A directory that cannot be read fails the test, so an assertion about an
// absent file cannot pass vacuously.
fn walkdir(dir: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    for entry in read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            files.extend(walkdir(&path));
        } else {
            files.push(path);
        }
    }
    files.sort();
    files
}

// LD-01.
#[tokio::test]
async fn files_are_created_under_the_store_dir() {
    let (dir, store) = new_store(false);

    let name = store.save(Bytes::from_static(b"hello")).await.unwrap();
    let full_path = dir.path().join(&*name);
    assert!(
        full_path.exists(),
        "bundle file should exist under configured store_dir"
    );
}

// LD-02.
#[tokio::test]
async fn recovery_removes_temporaries_placeholders_and_empty_dirs() {
    let (dir, store) = new_store(false);

    let valid_name = store.save(Bytes::from_static(b"valid")).await.unwrap();

    // An interrupted save's temporary file and zero-byte placeholder, and
    // an empty subdirectory.
    let tmp_dir = dir.path().join("aa").join("bb");
    create_dir_all(&tmp_dir).unwrap();
    let tmp_path = tmp_dir.join("deadbeef.tmp");
    write(&tmp_path, b"partial").unwrap();
    let placeholder_path = tmp_dir.join("00000000");
    File::create(&placeholder_path).unwrap();
    let empty_dir = dir.path().join("cc").join("dd");
    create_dir_all(&empty_dir).unwrap();

    let sink = VecSink::new();
    store.recover(&sink).await.unwrap();
    let entries = sink.into_inner();

    assert_eq!(entries.len(), 1, "should recover exactly 1 valid bundle");
    assert_eq!(&*entries[0].0, &*valid_name);
    assert!(!tmp_path.exists(), ".tmp file should be removed");
    assert!(
        !placeholder_path.exists(),
        "zero-byte placeholder should be removed"
    );
    assert!(!empty_dir.exists(), "empty directory should be removed");
}

// LD-03.
#[tokio::test]
async fn names_are_two_hex_directories_and_a_file() {
    let (_dir, store) = new_store(false);

    let mut names = Vec::new();
    for _ in 0..5 {
        names.push(store.save(Bytes::from_static(b"data")).await.unwrap());
    }

    for name in &names {
        let parts: Vec<&str> = name.split(MAIN_SEPARATOR).collect();
        assert_eq!(
            parts.len(),
            3,
            "storage name '{name}' should have 3 path components (xx/yy/file)"
        );
        assert_eq!(
            parts[0].len(),
            2,
            "first dir component should be 2 hex chars"
        );
        assert_eq!(
            parts[1].len(),
            2,
            "second dir component should be 2 hex chars"
        );
        for component in &parts[..2] {
            u8::from_str_radix(component, 16)
                .unwrap_or_else(|e| panic!("dir component '{component}' is not hex: {e}"));
        }
    }
}

// LD-04.
#[tokio::test]
async fn an_fsynced_save_leaves_only_the_bundle_file() {
    let (dir, store) = new_store(true);

    let name = store.save(Bytes::from_static(b"atomic")).await.unwrap();

    assert_eq!(walkdir(dir.path()), [dir.path().join(&*name)]);

    let data = store.load(&name).await.unwrap().unwrap();
    assert_eq!(&*data, b"atomic");
}

// LD-05.
#[tokio::test]
async fn a_save_to_a_read_only_dir_reports_permission_denied() {
    let (dir, store) = new_store(false);

    let writable = dir.path().metadata().unwrap().permissions();
    let mut read_only = writable.clone();
    read_only.set_readonly(true);
    set_permissions(dir.path(), read_only).unwrap();

    let result = store.save(Bytes::from_static(b"fail")).await;

    // Restored so that the temporary directory can be removed.
    set_permissions(dir.path(), writable).unwrap();

    let error = result.expect_err("save to a read-only directory fails");
    assert_eq!(
        error.downcast_ref::<io::Error>().map(io::Error::kind),
        Some(ErrorKind::PermissionDenied)
    );
}
