//! Money Manager's face on Tresse.
//!
//! Every configuration, commit, restore, lease and sync algorithm lives in
//! `tresse-lib`/`tresse-repo`. This crate only names the application, keeps the
//! device-local remote file, and adapts a caller-owned transport for offline
//! tests. Nothing here re-implements Tresse.

pub mod config;

use std::cell::RefCell;
use std::path::Path;

use tresse_lib::native::{self, NetworkConnector};
use tresse_lib::rdx_sync::{RemoteKv, SyncError};
use tresse_lib::{FileIndex, Platform, RemoteConnector, RepositoryError, index_store};

pub use rdx_sync_s3::connect_url;
pub use tresse_lib::config::{
    KeyChoice, RemoteConfig, StorageType, choose_key, marks_new_repository,
};

/// The application name written into the repository lease record.
const APP: &str = "money-manager";

fn repository<C: RemoteConnector>(root: &Path, connector: C) -> native::NativeRepository<C> {
    native::repository(root, connector, APP, Some(std::process::id()))
}

/// Force the next commit to read every file instead of trusting the index.
///
/// Money writes its native RDX file through [`edit`], and two writes can share
/// a size and an mtime millisecond. The shared index is an optimisation that
/// assumes mtime and size mean "unchanged"; Money has never made that
/// assumption, and a hidden record would be lost. Emptying the index under the
/// lease keeps the shared commit while re-reading the worktree.
fn invalidate_index<C: RemoteConnector>(repo: &native::NativeRepository<C>) -> Result<(), String> {
    repo.edit_worktree(|| {
        index_store::save(repo.platform().repo_files(), &FileIndex::new())
            .map_err(|error| error.to_string())
    })
    .map_err(|error| error.to_string())
}

pub fn init(root: &Path) -> Result<(), String> {
    std::fs::create_dir_all(root).map_err(|error| error.to_string())?;
    repository(root, NetworkConnector)
        .init()
        .map(|_| ())
        .map_err(|error| error.to_string())
}

/// Settle interrupted work while holding the same lease used by the CLI.
pub fn recover(root: &Path) -> Result<(), String> {
    repository(root, NetworkConnector)
        .restore(None)
        .map(|_| ())
        .map_err(|error| error.to_string())
}

/// Edit the worktree under the repository lease, settling interrupted
/// operations first. This does not commit or create CAS objects; sync or an
/// explicit commit versions the accumulated edits.
pub fn edit(root: &Path, write: impl FnOnce() -> Result<(), String>) -> Result<(), String> {
    repository(root, NetworkConnector)
        .edit_worktree(write)
        .map_err(|error| error.to_string())
}

pub fn commit(root: &Path) -> Result<(), String> {
    let repo = repository(root, NetworkConnector);
    invalidate_index(&repo)?;
    repo.commit().map(|_| ()).map_err(|error| error.to_string())
}

/// Commit local edits, exchange Tresse objects, then apply incoming versions.
/// All remote parameters are re-read from `.tresse/remotes.toml`.
pub fn sync(root: &Path) -> Result<(usize, usize), String> {
    let repo = repository(root, NetworkConnector);
    invalidate_index(&repo)?;
    let report = repo.perform_sync().map_err(|error| error.to_string())?;
    Ok((report.sync.fetched.len(), report.sync.pushed))
}

/// Transport injection for offline tests; the key still comes from the file.
pub fn sync_with(root: &Path, remote: &mut impl RemoteKv) -> Result<(usize, usize), String> {
    let cell = RefCell::new(remote);
    let repo = repository(root, BorrowedConnector { remote: &cell });
    invalidate_index(&repo)?;
    let report = repo.perform_sync().map_err(|error| error.to_string())?;
    Ok((report.sync.fetched.len(), report.sync.pushed))
}

/// A connector that hands the repository a caller-owned transport.
struct BorrowedConnector<'a, 'b, R> {
    remote: &'a RefCell<&'b mut R>,
}

struct BorrowedRemote<'a, 'b, R> {
    remote: &'a RefCell<&'b mut R>,
}

impl<R: RemoteKv> RemoteKv for BorrowedRemote<'_, '_, R> {
    fn list(&self, prefix: &str) -> Result<Vec<String>, SyncError> {
        (*self.remote.borrow()).list(prefix)
    }

    fn get(&self, key: &str) -> Result<Vec<u8>, SyncError> {
        (*self.remote.borrow()).get(key)
    }

    fn put(&mut self, key: &str, value: &[u8]) -> Result<(), SyncError> {
        (*self.remote.borrow_mut()).put(key, value)
    }

    fn delete(&mut self, key: &str) -> Result<(), SyncError> {
        (*self.remote.borrow_mut()).delete(key)
    }
}

impl<'a, 'b, R: RemoteKv> RemoteConnector for BorrowedConnector<'a, 'b, R> {
    type Remote = BorrowedRemote<'a, 'b, R>;

    fn connect(&self, _config: &RemoteConfig) -> Result<Self::Remote, RepositoryError> {
        Ok(BorrowedRemote {
            remote: self.remote,
        })
    }
}

#[cfg(test)]
mod tests;
