//! Tresse remote configuration; persisted only in `.tresse/remotes.toml`.
pub use money_tresse::{
    KeyChoice, RemoteConfig, StorageType, choose_key, connect_url, marks_new_repository,
};
pub const DEFAULT_CURRENCY: &str = "RUB";

/// An all-empty remote: the form's starting value, and fields tests do not
/// care about.
pub fn blank() -> RemoteConfig {
    RemoteConfig {
        storage_type: StorageType::default(),
        url: String::new(),
        token: String::new(),
        repo_id: String::new(),
        encryption_key: String::new(),
        s3_endpoint: String::new(),
        s3_region: String::new(),
        s3_bucket: String::new(),
        s3_access_key_id: String::new(),
        s3_secret_access_key: String::new(),
    }
}

/// A fresh base64 encryption key, as `encryption_key` wants it.
pub fn generate_encryption_key() -> Result<String, String> {
    let key = rdx_sync::crypto::generate_key().map_err(|error| error.to_string())?;
    Ok(rdx_sync::crypto::encode_key_b64(&key))
}

/// A fresh native RDX writer source. It is embedded in document stamps, not
/// kept as a Tresse setting.
///
/// Masked into the low 60 bits: the RDX stamp model reserves the upper 4 bits
/// of `source`. `| 1` keeps it nonzero. The terminal version generated its
/// source the same way, so the two are interchangeable.
pub fn generate_source() -> u64 {
    let bytes = uuid::Uuid::new_v4().into_bytes();
    let mut low = [0u8; 8];
    low.copy_from_slice(&bytes[..8]);
    (u64::from_le_bytes(low) & 0x0FFF_FFFF_FFFF_FFFF) | 1
}
