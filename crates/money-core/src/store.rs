//! RDX-backed persistence: replaces the former SQLite/diesel layer.
//!
//! The dataset is a CRDT document — a positional [`Tuple`] of twelve [`Eulerian`]
//! collections (categories, expenses, top-up categories, top-ups, accounts,
//! transfers, account preferences, then the tags of expenses and their links
//! the tags of top-ups and theirs, and operation creation times). Each record is a
//! `Tuple` whose first child is its key (a hex id for domain records, a name for
//! preferences); the rest are fields. Per-record stamps give last-write-wins semantics and tombstones mark
//! deletions.
//!
//! Collections are merged positionally with zero-padding, so documents written
//! with fewer collections (legacy, pre-accounts) merge losslessly into this
//! current shape; and a record missing a trailing field reads as empty.
//! The other way round holds too: a version that knows fewer collections
//! merges a document with more and keeps the ones it does not know.
//!
//! `ledger.rdx` is a native RDX file inside a standard Tresse repository.
//! Tresse owns deltas, version history, CAS, locking and remote synchronization.
//!
//! [`Tuple`]: rdx_rs::RdxValue::Tuple
//! [`Eulerian`]: rdx_rs::RdxValue::Eulerian

use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use chrono::{DateTime, Utc};
use rdx_rs::{RdxElement, RdxValue, Stamp};
use rdx_sync::ChunkStore;
use rdx_sync_fs::FileChunkStore;

use crate::models::{CategoryState, CategoryStyle};

pub const CATEGORIES_IDX: usize = 0;
pub const EXPENSES_IDX: usize = 1;
pub const TOP_UP_CATEGORIES_IDX: usize = 2;
pub const TOP_UPS_IDX: usize = 3;
pub const ACCOUNTS_IDX: usize = 4;
pub const TRANSFERS_IDX: usize = 5;
pub const ACCOUNT_PREFERENCES_IDX: usize = 6;
/// Tags and the links that put them on records; see [`crate::tags`]. After
/// every collection an earlier version knows, which it merges and keeps
/// without reading them.
pub const EXPENSE_TAGS_IDX: usize = 7;
pub const EXPENSE_TAG_LINKS_IDX: usize = 8;
pub const TOP_UP_TAGS_IDX: usize = 9;
pub const TOP_UP_TAG_LINKS_IDX: usize = 10;
// Keep creation times outside operation tuples so older clients rewriting a
// whole operation can still merge without discarding its creation time.
const CREATED_AT_IDX: usize = 11;
const COLLECTION_COUNT: usize = 12;

/// Fixed id of the implicit default account. Existing records with no
/// `account_id` belong to it; the id is deterministic so two devices creating
/// it at the same time merge to a single record (LWW).
pub const DEFAULT_ACCOUNT_ID: [u8; 16] = [0; 16];

/// One unit of Lamport time. The low 6 bits of a stamp's `time` are the
/// revision (bit 0 = tombstone), so a full "tick" is `1 << 6`.
const TIME_STEP: u64 = 1 << 6;

/// The persistent dataset plus the local clock/source used to stamp writes.
pub struct Store {
    root: PathBuf,
    doc: RdxElement,
    source: u64,
    clock: u64,
}

/// Native document path, shared by the GUI and ordinary Tresse clients.
pub const LEDGER_FILE: &str = "ledger.rdx";

#[derive(Debug, Clone, Default)]
pub struct SyncReport {
    pub pulled: usize,
    pub pushed: usize,
}

impl Store {
    pub fn open(dir: &Path, source: u64) -> Result<Self, String> {
        money_tresse::init(dir)?;
        money_tresse::recover(dir)?;
        let doc = read_doc(&dir.join(LEDGER_FILE))?.unwrap_or_else(empty_doc);
        let clock = max_time(&doc);
        Ok(Self {
            root: dir.to_path_buf(),
            doc,
            source,
            clock,
        })
    }

    pub fn is_empty(&self) -> Result<bool, String> {
        Ok(!has_records(&self.doc))
    }

    /// Commit the native file, using Tresse's delta computation.
    pub fn seal(&mut self) -> Result<(), String> {
        money_tresse::commit(&self.root)
    }

    pub fn import_legacy_blob(&mut self, path: &Path) -> Result<usize, String> {
        let legacy = read_doc(path)?.ok_or_else(|| format!("missing {}", path.display()))?;
        let n = count_records(&legacy);
        self.merge_document(&legacy)?;
        Ok(n)
    }

    fn merge_document(&mut self, patch: &RdxElement) -> Result<(), String> {
        let mut doc = self.doc.clone();
        money_tresse::edit(&self.root, || {
            let current = read_doc(&self.root.join(LEDGER_FILE))?.unwrap_or_else(empty_doc);
            doc = rdx_rs::merge(&current, patch);
            write_doc(&self.root, &doc)
        })?;
        self.clock = self.clock.max(max_time(&doc));
        self.doc = doc;
        Ok(())
    }

    /// Next strictly-increasing stamp for a local write.
    fn next_stamp(&mut self) -> Stamp {
        let wall = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0)
            << 6;
        // Revisions include the tombstone bit. A fresh write starts at the
        // next tick with a live revision instead of inheriting a deletion.
        let time = wall.max((self.clock & !(TIME_STEP - 1)) + TIME_STEP);
        self.clock = time;
        Stamp::new(self.source, time)
    }

    /// Live (non-tombstoned) record tuples of collection `idx`.
    pub fn records(&self, idx: usize) -> Vec<&RdxElement> {
        collection(&self.doc, idx)
            .iter()
            .filter(|rec| !rec.is_tombstone())
            .collect()
    }

    pub(crate) fn created_at(&self, idx: usize, key: &str) -> Option<DateTime<Utc>> {
        let record = find_record(&self.doc, CREATED_AT_IDX, &format!("{idx}:{key}"))?;
        child_opt_str(record, 1)?.parse().ok()
    }

    /// Insert or overwrite the record keyed by `key` in collection `idx`.
    ///
    /// `fields` are the record's values *after* the key; each one (and the
    /// record itself) is stamped with a fresh local stamp, then merged into the
    /// document so a repeat key updates in place via CRDT merge.
    pub fn upsert(&mut self, idx: usize, key: &str, fields: Vec<RdxValue>) -> Result<(), String> {
        self.edit_record(idx, key, fields, false)
    }

    /// Save a validated import in one native-file edit. No records are written
    /// if preparing the import fails.
    pub(crate) fn import_records(
        &mut self,
        records: Vec<(usize, String, Vec<RdxValue>)>,
    ) -> Result<(), String> {
        if records.is_empty() {
            return Ok(());
        }
        let root = self.root.clone();
        money_tresse::edit(&root, || {
            let doc = read_doc(&root.join(LEDGER_FILE))?.unwrap_or_else(empty_doc);
            self.clock = self.clock.max(max_time(&doc));
            let mut collections: Vec<Vec<RdxElement>> = vec![Vec::new(); COLLECTION_COUNT];
            for (idx, key, fields) in records {
                let stamp = self.next_stamp();
                if let Some(creation) = new_creation_record(&doc, idx, &key, stamp) {
                    collections[CREATED_AT_IDX].push(creation);
                }
                let mut children = vec![RdxElement::with_stamp(RdxValue::Str(key), stamp)];
                children.extend(
                    fields
                        .into_iter()
                        .map(|value| RdxElement::with_stamp(value, stamp)),
                );
                let record = RdxElement::with_stamp(RdxValue::Tuple(children), stamp);
                collections[idx].push(record);
            }
            let patch = RdxElement::new(RdxValue::Tuple(
                collections
                    .into_iter()
                    .map(|mut records| {
                        // Eulerian merge requires records ordered by their key.
                        records.sort_by_cached_key(|record| child_str(record, 0));
                        RdxElement::new(RdxValue::Eulerian(records))
                    })
                    .collect(),
            ));
            let doc = rdx_rs::merge(&doc, &patch);
            write_doc(&root, &doc)?;
            self.doc = doc;
            Ok(())
        })
    }

    /// Tombstone a record; deletions remain native CRDT updates.
    pub fn delete(&mut self, idx: usize, key: &str) -> Result<(), String> {
        self.edit_record(idx, key, Vec::new(), true)
    }

    fn edit_record(
        &mut self,
        idx: usize,
        key: &str,
        fields: Vec<RdxValue>,
        deleted: bool,
    ) -> Result<(), String> {
        let root = self.root.clone();
        money_tresse::edit(&root, || {
            // Use the current disk state after Tresse has settled pending work.
            let current = read_doc(&root.join(LEDGER_FILE))?.unwrap_or_else(empty_doc);
            self.clock = self.clock.max(max_time(&current));
            let mut stamp = self.next_stamp();
            if deleted {
                stamp.time |= 1;
            }
            let mut children = vec![RdxElement::with_stamp(
                RdxValue::Str(key.to_string()),
                stamp,
            )];
            children.extend(
                fields
                    .into_iter()
                    .map(|value| RdxElement::with_stamp(value, stamp)),
            );
            let record = RdxElement::with_stamp(RdxValue::Tuple(children), stamp);
            let creation = if deleted {
                None
            } else {
                new_creation_record(&current, idx, key, stamp)
            };
            let doc = rdx_rs::merge(&current, &patch_doc(idx, record, creation));
            write_doc(&root, &doc)?;
            self.doc = doc;
            Ok(())
        })
    }

    /// Exchange through the remote specified on disk. The GUI passes no hidden
    /// transport settings to Tresse.
    pub fn sync(&mut self) -> Result<SyncReport, String> {
        let result = money_tresse::sync(&self.root);
        self.reload()?;
        let (pulled, pushed) = result?;
        Ok(SyncReport { pulled, pushed })
    }

    pub fn sync_with<R: rdx_sync::RemoteKv>(
        &mut self,
        remote: &mut R,
    ) -> Result<SyncReport, String> {
        let result = money_tresse::sync_with(&self.root, remote);
        self.reload()?;
        let (pulled, pushed) = result?;
        Ok(SyncReport { pulled, pushed })
    }

    /// Replaces the Tresse storage under this ledger with a fresh one; see
    /// [`rebuild_storage`]. The records in memory are those on disk.
    pub fn rebuild(&mut self) -> Result<usize, String> {
        let records = rebuild_storage(&self.root, self.source)?;
        self.reload()?;
        Ok(records)
    }

    fn reload(&mut self) -> Result<(), String> {
        self.doc = read_doc(&self.root.join(LEDGER_FILE))?.unwrap_or_else(empty_doc);
        self.clock = self.clock.max(max_time(&self.doc));
        Ok(())
    }
}

/// An empty document, including the optional trailing preferences collection.
fn empty_doc() -> RdxElement {
    let cols = (0..COLLECTION_COUNT)
        .map(|_| RdxElement::new(RdxValue::Eulerian(Vec::new())))
        .collect();
    RdxElement::new(RdxValue::Tuple(cols))
}

fn collection(doc: &RdxElement, idx: usize) -> &[RdxElement] {
    doc.value
        .children()
        .and_then(|cols| cols.get(idx))
        .and_then(|collection| collection.value.children())
        .unwrap_or_default()
}

fn find_record<'a>(doc: &'a RdxElement, idx: usize, key: &str) -> Option<&'a RdxElement> {
    let records = collection(doc, idx);
    let pos = records
        .binary_search_by(|record| {
            record
                .value
                .children()
                .and_then(|children| children.first())
                .and_then(RdxElement::as_str)
                .cmp(&Some(key))
        })
        .ok()?;
    records.get(pos)
}

fn new_creation_record(
    doc: &RdxElement,
    idx: usize,
    key: &str,
    stamp: Stamp,
) -> Option<RdxElement> {
    if !matches!(idx, EXPENSES_IDX | TOP_UPS_IDX | TRANSFERS_IDX)
        || find_record(doc, idx, key).is_some()
    {
        return None;
    }
    let fields = [
        RdxValue::Str(format!("{idx}:{key}")),
        RdxValue::Str(Utc::now().to_rfc3339()),
    ];
    let children = fields
        .into_iter()
        .map(|value| RdxElement::with_stamp(value, stamp))
        .collect();
    Some(RdxElement::with_stamp(RdxValue::Tuple(children), stamp))
}

/// A patch containing one record and, at creation, its metadata.
fn patch_doc(idx: usize, record: RdxElement, creation: Option<RdxElement>) -> RdxElement {
    let cols = (0..COLLECTION_COUNT)
        .map(|i| {
            let entries = if i == idx {
                vec![record.clone()]
            } else if i == CREATED_AT_IDX {
                creation.iter().cloned().collect()
            } else {
                Vec::new()
            };
            RdxElement::new(RdxValue::Eulerian(entries))
        })
        .collect();
    RdxElement::new(RdxValue::Tuple(cols))
}

/// Largest stamp time anywhere in the tree (seeds the local clock so writes stay
/// strictly increasing after loading a blob).
fn max_time(el: &RdxElement) -> u64 {
    let here = el.stamp.map(|s| s.time).unwrap_or(0);
    let children = el
        .value
        .children()
        .map(|cs| cs.iter().map(max_time).max().unwrap_or(0))
        .unwrap_or(0);
    here.max(children)
}

/// True if any collection of `doc` holds at least one record.
fn has_records(doc: &RdxElement) -> bool {
    doc.value
        .children()
        .map(|cols| {
            cols.iter()
                .any(|c| c.value.children().map(|r| !r.is_empty()).unwrap_or(false))
        })
        .unwrap_or(false)
}

/// Total number of records, excluding their creation metadata.
fn count_records(doc: &RdxElement) -> usize {
    doc.value
        .children()
        .map(|cols| {
            cols.iter()
                .enumerate()
                .filter(|(idx, _)| *idx != CREATED_AT_IDX)
                .map(|(_, c)| c.value.children().map(|r| r.len()).unwrap_or(0))
                .sum()
        })
        .unwrap_or(0)
}

/// Read and decode an RDX document from `path`, or `None` if it doesn't exist.
fn read_doc(path: &Path) -> Result<Option<RdxElement>, String> {
    if !path.exists() {
        return Ok(None);
    }
    let bytes = std::fs::read(path).map_err(|e| format!("read {}: {e}", path.display()))?;
    let (el, used) =
        rdx_rs::decode(&bytes).map_err(|e| format!("decode {}: {e:?}", path.display()))?;
    if !used.is_empty() {
        return Err(format!("trailing data in {}", path.display()));
    }
    Ok(Some(el))
}

/// Encode `doc` and write it to `path` atomically (temp file then rename), so a
/// crash mid-write can never leave a half-written staging file.
fn write_doc(root: &Path, doc: &RdxElement) -> Result<(), String> {
    // Temporary bytes belong to the Tresse layout, never to the tracked tree.
    let tmp = root.join(".tresse/ledger-write.tmp");
    let bytes = rdx_rs::encode(doc);
    let mut file = std::fs::File::create(&tmp).map_err(|e| e.to_string())?;
    std::io::Write::write_all(&mut file, &bytes).map_err(|e| e.to_string())?;
    file.sync_all().map_err(|e| e.to_string())?;
    std::fs::rename(&tmp, root.join(LEDGER_FILE)).map_err(|e| e.to_string())
}

/// Read old chunks and staging without changing them. Conversion is restartable:
/// originals remain outside the new worktree until a native baseline is committed.
pub fn migrate_legacy(old: &Path, new: &Path, source: u64) -> Result<usize, String> {
    let chunks = FileChunkStore::open(old).map_err(|e| e.to_string())?;
    let committed = chunks
        .get_completed()
        .map_err(|e| e.to_string())?
        .unwrap_or_else(empty_doc);
    let staged = read_doc(&old.join("staging.rdx"))?.unwrap_or_else(empty_doc);
    let doc = rdx_rs::merge(&committed, &staged);
    let mut store = Store::open(new, source)?;
    store.merge_document(&doc)?;
    // Migration deliberately creates one baseline before retaining the old
    // directory as a backup. Ordinary edits remain uncommitted until sync.
    store.seal()?;
    Ok(count_records(&doc))
}

/// The fresh repository is built here before it takes the ledger's place.
fn rebuild_staging(root: &Path) -> PathBuf {
    sibling(root, "rebuild")
}

/// The repository being replaced, between the two renames of a rebuild.
fn rebuild_replaced(root: &Path) -> PathBuf {
    sibling(root, "replaced")
}

fn sibling(root: &Path, suffix: &str) -> PathBuf {
    let mut name = root.file_name().unwrap_or_default().to_os_string();
    name.push(".");
    name.push(suffix);
    root.with_file_name(name)
}

/// Writes the ledger into a new, empty Tresse repository in place of the one
/// in `root`, and answers how many records it carried.
///
/// What is kept is `ledger.rdx` as it is on disk, edits not yet committed
/// included: every record with its stamps, so the ledger merges with other
/// copies as before. What goes is the whole of `.tresse/` — the objects in
/// whatever format an earlier Tresse wrote them, the version history, the
/// index, the operation journal and `remotes.toml` — and `tresse.toml`. The
/// new repository has one version, the ledger, and no remote: nothing syncs
/// until a storage is set up again. A remote's own objects are not touched.
///
/// Nothing is read through Tresse, so a repository this Tresse cannot open
/// any more is rebuilt too. The new repository is made beside the old one and
/// swapped in by two renames; [`finish_interrupted_rebuild`] settles a swap
/// that was cut short, so the ledger is never without one of them.
pub fn rebuild_storage(root: &Path, source: u64) -> Result<usize, String> {
    finish_interrupted_rebuild(root)?;
    let doc = read_doc(&root.join(LEDGER_FILE))?
        .ok_or_else(|| format!("there is no {} to rebuild from", LEDGER_FILE))?;
    let staging = rebuild_staging(root);
    let replaced = rebuild_replaced(root);
    remove_dir_if_present(&staging)?;
    {
        let mut fresh = Store::open(&staging, source)?;
        fresh.merge_document(&doc)?;
        fresh.seal()?;
    }
    std::fs::rename(root, &replaced)
        .map_err(|e| format!("could not move the old storage aside: {e}"))?;
    if let Err(error) = std::fs::rename(&staging, root) {
        std::fs::rename(&replaced, root).ok();
        return Err(format!("could not put the new storage in place: {error}"));
    }
    // The swap is done: whatever is left of the old repository is only
    // waste, and the next start removes it if this does not.
    remove_dir_if_present(&replaced).ok();
    Ok(count_records(&doc))
}

/// Settles a rebuild that stopped half-way: before the swap the old
/// repository stays, after it the new one, and the leftovers go.
pub fn finish_interrupted_rebuild(root: &Path) -> Result<(), String> {
    let replaced = rebuild_replaced(root);
    if replaced.exists() {
        if root.exists() {
            remove_dir_if_present(&replaced)?;
        } else {
            std::fs::rename(&replaced, root)
                .map_err(|e| format!("could not put the storage back: {e}"))?;
        }
    }
    remove_dir_if_present(&rebuild_staging(root))
}

fn remove_dir_if_present(dir: &Path) -> Result<(), String> {
    match std::fs::remove_dir_all(dir) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
            Err(format!("could not remove {}: {error}", dir.display()))
        }
        _ => Ok(()),
    }
}

pub fn has_legacy_data(dir: &Path) -> Result<bool, String> {
    if !dir.exists() {
        return Ok(false);
    }
    let chunks = FileChunkStore::open(dir).map_err(|e| e.to_string())?;
    Ok(!chunks.is_empty().map_err(|e| e.to_string())?
        || read_doc(&dir.join("staging.rdx"))?.is_some_and(|doc| has_records(&doc)))
}

// ---------------------------------------------------------------------------
// Field <-> RDX value helpers, shared by the per-record services.
// ---------------------------------------------------------------------------

pub fn hex_encode(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        s.push_str(&format!("{b:02x}"));
    }
    s
}

pub fn hex_decode(s: &str) -> Vec<u8> {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len() / 2);
    let mut i = 0;
    while i + 1 < bytes.len() {
        let hi = (bytes[i] as char).to_digit(16);
        let lo = (bytes[i + 1] as char).to_digit(16);
        match (hi, lo) {
            (Some(h), Some(l)) => out.push(((h << 4) | l) as u8),
            _ => break,
        }
        i += 2;
    }
    out
}

/// The string value of a record child (key or text field), or "" if not a string.
pub fn child_str(rec: &RdxElement, pos: usize) -> String {
    rec.value
        .children()
        .and_then(|c| c.get(pos))
        .and_then(|e| e.as_str())
        .unwrap_or("")
        .to_string()
}

/// The account id stored at `pos`, or [`DEFAULT_ACCOUNT_ID`] for legacy records
/// written before accounts existed (field absent → "").
pub fn child_account_id(rec: &RdxElement, pos: usize) -> Vec<u8> {
    let raw = child_str(rec, pos);
    if raw.is_empty() {
        DEFAULT_ACCOUNT_ID.to_vec()
    } else {
        hex_decode(&raw)
    }
}

/// The float value of a record child, or 0.0 if absent/wrong type.
pub fn child_f64(rec: &RdxElement, pos: usize) -> f64 {
    rec.value
        .children()
        .and_then(|c| c.get(pos))
        .and_then(|e| e.as_float())
        .unwrap_or(0.0)
}

/// An optional-string field: encode `None` as a `Term("null")`, `Some` as `Str`.
pub fn opt_str_value(v: Option<&str>) -> RdxValue {
    match v {
        Some(s) => RdxValue::Str(s.to_string()),
        None => RdxValue::Term("null".to_string()),
    }
}

/// Decode an optional-string field stored by [`opt_str_value`].
pub fn child_opt_str(rec: &RdxElement, pos: usize) -> Option<String> {
    let child = rec.value.children().and_then(|c| c.get(pos))?;
    child.as_str().map(|s| s.to_string())
}

/// The fields of a category record after its key: the name, then the colour
/// and the icon, then the state and the category it was merged into. A
/// visible, unstyled category is written as the name alone, exactly as before
/// the others existed; a field that is absent before one that is not holds
/// its place with a `null`. A tag's record is laid out the same way.
pub fn category_fields(name: &str, style: &CategoryStyle, state: &CategoryState) -> Vec<RdxValue> {
    let mut fields = vec![RdxValue::Str(name.to_string())];
    let visible = *state == CategoryState::Visible;
    if !style.is_empty() || !visible {
        fields.push(opt_str_value(style.color.as_deref()));
        fields.push(opt_str_value(style.icon.as_deref()));
    }
    if !visible {
        let (word, into) = match state {
            CategoryState::Visible => unreachable!(),
            CategoryState::Hidden => (HIDDEN, None),
            CategoryState::Merged(into) => (MERGED, Some(hex_encode(into))),
            CategoryState::Removed => (REMOVED, None),
        };
        fields.push(RdxValue::Str(word.into()));
        fields.push(opt_str_value(into.as_deref()));
    }
    fields
}

const HIDDEN: &str = "hidden";
const MERGED: &str = "merged";
const REMOVED: &str = "removed";

/// The style of a category record, whose colour is at `pos` and icon after
/// it. Fields that are absent, `null` or empty are no style.
pub fn child_category_style(rec: &RdxElement, pos: usize) -> CategoryStyle {
    let field = |pos| child_opt_str(rec, pos).filter(|value| !value.is_empty());
    CategoryStyle {
        color: field(pos),
        icon: field(pos + 1),
    }
}

/// The state of a category record, at `pos`, and the merge's target after
/// it. Absent is visible; so is a word this version does not know, which a
/// later one may write. A merge without a target is a removal.
pub fn child_category_state(rec: &RdxElement, pos: usize) -> CategoryState {
    match child_opt_str(rec, pos).as_deref() {
        Some(HIDDEN) => CategoryState::Hidden,
        Some(MERGED) => match child_opt_str(rec, pos + 1).filter(|into| !into.is_empty()) {
            Some(into) => CategoryState::Merged(hex_decode(&into)),
            None => CategoryState::Removed,
        },
        Some(REMOVED) => CategoryState::Removed,
        _ => CategoryState::Visible,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ledger;
    use crate::models::{Account, Category, Expense, TopUp, TopUpCategory, Transfer};
    use chrono::NaiveDate;

    fn temp_dir(tag: &str) -> std::path::PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!("mm_test_{tag}_{nanos}"))
    }

    fn configure_remote(dir: &Path) {
        money_tresse::config::write_remote(
            dir,
            Some(&crate::remote::RemoteConfig {
                storage_type: crate::remote::StorageType::S3,
                s3_endpoint: "https://example.com".into(),
                s3_bucket: "test".into(),
                s3_access_key_id: "test".into(),
                s3_secret_access_key: "test".into(),
                repo_id: "ledger".into(),
                encryption_key: "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=".into(),
                ..crate::remote::blank()
            }),
        )
        .unwrap();
    }

    #[test]
    fn migration_preserves_chunks_staging_stamps_and_tombstones() {
        use rdx_sync::ObjectStore;
        let old = tempfile::tempdir().unwrap();
        let new = tempfile::tempdir().unwrap();
        let baseline = patch_doc(
            CATEGORIES_IDX,
            legacy_record("aa", vec![RdxValue::Str("Old".into())], Stamp::new(11, 64)),
            None,
        );
        let tombstone = patch_doc(
            CATEGORIES_IDX,
            legacy_record("aa", vec![], Stamp::new(22, 129)),
            None,
        );
        let added = patch_doc(
            CATEGORIES_IDX,
            legacy_record(
                "bb",
                vec![RdxValue::Str("Unsynced".into())],
                Stamp::new(22, 192),
            ),
            None,
        );
        let staged = rdx_rs::merge(&tombstone, &added);
        let mut chunks = FileChunkStore::open(old.path()).unwrap();
        let id = chunks.put(&baseline).unwrap();
        let staging_bytes = rdx_rs::encode(&staged);
        std::fs::write(old.path().join("staging.rdx"), &staging_bytes).unwrap();
        let expected = rdx_rs::merge(&baseline, &staged);
        assert!(has_legacy_data(old.path()).unwrap());
        migrate_legacy(old.path(), new.path(), 7).unwrap();
        let store = Store::open(new.path(), 7).unwrap();
        assert_eq!(store.doc, expected);
        assert_eq!(Category::read_all(&store).unwrap()[0].name, "Unsynced");
        assert_eq!(
            std::fs::read(old.path().join("staging.rdx")).unwrap(),
            staging_bytes
        );
        assert_eq!(chunks.get(&id).unwrap(), baseline);
        let local = rdx_sync_fs::FileObjectStore::open(new.path().join(".tresse")).unwrap();
        let versions = local.list_objects(rdx_sync::ChunkClass::Meta).unwrap();
        migrate_legacy(old.path(), new.path(), 7).unwrap();
        assert_eq!(
            local.list_objects(rdx_sync::ChunkClass::Meta).unwrap(),
            versions
        );
    }

    #[test]
    fn a_rebuild_keeps_every_record_and_drops_history_and_remotes() {
        use rdx_sync::ObjectStore;
        let parent = tempfile::tempdir().unwrap();
        let root = parent.path().join("ledger-tresse");
        let mut store = Store::open(&root, 7).unwrap();
        Category::create(&mut store, "Food").unwrap();
        store.seal().unwrap();
        let deleted = Category::create(&mut store, "Gone").unwrap();
        store.seal().unwrap();
        store
            .delete(CATEGORIES_IDX, &hex_encode(&deleted.id))
            .unwrap();
        // Written after the last commit: only the worktree has it.
        Category::create(&mut store, "Uncommitted").unwrap();
        configure_remote(&root);
        let before = store.doc.clone();
        let meta = |root: &Path| {
            rdx_sync_fs::FileObjectStore::open(root.join(".tresse"))
                .unwrap()
                .list_objects(rdx_sync::ChunkClass::Meta)
                .unwrap()
                .len()
        };
        assert!(meta(&root) >= 2);
        std::fs::write(root.join(".tresse/leftover-from-an-old-format"), b"x").unwrap();

        let records = rebuild_storage(&root, 9).unwrap();

        assert_eq!(records, count_records(&before));
        let reopened = Store::open(&root, 7).unwrap();
        // Stamps and the tombstone are carried as they were.
        assert_eq!(reopened.doc, before);
        let names: Vec<String> = Category::read_all(&reopened)
            .unwrap()
            .into_iter()
            .map(|c| c.name)
            .collect();
        assert_eq!(names.len(), 2);
        assert!(names.contains(&"Uncommitted".to_string()));
        assert_eq!(meta(&root), 1, "one fresh version");
        assert!(!root.join(".tresse/leftover-from-an-old-format").exists());
        assert_eq!(money_tresse::config::read_remote(&root).unwrap(), None);
        assert!(!rebuild_staging(&root).exists());
        assert!(!rebuild_replaced(&root).exists());
    }

    #[test]
    fn an_interrupted_rebuild_leaves_one_whole_repository() {
        let parent = tempfile::tempdir().unwrap();
        let root = parent.path().join("ledger-tresse");
        let mut store = Store::open(&root, 7).unwrap();
        Category::create(&mut store, "Food").unwrap();
        let doc = store.doc.clone();

        // Stopped between the two renames: the old one goes back.
        std::fs::create_dir_all(rebuild_staging(&root)).unwrap();
        std::fs::rename(&root, rebuild_replaced(&root)).unwrap();
        finish_interrupted_rebuild(&root).unwrap();
        assert_eq!(Store::open(&root, 7).unwrap().doc, doc);
        assert!(!rebuild_staging(&root).exists());

        // Stopped after the swap: the replaced one is only waste.
        std::fs::create_dir_all(rebuild_replaced(&root).join(".tresse")).unwrap();
        finish_interrupted_rebuild(&root).unwrap();
        assert!(!rebuild_replaced(&root).exists());
        assert_eq!(Store::open(&root, 7).unwrap().doc, doc);
    }

    #[test]
    fn a_rebuild_without_a_ledger_file_changes_nothing() {
        let parent = tempfile::tempdir().unwrap();
        let root = parent.path().join("ledger-tresse");
        std::fs::create_dir_all(root.join(".tresse")).unwrap();
        assert!(rebuild_storage(&root, 7).is_err());
        assert!(root.join(".tresse").is_dir());
    }

    #[test]
    fn a_corrupt_legacy_staging_file_does_not_create_a_new_repository() {
        let old = tempfile::tempdir().unwrap();
        let parent = tempfile::tempdir().unwrap();
        let new = parent.path().join("new");
        std::fs::write(old.path().join("staging.rdx"), b"corrupt").unwrap();
        assert!(migrate_legacy(old.path(), &new, 7).is_err());
        assert!(!new.exists());
        assert_eq!(
            std::fs::read(old.path().join("staging.rdx")).unwrap(),
            b"corrupt"
        );
    }

    #[test]
    fn a_write_rereads_external_edits_and_advances_the_native_clock() {
        let dir = tempfile::tempdir().unwrap();
        let mut a = Store::open(dir.path(), 1).unwrap();
        let mut b = Store::open(dir.path(), 2).unwrap();
        a.upsert(CATEGORIES_IDX, "aa", vec![RdxValue::Str("First".into())])
            .unwrap();
        b.upsert(CATEGORIES_IDX, "aa", vec![RdxValue::Str("Second".into())])
            .unwrap();
        a.upsert(CATEGORIES_IDX, "aa", vec![RdxValue::Str("Third".into())])
            .unwrap();
        assert_eq!(
            Category::read_all(&Store::open(dir.path(), 3).unwrap()).unwrap()[0].name,
            "Third"
        );
    }

    #[test]
    fn a_category_style_is_optional_trailing_fields() {
        let dir = temp_dir("category_style");
        let mut store = Store::open(&dir, 7).unwrap();
        let style = |color: Option<&str>, icon: Option<&str>| CategoryStyle {
            color: color.map(str::to_string),
            icon: icon.map(str::to_string),
        };

        // A record as every earlier version wrote it: the key and the name.
        store
            .upsert(CATEGORIES_IDX, "aa", vec![RdxValue::Str("Old".into())])
            .unwrap();
        // An unstyled category is still written exactly that way.
        let plain = Category::create(&mut store, "Plain").unwrap();
        let styled =
            Category::create_styled(&mut store, "Food", &style(Some("#e8853b"), Some("zap")))
                .unwrap();
        // An icon without a colour: the colour's place is held, not skipped.
        let icon_only =
            TopUpCategory::create_styled(&mut store, "Salary", &style(None, Some("wallet")))
                .unwrap();

        let lengths: Vec<usize> = store
            .records(CATEGORIES_IDX)
            .iter()
            .map(|rec| rec.value.children().map_or(0, |children| children.len()))
            .collect();
        assert_eq!(lengths.iter().filter(|len| **len == 2).count(), 2);
        assert_eq!(lengths.iter().filter(|len| **len == 4).count(), 1);

        // Reopened, so this is what the staging file holds.
        let mut store = Store::open(&dir, 7).unwrap();
        let find = |store: &Store, id: &[u8]| {
            Category::read_all(store)
                .unwrap()
                .into_iter()
                .find(|c| c.id == id)
                .unwrap()
        };
        assert_eq!(find(&store, &[0xaa]).name, "Old");
        assert!(find(&store, &[0xaa]).style.is_empty());
        assert!(find(&store, &plain.id).style.is_empty());
        assert_eq!(
            find(&store, &styled.id).style,
            style(Some("#e8853b"), Some("zap"))
        );
        let salary = TopUpCategory::read_all(&store).unwrap();
        assert_eq!(salary[0].id, icon_only.id);
        assert_eq!(salary[0].style, style(None, Some("wallet")));

        // A client that knows only the name reads it where it always was.
        let rec = store
            .records(CATEGORIES_IDX)
            .into_iter()
            .find(|rec| child_str(rec, 0) == hex_encode(&styled.id))
            .unwrap();
        assert_eq!(child_str(rec, 1), "Food");

        // A rewrite replaces the record whole: the colour changes, the icon
        // goes, and a later rewrite without a style leaves none.
        Category::create_with_id(
            &mut store,
            &styled.id,
            "Food",
            &style(Some("#4c8df6"), None),
            &CategoryState::Visible,
        )
        .unwrap();
        assert_eq!(find(&store, &styled.id).style, style(Some("#4c8df6"), None));
        Category::create_with_id(
            &mut store,
            &styled.id,
            "Groceries",
            &CategoryStyle::default(),
            &CategoryState::Visible,
        )
        .unwrap();
        let renamed = find(&store, &styled.id);
        assert_eq!(renamed.name, "Groceries");
        assert!(renamed.style.is_empty());

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn create_read_roundtrip_and_persistence() {
        let dir = temp_dir("roundtrip");
        let mut store = Store::open(&dir, 7).unwrap();

        let cat = Category::create(&mut store, "Food").unwrap();
        let date = NaiveDate::from_ymd_opt(2026, 6, 15).unwrap();
        Expense::create(
            &mut store,
            &cat.id,
            12.5,
            Some("lunch"),
            date,
            &DEFAULT_ACCOUNT_ID,
        )
        .unwrap();
        Expense::create(&mut store, &cat.id, 3.0, None, date, &DEFAULT_ACCOUNT_ID).unwrap();

        let cats = Category::read_all(&store).unwrap();
        assert_eq!(cats.len(), 1);
        assert_eq!(cats[0].name, "Food");
        assert_eq!(cats[0].id, cat.id);

        // Reopen the data dir: staged writes were persisted and reload identically.
        let store2 = Store::open(&dir, 7).unwrap();
        let mut exps = Expense::read_all(&store2).unwrap();
        exps.sort_by(|a, b| a.amount.partial_cmp(&b.amount).unwrap());
        assert_eq!(exps.len(), 2);
        assert_eq!(exps[0].amount, 3.0);
        assert_eq!(exps[0].comment, None);
        assert_eq!(exps[1].amount, 12.5);
        assert_eq!(exps[1].comment, Some("lunch".to_string()));
        assert_eq!(exps[1].category_id, cat.id);
        assert_eq!(exps[1].date, date);

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn writes_are_persisted_native_files_without_tresse_objects() {
        use rdx_sync::{ChunkClass, ObjectStore};
        let dir = temp_dir("native");
        let mut store = Store::open(&dir, 7).unwrap();
        Category::create(&mut store, "A").unwrap();
        Category::create(&mut store, "B").unwrap();
        assert!(dir.join(LEDGER_FILE).is_file());
        assert!(!dir.join("staging.rdx").exists());
        assert!(dir.join(".tresse/meta").is_dir());
        let local = rdx_sync_fs::FileObjectStore::open(dir.join(".tresse")).unwrap();
        assert!(local.list_objects(ChunkClass::Meta).unwrap().is_empty());
        assert!(local.list_objects(ChunkClass::Content).unwrap().is_empty());
        let reopened = Store::open(&dir, 7).unwrap();
        assert_eq!(Category::read_all(&reopened).unwrap().len(), 2);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn ledger_operations_and_csv_import_do_not_grow_tresse_history_or_blobs() {
        use rdx_sync::{ChunkClass, ObjectStore};

        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(dir.path(), 7).unwrap();
        let from = Account::create(&mut store, "Карта", "RUB", 0.0).unwrap();
        let to = Account::create(&mut store, "Доллары", "USD", 0.0).unwrap();
        let expense_category = Category::create(&mut store, "Еда").unwrap();
        let income_category = TopUpCategory::create(&mut store, "Зарплата").unwrap();
        store.seal().unwrap();
        let local = rdx_sync_fs::FileObjectStore::open(dir.path().join(".tresse")).unwrap();
        let meta = local.list_objects(ChunkClass::Meta).unwrap();
        let content = local.list_objects(ChunkClass::Content).unwrap();
        let date = NaiveDate::from_ymd_opt(2026, 10, 11).unwrap();
        for _ in 0..10 {
            Expense::create(&mut store, &expense_category.id, 12.5, None, date, &from.id).unwrap();
            TopUp::create(&mut store, &income_category.id, 100.0, None, date, &from.id).unwrap();
        }
        let transfer =
            Transfer::create(&mut store, &from.id, &to.id, 900.0, 10.0, None, date).unwrap();
        Transfer::delete(&mut store, &transfer.id).unwrap();
        crate::csv::import(
            &mut store,
            concat!(
                "2026-10-11,расход,Карта,Еда,1,RUB,,,\n",
                "2026-10-11,доход,Карта,Зарплата,,,2,RUB,\n",
                "2026-10-11,перевод,Карта,Доллары,90,RUB,1,USD,\n",
            )
            .as_bytes(),
        )
        .unwrap();
        let reopened = Store::open(dir.path(), 7).unwrap();
        assert_eq!(Expense::read_all(&reopened).unwrap().len(), 11);
        assert_eq!(TopUp::read_all(&reopened).unwrap().len(), 11);
        assert_eq!(Transfer::read_all(&reopened).unwrap().len(), 1);
        assert_eq!(local.list_objects(ChunkClass::Meta).unwrap(), meta);
        assert_eq!(local.list_objects(ChunkClass::Content).unwrap(), content);
    }

    #[test]
    fn creating_a_record_after_a_deletion_does_not_inherit_the_tombstone() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(dir.path(), 7).unwrap();
        let removed = Category::create(&mut store, "Removed").unwrap();
        Category::delete(&mut store, &removed.id).unwrap();
        let created = Category::create(&mut store, "Live").unwrap();
        let reopened = Store::open(dir.path(), 7).unwrap();
        let categories = Category::read_all(&reopened).unwrap();
        assert_eq!(categories.len(), 1);
        assert_eq!(categories[0].id, created.id);
    }

    #[test]
    fn delete_tombstones_record() {
        let dir = temp_dir("delete");
        let mut store = Store::open(&dir, 1).unwrap();
        let a = Category::create(&mut store, "A").unwrap();
        let _b = Category::create(&mut store, "B").unwrap();
        assert_eq!(Category::read_all(&store).unwrap().len(), 2);

        Category::delete(&mut store, &a.id).unwrap();
        let remaining = Category::read_all(&store).unwrap();
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].name, "B");

        // The tombstone survives sealing + reopen.
        store.seal().unwrap();
        let store2 = Store::open(&dir, 1).unwrap();
        assert_eq!(Category::read_all(&store2).unwrap().len(), 1);

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn divergent_docs_merge_like_sync() {
        // Two installations (distinct sources) edit independently; merging their
        // documents yields the union — the property S3 sync depends on.
        let da = temp_dir("merge_a");
        let db = temp_dir("merge_b");
        let mut a = Store::open(&da, 0xA).unwrap();
        configure_remote(&da);
        let mut b = Store::open(&db, 0xB).unwrap();
        configure_remote(&db);

        Category::create(&mut a, "FromA").unwrap();
        Category::create(&mut b, "FromB").unwrap();

        let merged = rdx_rs::merge(&a.doc, &b.doc);
        let mut names: Vec<String> = merged.value.children().unwrap()[CATEGORIES_IDX]
            .value
            .children()
            .unwrap()
            .iter()
            .filter(|r| !r.is_tombstone())
            .map(|r| child_str(r, 1))
            .collect();
        names.sort();
        assert_eq!(names, vec!["FromA".to_string(), "FromB".to_string()]);

        std::fs::remove_dir_all(&da).ok();
        std::fs::remove_dir_all(&db).ok();
    }

    #[test]
    fn a_category_state_is_two_trailing_fields_and_absent_is_visible() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(dir.path(), 7).unwrap();
        // As every earlier version wrote it: the key and the name.
        store
            .upsert(CATEGORIES_IDX, "aa", vec![RdxValue::Str("Old".into())])
            .unwrap();
        let read = |store: &Store, id: &[u8]| {
            Category::read_all(store)
                .unwrap()
                .into_iter()
                .find(|c| c.id == id)
                .unwrap()
        };
        assert_eq!(read(&store, &[0xaa]).state, CategoryState::Visible);

        let food = Category::create(&mut store, "Food").unwrap();
        let length = |store: &Store, id: &[u8]| {
            store
                .records(CATEGORIES_IDX)
                .into_iter()
                .find(|rec| child_str(rec, 0) == hex_encode(id))
                .and_then(|rec| rec.value.children().map(|c| c.len()))
                .unwrap()
        };
        // Visible and unstyled: the name alone, as before.
        assert_eq!(length(&store, &food.id), 2);
        for state in [
            CategoryState::Hidden,
            CategoryState::Merged(vec![0xaa]),
            CategoryState::Removed,
            CategoryState::Visible,
        ] {
            Category::create_with_id(&mut store, &food.id, "Food", &food.style, &state).unwrap();
            let reopened = Store::open(dir.path(), 7).unwrap();
            let category = read(&reopened, &food.id);
            assert_eq!(category.state, state);
            assert_eq!(category.name, "Food");
            assert!(category.style.is_empty());
        }
        assert_eq!(length(&store, &food.id), 2);
        // The style and the state together.
        let style = CategoryStyle {
            color: Some("#e8853b".into()),
            icon: None,
        };
        TopUpCategory::create_with_id(
            &mut store,
            &[0xbb],
            "Salary",
            &style,
            &CategoryState::Hidden,
        )
        .unwrap();
        let salary = &TopUpCategory::read_all(&store).unwrap()[0];
        assert_eq!(
            (&salary.style, &salary.state),
            (&style, &CategoryState::Hidden)
        );
    }

    #[test]
    fn records_of_a_merged_category_are_shown_where_the_merges_lead() {
        use crate::models::Redirects;
        let (a, b, c, gone) = (vec![1], vec![2], vec![3], vec![4]);
        let redirects = Redirects::new([
            (a.clone(), CategoryState::Merged(b.clone())),
            (b.clone(), CategoryState::Merged(c.clone())),
            (c.clone(), CategoryState::Hidden),
            (gone.clone(), CategoryState::Removed),
        ]);
        assert_eq!(redirects.resolve(&a), c);
        assert!(redirects.is_live(&a));
        assert!(!redirects.is_live(&gone));
        // Unknown: itself, and not in the interface.
        assert_eq!(redirects.resolve(&[9]), vec![9]);
        assert!(!redirects.is_live(&[9]));
        // A loop, or a target that is not there, stops.
        let looped = Redirects::new([
            (a.clone(), CategoryState::Merged(b.clone())),
            (b.clone(), CategoryState::Merged(a.clone())),
            (c.clone(), CategoryState::Merged(vec![9])),
        ]);
        assert_eq!(looped.resolve(&a), b);
        assert!(!looped.is_live(&a));
        assert_eq!(looped.resolve(&c), c);
    }

    /// A record tuple `[key, fields...]` with every element stamped `stamp`.
    fn legacy_record(key: &str, fields: Vec<RdxValue>, stamp: Stamp) -> RdxElement {
        let mut children = vec![RdxElement::with_stamp(
            RdxValue::Str(key.to_string()),
            stamp,
        )];
        children.extend(fields.into_iter().map(|v| RdxElement::with_stamp(v, stamp)));
        RdxElement::with_stamp(RdxValue::Tuple(children), stamp)
    }

    /// What a version from before tags writes: seven collections, and an
    /// expense rewritten whole with its five fields.
    #[test]
    fn a_version_without_tags_keeps_them_through_its_own_edits() {
        use crate::tags::{Tag, TagKind};
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(dir.path(), 7).unwrap();
        let food = Category::create(&mut store, "Food").unwrap();
        let day = NaiveDate::from_ymd_opt(2026, 11, 7).unwrap();
        let lunch = Expense::create(&mut store, &food.id, 12.0, None, day, &[]).unwrap();
        let created_at = lunch.created_at.unwrap();
        let trip = Tag::create(&mut store, TagKind::Expense, "Trip", &Default::default()).unwrap();
        Tag::set_for_record(
            &mut store,
            TagKind::Expense,
            &lunch.id,
            std::slice::from_ref(&trip.id),
        )
        .unwrap();

        let old_edit = legacy_record(
            &hex_encode(&lunch.id),
            vec![
                RdxValue::Str(hex_encode(&food.id)),
                RdxValue::Float(15.0),
                RdxValue::Term("null".to_string()),
                RdxValue::Str("2026-11-07".to_string()),
                RdxValue::Str(hex_encode(&DEFAULT_ACCOUNT_ID)),
            ],
            Stamp::new(0x99, max_time(&store.doc) + TIME_STEP),
        );
        let old_shape = RdxElement::new(RdxValue::Tuple(
            (0..7)
                .map(|i| {
                    RdxElement::new(RdxValue::Eulerian(if i == EXPENSES_IDX {
                        vec![old_edit.clone()]
                    } else {
                        Vec::new()
                    }))
                })
                .collect(),
        ));
        // The old version's own view of the merged document: its seven
        // collections, the others carried along.
        let merged = rdx_rs::merge(&store.doc, &old_shape);
        assert_eq!(merged.value.children().unwrap().len(), COLLECTION_COUNT);
        store.merge_document(&old_shape).unwrap();

        let updated = &Expense::read_all(&store).unwrap()[0];
        assert_eq!(updated.amount, 15.0);
        assert_eq!(updated.created_at, Some(created_at));
        assert_eq!(
            Tag::links(&store, TagKind::Expense)[&lunch.id],
            vec![trip.id]
        );
    }

    #[test]
    fn legacy_four_collection_document_opens_with_default_account() {
        // A pre-accounts document: 4 collections, 4-field expense records.
        let stamp = Stamp::new(0x99, 5 * TIME_STEP);
        let cat = "11".repeat(16);
        let expense = legacy_record(
            &"22".repeat(16),
            vec![
                RdxValue::Str(cat.clone()),
                RdxValue::Float(42.0),
                RdxValue::Term("null".to_string()),
                RdxValue::Str("2024-01-02".to_string()),
            ],
            stamp,
        );
        let cols = (0..4)
            .map(|i| {
                RdxElement::new(RdxValue::Eulerian(if i == EXPENSES_IDX {
                    vec![expense.clone()]
                } else {
                    Vec::new()
                }))
            })
            .collect();
        let legacy = RdxElement::new(RdxValue::Tuple(cols));

        let dir = temp_dir("legacy");
        std::fs::create_dir_all(&dir).unwrap();
        let blob = dir.join("legacy.rdx");
        std::fs::write(&blob, rdx_rs::encode(&legacy)).unwrap();
        let mut store = Store::open(&dir.join("data"), 7).unwrap();
        assert_eq!(store.import_legacy_blob(&blob).unwrap(), 1);

        // New-shape writes merge with the old chunk, and old records read as
        // belonging to the default account.
        Account::ensure_default(&mut store, "RUB").unwrap();
        let exps = Expense::read_all(&store).unwrap();
        assert_eq!(exps.len(), 1);
        assert_eq!(exps[0].amount, 42.0);
        assert_eq!(exps[0].account_id, DEFAULT_ACCOUNT_ID.to_vec());
        assert_eq!(exps[0].created_at, None);
        Expense::update(&mut store, &exps[0].id, 45.0, None, exps[0].date).unwrap();
        assert_eq!(Account::read_all(&store).unwrap().len(), 1);

        // Survives a reopen as well.
        store.seal().unwrap();
        let reopened = Store::open(&dir.join("data"), 7).unwrap();
        assert_eq!(Expense::read_all(&reopened).unwrap()[0].created_at, None);
        assert_eq!(
            Expense::read_all(&reopened).unwrap()[0].account_id,
            DEFAULT_ACCOUNT_ID.to_vec()
        );

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn update_keeps_account_id() {
        // Note: rdx merges two versions of a record field-by-field only when
        // they carry the same stamp; a newer write replaces the whole record.
        // So a pre-accounts client that *overwrites* a record (it can only do
        // so via CSV re-import) resets it to the default account. Current
        // writers therefore always rewrite every field, account_id included.
        let dir = temp_dir("update_account");
        let mut store = Store::open(&dir, 7).unwrap();
        let account = [7u8; 16];
        let date = NaiveDate::from_ymd_opt(2026, 6, 15).unwrap();
        let e = Expense::create(&mut store, &[1u8; 16], 10.0, None, date, &account).unwrap();
        let t = TopUp::create(&mut store, &[1u8; 16], 10.0, None, date, &account).unwrap();

        Expense::update(&mut store, &e.id, 99.0, Some("edited"), date).unwrap();
        TopUp::update(&mut store, &t.id, 98.0, None, date).unwrap();

        let exps = Expense::read_all(&store).unwrap();
        assert_eq!(
            (exps[0].amount, exps[0].account_id.clone()),
            (99.0, account.to_vec())
        );
        assert_eq!(exps[0].category_id, vec![1u8; 16]);
        let tops = TopUp::read_all(&store).unwrap();
        assert_eq!(
            (tops[0].amount, tops[0].account_id.clone()),
            (98.0, account.to_vec())
        );

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn ensure_default_is_idempotent_and_merges_to_one_account() {
        let da = temp_dir("default_a");
        let db = temp_dir("default_b");
        let mut a = Store::open(&da, 0xA).unwrap();
        configure_remote(&da);
        let mut b = Store::open(&db, 0xB).unwrap();
        configure_remote(&db);

        Account::ensure_default(&mut a, "RUB").unwrap();
        Account::ensure_default(&mut a, "RUB").unwrap();
        assert_eq!(Account::read_all(&a).unwrap().len(), 1);

        // Two devices create the default account independently.
        Account::ensure_default(&mut b, "USD").unwrap();
        let merged = rdx_rs::merge(&a.doc, &b.doc);
        let live: Vec<_> = merged.value.children().unwrap()[ACCOUNTS_IDX]
            .value
            .children()
            .unwrap()
            .iter()
            .filter(|r| !r.is_tombstone())
            .collect();
        assert_eq!(live.len(), 1);
        assert_eq!(child_str(live[0], 0), hex_encode(&DEFAULT_ACCOUNT_ID));

        std::fs::remove_dir_all(&da).ok();
        std::fs::remove_dir_all(&db).ok();
    }

    #[test]
    fn setting_a_balance_moves_only_the_opening_balance() {
        let dir = temp_dir("set_balance");
        let mut store = Store::open(&dir, 1).unwrap();
        Account::create_with_id(&mut store, &DEFAULT_ACCOUNT_ID, "Основной", "RUB", 100.0).unwrap();
        let other = Account::create(&mut store, "Wallet", "RUB", 0.0).unwrap();
        let date = NaiveDate::from_ymd_opt(2026, 9, 12).unwrap();
        let food = Category::create(&mut store, "Food").unwrap();
        let salary = TopUpCategory::create(&mut store, "Salary").unwrap();
        let spent =
            Expense::create(&mut store, &food.id, 30.0, None, date, &DEFAULT_ACCOUNT_ID).unwrap();
        let earned = TopUp::create(
            &mut store,
            &salary.id,
            10.0,
            None,
            date,
            &DEFAULT_ACCOUNT_ID,
        )
        .unwrap();
        let moved = Transfer::create(
            &mut store,
            &DEFAULT_ACCOUNT_ID,
            &other.id,
            20.0,
            20.0,
            None,
            date,
        )
        .unwrap();

        let balance = |s: &Store| {
            ledger::summaries(
                &Account::read_all(s).unwrap(),
                &Expense::read_all(s).unwrap(),
                &TopUp::read_all(s).unwrap(),
                &Transfer::read_all(s).unwrap(),
            )[&DEFAULT_ACCOUNT_ID.to_vec()]
                .balance
        };
        let opening = |s: &Store| {
            Account::read_all(s)
                .unwrap()
                .into_iter()
                .find(|a| a.id == DEFAULT_ACCOUNT_ID)
                .unwrap()
                .opening_balance
        };
        // 100 + 10 - 30 - 20.
        assert_eq!(balance(&store), 60.0);

        // The amount the account holds now: the opening balance takes the
        // difference, and every record stays where it was.
        Account::set_balance(&mut store, &DEFAULT_ACCOUNT_ID, 500.0).unwrap();
        assert_eq!(balance(&store), 500.0);
        assert_eq!(opening(&store), 540.0);
        assert_eq!(Expense::read_all(&store).unwrap().len(), 1);
        assert_eq!(Expense::read_all(&store).unwrap()[0].amount, 30.0);
        assert_eq!(TopUp::read_all(&store).unwrap()[0].amount, 10.0);
        assert_eq!(Transfer::read_all(&store).unwrap()[0].amount_from, 20.0);
        assert_eq!(TopUp::read_all(&store).unwrap()[0].id, earned.id);
        assert_eq!(Transfer::read_all(&store).unwrap()[0].id, moved.id);
        assert_eq!(Expense::read_all(&store).unwrap()[0].id, spent.id);

        // A debt is a balance like any other.
        Account::set_balance(&mut store, &DEFAULT_ACCOUNT_ID, -12.5).unwrap();
        assert_eq!(balance(&store), -12.5);
        assert_eq!(opening(&store), 27.5);

        // The amount is kept to the cent, as it is shown.
        Account::set_balance(&mut store, &DEFAULT_ACCOUNT_ID, 1000.0).unwrap();
        Account::set_balance(&mut store, &DEFAULT_ACCOUNT_ID, 0.1).unwrap();
        assert_eq!(opening(&store), 40.1);
        assert!((balance(&store) - 0.1).abs() < 1e-9);

        assert!(Account::set_balance(&mut store, &DEFAULT_ACCOUNT_ID, f64::NAN).is_err());
        assert!(Account::set_balance(&mut store, &[9u8; 16], 1.0).is_err());

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn deleting_records_and_transfers() {
        let dir = temp_dir("delete_ledger");
        let mut store = Store::open(&dir, 1).unwrap();
        Account::ensure_default(&mut store, "RUB").unwrap();
        let usd = Account::create(&mut store, "Card USD", "USD", 0.0).unwrap();
        let date = NaiveDate::from_ymd_opt(2026, 9, 12).unwrap();
        let keep =
            Expense::create(&mut store, &[1u8; 16], 5.0, None, date, &DEFAULT_ACCOUNT_ID).unwrap();
        let gone =
            Expense::create(&mut store, &[1u8; 16], 7.0, None, date, &DEFAULT_ACCOUNT_ID).unwrap();
        let tr = Transfer::create(
            &mut store,
            &usd.id,
            &DEFAULT_ACCOUNT_ID,
            100.0,
            9235.0,
            None,
            date,
        )
        .unwrap();

        let balances = |s: &Store| {
            let accounts = Account::read_all(s).unwrap();
            let transfers = Transfer::read_all(s).unwrap();
            let sums = ledger::summaries(
                &accounts,
                &Expense::read_all(s).unwrap(),
                &TopUp::read_all(s).unwrap(),
                &transfers,
            );
            let rub = ledger::ledger_for(
                &accounts[0],
                &accounts,
                &Expense::read_all(s).unwrap(),
                &[],
                &transfers,
            );
            (
                sums[&DEFAULT_ACCOUNT_ID.to_vec()].balance,
                sums[&usd.id].balance,
                rub.top_ups.len(),
            )
        };
        assert_eq!(balances(&store), (9235.0 - 12.0, -100.0, 1));

        // Deleting an expense removes only that expense.
        Expense::delete(&mut store, &gone.id).unwrap();
        let left = Expense::read_all(&store).unwrap();
        assert_eq!(left.len(), 1);
        assert_eq!(left[0].id, keep.id);

        // Deleting the transfer removes both legs; balances return to where
        // they were without it.
        Transfer::delete(&mut store, &tr.id).unwrap();
        assert_eq!(balances(&store), (-5.0, 0.0, 0));

        // Tombstones survive sealing + reopen.
        store.seal().unwrap();
        let reopened = Store::open(&dir, 1).unwrap();
        assert_eq!(Expense::read_all(&reopened).unwrap().len(), 1);
        assert!(Transfer::read_all(&reopened).unwrap().is_empty());

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn an_exported_config_string_brings_the_ledger_to_another_device() {
        use crate::remote::{KeyChoice, RemoteConfig, choose_key, marks_new_repository};
        let (da, db) = (temp_dir("share_a"), temp_dir("share_b"));
        let mut remote = rdx_sync::MemRemoteKv::new();

        // A: a new repository from the server's page, its key made here.
        let server = "tresse://http?url=https://sync.example&repo_id=money&token=trs_a&new=1";
        let mut incoming = RemoteConfig::from_share_string(server).unwrap();
        assert!(matches!(
            choose_key(&incoming, marks_new_repository(server), None).unwrap(),
            KeyChoice::Generate
        ));
        incoming.encryption_key = crate::remote::generate_encryption_key().unwrap();
        incoming.validate().unwrap();
        let mut a = Store::open(&da, 0xA).unwrap();
        money_tresse::config::write_remote(&da, Some(&incoming)).unwrap();
        Account::ensure_default(&mut a, "RUB").unwrap();
        Category::create(&mut a, "Food").unwrap();
        a.sync_with(&mut remote).unwrap();

        // A exports what it has on disk; B pastes it.
        let exported = money_tresse::config::read_remote(&da)
            .unwrap()
            .unwrap()
            .to_share_string();
        let pasted = RemoteConfig::from_share_string(&exported).unwrap();
        assert!(matches!(
            choose_key(&pasted, marks_new_repository(&exported), None).unwrap(),
            KeyChoice::Carried
        ));
        pasted.validate().unwrap();
        assert_eq!(pasted, incoming);
        let mut b = Store::open(&db, 0xB).unwrap();
        money_tresse::config::write_remote(&db, Some(&pasted)).unwrap();
        b.sync_with(&mut remote).unwrap();
        assert_eq!(b.doc, a.doc);
        assert_eq!(Category::read_all(&b).unwrap()[0].name, "Food");
    }

    #[test]
    fn two_devices_converge_through_a_shared_remote() {
        let (da, db) = (temp_dir("sync_a"), temp_dir("sync_b"));
        let mut remote = rdx_sync::MemRemoteKv::new();
        let mut a = Store::open(&da, 0xA).unwrap();
        configure_remote(&da);
        let mut b = Store::open(&db, 0xB).unwrap();
        configure_remote(&db);
        Account::ensure_default(&mut a, "RUB").unwrap();
        let food = Category::create(&mut a, "Food").unwrap();
        let date = NaiveDate::from_ymd_opt(2026, 9, 12).unwrap();
        let lunch = Expense::create(
            &mut a,
            &food.id,
            12.5,
            Some("lunch"),
            date,
            &DEFAULT_ACCOUNT_ID,
        )
        .unwrap();

        // A pushes its one sealed chunk; B pulls it.
        let pushed = a.sync_with(&mut remote).unwrap();
        assert_eq!(pushed.pulled, 0);
        assert!(pushed.pushed > 0);
        let pulled = b.sync_with(&mut remote).unwrap();
        assert!(pulled.pulled > 0);

        assert_eq!(Expense::read_all(&b).unwrap().len(), 1);

        // Both edit: B deletes the lunch, A records a coffee.
        Expense::delete(&mut b, &lunch.id).unwrap();
        Expense::create(
            &mut a,
            &food.id,
            3.0,
            Some("coffee"),
            date,
            &DEFAULT_ACCOUNT_ID,
        )
        .unwrap();
        b.sync_with(&mut remote).unwrap();
        a.sync_with(&mut remote).unwrap();
        b.sync_with(&mut remote).unwrap();

        // The deletion and the new record both arrive everywhere.
        for store in [&a, &b] {
            let expenses = Expense::read_all(store).unwrap();
            assert_eq!(expenses.len(), 1);
            assert_eq!(expenses[0].comment.as_deref(), Some("coffee"));
        }
        // Syncing again with nothing new moves nothing and seals nothing.
        let idle = a.sync_with(&mut remote).unwrap();
        assert_eq!((idle.pulled, idle.pushed), (0, 0));

        // And what sync wrote is what a restart reads.
        drop(b);
        let reopened = Store::open(&db, 0xB).unwrap();
        assert_eq!(Expense::read_all(&reopened).unwrap().len(), 1);

        std::fs::remove_dir_all(&da).ok();
        std::fs::remove_dir_all(&db).ok();
    }

    #[test]
    fn a_device_joining_a_synced_ledger_keeps_its_default_account() {
        // The first device has made the default account its own: renamed,
        // in another currency, with an opening balance.
        let (da, db, dc) = (temp_dir("join_a"), temp_dir("join_b"), temp_dir("join_c"));
        let mut remote = rdx_sync::MemRemoteKv::new();
        let mut a = Store::open(&da, 0xA).unwrap();
        configure_remote(&da);
        Account::ensure_default(&mut a, "RUB").unwrap();
        Account::update(&mut a, &DEFAULT_ACCOUNT_ID, "Main card", "EUR", 250.0).unwrap();
        a.sync_with(&mut remote).unwrap();

        // A second device joins the right way: sync first, and only then
        // make sure a default account exists. It finds one, and leaves it.
        let mut b = Store::open(&db, 0xB).unwrap();
        configure_remote(&db);
        b.sync_with(&mut remote).unwrap();
        Account::ensure_default(&mut b, "RUB").unwrap();
        b.sync_with(&mut remote).unwrap();
        a.sync_with(&mut remote).unwrap();
        for store in [&a, &b] {
            let accounts = Account::read_all(store).unwrap();
            assert_eq!(accounts.len(), 1);
            assert_eq!(
                (
                    accounts[0].name.as_str(),
                    accounts[0].currency.as_str(),
                    accounts[0].opening_balance
                ),
                ("Main card", "EUR", 250.0)
            );
        }

        // Why the order matters: a device that makes the default account
        // *before* its first sync stamps it later than the synced one, and
        // last-write-wins then throws the first device's account away. (The
        // categories only move this device's clock on, the way the minutes
        // between two real devices' first runs would.)
        let mut c = Store::open(&dc, 0xC).unwrap();
        configure_remote(&dc);
        for name in ["one", "two", "three"] {
            Category::create(&mut c, name).unwrap();
        }
        Account::ensure_default(&mut c, "RUB").unwrap();
        c.sync_with(&mut remote).unwrap();
        let clobbered = Account::read_all(&c).unwrap();
        assert_eq!(clobbered.len(), 1);
        assert_eq!(clobbered[0].name, "Основной");
        assert_eq!(clobbered[0].opening_balance, 0.0);

        for dir in [&da, &db, &dc] {
            std::fs::remove_dir_all(dir).ok();
        }
    }

    #[test]
    fn transfer_create_validates_accounts_and_amounts() {
        let dir = temp_dir("transfer_validation");
        let mut store = Store::open(&dir, 1).unwrap();
        let (a, b) = ([1u8; 16], [2u8; 16]);
        let date = NaiveDate::from_ymd_opt(2026, 9, 12).unwrap();
        assert!(Transfer::create(&mut store, &a, &a, 1.0, 1.0, None, date).is_err());
        assert!(Transfer::create(&mut store, &a, &b, 0.0, 1.0, None, date).is_err());
        assert!(Transfer::create(&mut store, &a, &b, 1.0, -1.0, None, date).is_err());
        assert!(Transfer::create(&mut store, &a, &b, f64::NAN, 1.0, None, date).is_err());
        assert!(Transfer::read_all(&store).unwrap().is_empty());
        assert!(Transfer::create(&mut store, &a, &b, 1.0, 2.0, Some("ok"), date).is_ok());
        assert_eq!(Transfer::read_all(&store).unwrap().len(), 1);
        std::fs::remove_dir_all(&dir).ok();
    }
}
