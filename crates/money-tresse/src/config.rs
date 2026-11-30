//! The device-local remote file `.tresse/remotes.toml`.
//!
//! The format, validation and share codec belong to Tresse. This module only
//! reads and writes the file for the app, under the same repository lease the
//! CLI takes, and never caches credentials in settings.

use std::path::Path;

use tresse_lib::Platform;
use tresse_lib::config::{LocalConfig, RemoteConfig};
use tresse_lib::host_fs::FsPlatform;
use tresse_lib::lease::Lease;
use tresse_lib::native::NetworkConnector;

use crate::repository;

/// Device-local remote configuration, relative to the repository root.
pub const REMOTES_PATH: &str = tresse_lib::config::REMOTES_PATH;

/// Read the configured origin each time; never cache credentials in app settings.
pub fn read_remote(root: &Path) -> Result<Option<RemoteConfig>, String> {
    let text = match std::fs::read_to_string(root.join(REMOTES_PATH)) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.to_string()),
    };
    LocalConfig::from_toml(&text)
        .map(|config| config.origin().cloned())
        .map_err(|error| error.to_string())
}

pub fn write_remote(root: &Path, remote: Option<&RemoteConfig>) -> Result<(), String> {
    let platform = FsPlatform::open(root);
    let _lease = Lease::acquire_with_os_lock(
        platform.repo_files().clone(),
        platform.locks(),
        platform.clock(),
        platform.random(),
        crate::APP,
        Some(std::process::id()),
    )
    .map_err(|error| error.to_string())?;

    match remote {
        Some(remote) => {
            remote.validate().map_err(|error| error.to_string())?;
            repository(root, NetworkConnector)
                .write_origin(remote)
                .map_err(|error| error.to_string())
        }
        None => match std::fs::remove_file(root.join(REMOTES_PATH)) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error.to_string()),
        },
    }
}
