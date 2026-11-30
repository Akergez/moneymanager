use std::cell::RefCell;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;

use rdx_rs::{RdxElement, RdxValue, Stamp};
use tresse_lib::Platform;
use tresse_lib::host_fs::{FsFileSystem, FsPlatform};
use tresse_lib::lease::Lease;
use tresse_lib::rdx_sync::{ChunkClass, MemRemoteKv, ObjectStore, RemoteKv, SyncError};

use crate::{RemoteConfig, StorageType, config};

fn remote() -> RemoteConfig {
    RemoteConfig {
        storage_type: StorageType::S3,
        url: String::new(),
        token: String::new(),
        repo_id: "ledger".into(),
        encryption_key: "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=".into(),
        s3_endpoint: "https://s3.example.com".into(),
        s3_region: String::new(),
        s3_bucket: "test".into(),
        s3_access_key_id: "test".into(),
        s3_secret_access_key: "test".into(),
    }
}

fn setup(root: &Path) {
    crate::init(root).unwrap();
    config::write_remote(root, Some(&remote())).unwrap();
}

fn record(key: &str, source: u64, time: u64) -> RdxElement {
    RdxElement::new(RdxValue::Eulerian(vec![RdxElement::with_stamp(
        RdxValue::Tuple(vec![RdxElement::new(RdxValue::Str(key.into()))]),
        Stamp::new(source, time),
    )]))
}

fn write(root: &Path, doc: &RdxElement) {
    crate::edit(root, || {
        fs::write(root.join("ledger.rdx"), rdx_rs::encode(doc)).map_err(|error| error.to_string())
    })
    .unwrap();
}

fn read(root: &Path) -> RdxElement {
    rdx_rs::decode(&fs::read(root.join("ledger.rdx")).unwrap())
        .unwrap()
        .0
}

fn local(root: &Path) -> tresse_lib::StoreAdapter<FsFileSystem> {
    tresse_lib::native::local_store(root).unwrap()
}

fn versions(root: &Path) -> usize {
    tresse_lib::meta::load_merged_meta(&local(root))
        .unwrap()
        .versions
        .len()
}

#[test]
fn worktree_edits_do_not_create_versions_or_cas_objects() {
    let dir = tempfile::tempdir().unwrap();
    setup(dir.path());
    write(dir.path(), &record("baseline", 1, 64));
    crate::commit(dir.path()).unwrap();
    let store = local(dir.path());
    let meta = store.list_objects(ChunkClass::Meta).unwrap();
    let content = store.list_objects(ChunkClass::Content).unwrap();
    for time in [128, 192, 256] {
        write(dir.path(), &record("baseline", 1, time));
    }
    crate::recover(dir.path()).unwrap();
    assert_eq!(read(dir.path()), record("baseline", 1, 256));
    assert_eq!(store.list_objects(ChunkClass::Meta).unwrap(), meta);
    assert_eq!(store.list_objects(ChunkClass::Content).unwrap(), content);
    assert_eq!(versions(dir.path()), 1);
    crate::commit(dir.path()).unwrap();
    assert_eq!(versions(dir.path()), 2);
}

#[test]
fn an_edit_restores_pending_remote_changes_before_reading_the_worktree() {
    let a = tempfile::tempdir().unwrap();
    let b = tempfile::tempdir().unwrap();
    setup(a.path());
    setup(b.path());
    let mut transport = MemRemoteKv::new();
    write(a.path(), &record("remote", 1, 64));
    crate::sync_with(a.path(), &mut transport).unwrap();

    // Bring only the meta into b, as `sync` does; the working tree is left
    // behind until an operation that touches files settles it.
    let cell = RefCell::new(&mut transport);
    let repo = crate::repository(b.path(), crate::BorrowedConnector { remote: &cell });
    repo.sync().unwrap();
    assert!(b.path().join(tresse_lib::operation::PATH).exists());

    let versions_before = versions(b.path());
    let meta_before = local(b.path()).list_objects(ChunkClass::Meta).unwrap();

    let amended = rdx_rs::merge(&record("remote", 1, 64), &record("local", 2, 128));
    repo.edit_worktree(|| {
        // The shared edit settled the pending restore through this transport
        // before running the callback; no extra hydrate was needed.
        assert_eq!(read(b.path()), record("remote", 1, 64));
        fs::write(b.path().join("ledger.rdx"), rdx_rs::encode(&amended))
            .map_err(|error| error.to_string())
    })
    .unwrap();
    repo.restore(None).unwrap();

    assert_eq!(read(b.path()), amended);
    assert!(!b.path().join(tresse_lib::operation::PATH).exists());
    assert_eq!(versions(b.path()), versions_before);
    assert_eq!(
        local(b.path()).list_objects(ChunkClass::Meta).unwrap(),
        meta_before
    );
}

#[test]
fn sync_with_fetches_missing_base_content_before_commit() {
    let a = tempfile::tempdir().unwrap();
    let b = tempfile::tempdir().unwrap();
    setup(a.path());
    setup(b.path());
    let mut transport = MemRemoteKv::new();

    // Publish a base version and let the joining replica materialise it.
    write(a.path(), &record("base", 1, 64));
    crate::sync_with(a.path(), &mut transport).unwrap();
    crate::sync_with(b.path(), &mut transport).unwrap();

    // Keep the metadata, but remove the local content referenced by that
    // version. The next edit must still be able to build a delta from it.
    let mut store = local(b.path());
    for id in store.list_objects(ChunkClass::Content).unwrap() {
        store.delete_object(ChunkClass::Content, &id).unwrap();
    }

    let amended = rdx_rs::merge(&record("base", 1, 64), &record("local", 2, 128));
    write(b.path(), &amended);

    crate::sync_with(b.path(), &mut transport).unwrap();
    crate::sync_with(a.path(), &mut transport).unwrap();

    assert_eq!(read(a.path()), amended);
    assert_eq!(read(b.path()), amended);
}

#[test]
fn remotes_are_read_from_disk_after_another_client_changes_them() {
    let dir = tempfile::tempdir().unwrap();
    setup(dir.path());
    let mut changed = remote();
    changed.repo_id = "other".into();
    crate::repository(dir.path(), tresse_lib::native::NetworkConnector)
        .write_origin(&changed)
        .unwrap();
    assert_eq!(config::read_remote(dir.path()).unwrap(), Some(changed));
}

#[test]
fn edits_are_refused_while_another_client_holds_the_repository() {
    let dir = tempfile::tempdir().unwrap();
    setup(dir.path());
    let platform = FsPlatform::open(dir.path());
    let _lock = Lease::acquire_with_os_lock(
        platform.repo_files().clone(),
        platform.locks(),
        platform.clock(),
        platform.random(),
        "test",
        None,
    )
    .unwrap();
    let mut called = false;
    let result = crate::edit(dir.path(), || {
        called = true;
        Ok(())
    });
    assert!(result.unwrap_err().contains("another tresse operation"));
    assert!(!called);
}

#[test]
fn equal_stat_metadata_does_not_hide_a_native_rdx_edit() {
    let dir = tempfile::tempdir().unwrap();
    setup(dir.path());
    write(
        dir.path(),
        &RdxElement::with_stamp(RdxValue::Str("a".into()), Stamp::new(1, 64)),
    );
    crate::commit(dir.path()).unwrap();
    let path = dir.path().join("ledger.rdx");
    let modified = fs::metadata(&path).unwrap().modified().unwrap();
    crate::edit(dir.path(), || {
        fs::write(
            &path,
            rdx_rs::encode(&RdxElement::with_stamp(
                RdxValue::Str("b".into()),
                Stamp::new(1, 128),
            )),
        )
        .unwrap();
        fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_times(fs::FileTimes::new().set_modified(modified))
            .unwrap();
        Ok(())
    })
    .unwrap();
    crate::commit(dir.path()).unwrap();
    assert_eq!(versions(dir.path()), 2);
}

#[test]
fn an_encrypted_directory_remote_exchanges_native_documents() {
    let a = tempfile::tempdir().unwrap();
    let b = tempfile::tempdir().unwrap();
    let remote_dir = tempfile::tempdir().unwrap();
    let mut transport = DirRemote::open(remote_dir.path());
    setup(a.path());
    setup(b.path());
    write(a.path(), &record("first", 1, 64));
    crate::sync_with(a.path(), &mut transport).unwrap();
    crate::sync_with(b.path(), &mut transport).unwrap();
    assert_eq!(read(a.path()), read(b.path()));
    write(
        b.path(),
        &rdx_rs::merge(&read(b.path()), &record("second", 2, 128)),
    );
    crate::sync_with(b.path(), &mut transport).unwrap();
    crate::sync_with(a.path(), &mut transport).unwrap();
    assert_eq!(read(a.path()), read(b.path()));
}

#[test]
fn an_idle_exchange_sends_no_objects() {
    let dir = tempfile::tempdir().unwrap();
    setup(dir.path());
    write(dir.path(), &record("first", 1, 64));
    let mut transport = MemRemoteKv::new();
    crate::sync_with(dir.path(), &mut transport).unwrap();
    assert_eq!(
        crate::sync_with(dir.path(), &mut transport).unwrap(),
        (0, 0)
    );
}

#[test]
fn tracked_ignore_rules_are_respected_without_client_defaults() {
    let dir = tempfile::tempdir().unwrap();
    setup(dir.path());
    fs::write(
        dir.path().join("tresse.toml"),
        "[ignore]\npatterns = [\"private\"]\n[languages.rdx]\nstrategy = \"native\"\n",
    )
    .unwrap();
    fs::write(dir.path().join("private"), "local").unwrap();
    fs::write(dir.path().join("visible"), "tracked").unwrap();
    crate::commit(dir.path()).unwrap();
    let meta = tresse_lib::meta::load_merged_meta(&local(dir.path())).unwrap();
    assert!(!meta.tree.contains_key("private"));
    assert!(meta.tree.contains_key("visible"));
}

#[test]
#[ignore = "requires TRESSE_CLI_BIN pointing to the matching upstream Tresse CLI"]
fn upstream_cli_and_embedded_client_share_config_history_locks_and_sync() {
    let cli = std::env::var_os("TRESSE_CLI_BIN").expect("set TRESSE_CLI_BIN");
    let a = tempfile::tempdir().unwrap();
    let b = tempfile::tempdir().unwrap();
    let remote_dir = tempfile::tempdir().unwrap();
    let run = |root: &Path, args: &[&str]| {
        let output = Command::new(&cli)
            .current_dir(root)
            .args(args)
            .env("TRESSE_TEST_REMOTE_DIR", remote_dir.path())
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "CLI failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap()
    };
    setup(a.path());
    write(a.path(), &record("first", 1, 64));
    let exported = run(a.path(), &["config", "export"]);
    assert_eq!(
        RemoteConfig::from_share_string(exported.trim()).unwrap(),
        remote()
    );
    run(a.path(), &["config", "validate"]);
    let mut transport = DirRemote::open(remote_dir.path());
    crate::sync_with(a.path(), &mut transport).unwrap();
    run(b.path(), &["init"]);
    run(b.path(), &["config", "import", &exported]);
    assert_eq!(config::read_remote(b.path()).unwrap(), Some(remote()));
    run(b.path(), &["sync"]);
    // The embedded client resumes the CLI's pending restore journal.
    crate::sync_with(b.path(), &mut transport).unwrap();
    assert_eq!(read(a.path()), read(b.path()));
    let latest = {
        let store = local(b.path());
        let versions = tresse_lib::meta::load_merged_meta(&store).unwrap().versions;
        *versions.iter().max_by_key(|stamp| stamp.source).unwrap()
    };
    let label = tresse_lib::VersionLabel::from_source(latest.source).format();
    let amended = rdx_rs::merge(&read(b.path()), &record("second", 2, 128));
    fs::write(b.path().join("ledger.rdx"), rdx_rs::encode(&amended)).unwrap();
    run(b.path(), &["commit"]);
    run(b.path(), &["sync"]);
    crate::sync_with(a.path(), &mut transport).unwrap();
    assert_eq!(read(a.path()), amended);
    assert!(run(a.path(), &["log", "--changes"]).contains("ledger.rdx"));
    run(b.path(), &["restore", &label]);
    assert_eq!(read(b.path()), record("first", 1, 64));

    let platform = FsPlatform::open(a.path());
    let _lock = Lease::acquire_with_os_lock(
        platform.repo_files().clone(),
        platform.locks(),
        platform.clock(),
        platform.random(),
        "test",
        None,
    )
    .unwrap();
    let locked = Command::new(&cli)
        .current_dir(a.path())
        .arg("commit")
        .output()
        .unwrap();
    assert!(!locked.status.success());
    assert!(String::from_utf8_lossy(&locked.stderr).contains("another tresse operation"));
}

/// Удалённое хранилище в каталоге на этой же машине — только для тестов.
///
/// Тесты обмениваются настоящими объектами Tresse без сети. В конфиге такого
/// хранилища нет; транспорт передаётся в [`crate::sync_with`] напрямую.
struct DirRemote(PathBuf);

impl DirRemote {
    fn open(directory: impl Into<PathBuf>) -> Self {
        Self(directory.into())
    }

    fn file(&self, key: &str) -> Result<PathBuf, SyncError> {
        let relative = Path::new(key);
        let plain = relative
            .components()
            .all(|part| matches!(part, std::path::Component::Normal(_)));
        if key.is_empty() || !plain {
            return Err(SyncError::Other(format!("unsafe remote key: {key}")));
        }
        Ok(self.0.join(relative))
    }

    fn collect(&self, directory: &Path, prefix: &str, keys: &mut Vec<String>) -> io::Result<()> {
        let entries = match fs::read_dir(directory) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error),
        };
        for entry in entries {
            let entry = entry?;
            let name = entry.file_name().to_string_lossy().to_string();
            let key = format!("{prefix}{name}");
            if entry.file_type()?.is_dir() {
                self.collect(&entry.path(), &format!("{key}/"), keys)?;
            } else if !name.ends_with(".tmp") {
                keys.push(key);
            }
        }
        Ok(())
    }
}

impl RemoteKv for DirRemote {
    fn list(&self, prefix: &str) -> Result<Vec<String>, SyncError> {
        let mut keys = Vec::new();
        self.collect(&self.0, "", &mut keys)?;
        keys.retain(|key| key.starts_with(prefix));
        Ok(keys)
    }

    fn get(&self, key: &str) -> Result<Vec<u8>, SyncError> {
        match fs::read(self.file(key)?) {
            Ok(bytes) => Ok(bytes),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                Err(SyncError::NotFound(key.to_string()))
            }
            Err(error) => Err(error.into()),
        }
    }

    fn put(&mut self, key: &str, value: &[u8]) -> Result<(), SyncError> {
        let path = self.file(key)?;
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let tmp = path.with_extension(format!("{}.tmp", std::process::id()));
        fs::write(&tmp, value)?;
        fs::rename(tmp, path)?;
        Ok(())
    }

    fn delete(&mut self, key: &str) -> Result<(), SyncError> {
        match fs::remove_file(self.file(key)?) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error.into()),
        }
    }
}
