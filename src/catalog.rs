//! High-performance SQLite (WAL + FTS5 trigram) + append-only blob packfile catalog (`thumbcraft.tcdb`).
//!
//! Architecture:
//! - `<db_path>` (default `thumbcraft.tcdb`): SQLite 3 database in WAL mode with covering composite
//!   indexes on `(id_path, name_lower)`, `(file_length, md5)`, bidirectional `WITHOUT ROWID`
//!   keyword/gallery join tables, compact 120-byte binary visual signatures, and an FTS5 `trigram`
//!   full-text index (`search_fts`) across filenames, filetypes, keywords, annotations, and folders.
//! - `<db_path>.pack`: Append-only compressed thumbnail blob packfile (`TCPACK01` header + WEBP/JXL/JPG/PNG
//!   blobs). Exposes a lock-free `PackHandle` (`Arc<RwLock<PackReader>>`) so UI scroll threads decode
//!   visible thumbnails directly from disk in parallel without contending on the SQLite connection.
//! - Seamlessly migrates existing v1 (`TCDB0001` JSON+Zlib) databases and legacy JSON+`thumb_cache/`
//!   directories on first open without losing thumbnails, keywords, ratings, annotations, or galleries.

use crate::decoder;
use crate::similarity::{self, VisualSignature};
use crate::sqlite_ffi::{SqliteConn, StepResult};
use flate2::read::ZlibDecoder;
use rayon::prelude::*;
use serde::Deserialize;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs::{File, OpenOptions};
use std::io::{BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};

const TCDB_V1_MAGIC: &[u8; 8] = b"TCDB0001";
const TCDB_V1_HEADER_LEN: u64 = 16;
const SQLITE_MAGIC: &[u8; 16] = b"SQLite format 3\0";

const PACK_MAGIC: &[u8; 8] = b"TCPACK01";
const PACK_HEADER_LEN: u64 = 8;

/// Lightweight reference to a compressed thumbnail blob inside `<db_path>.pack`.
/// Allows lazy on-scroll decoding without keeping thousands of blobs resident in RAM.
#[derive(Debug, Clone)]
pub struct BlobLoc {
    pub offset: u64,
    pub len: u32,
    pub fmt: String,
    pub pack_epoch: u64,
}

/// Shared reader for `<db_path>.pack`.
/// Readers take `.read()` (fully parallel across all scroll/decode threads via `read_exact_at`);
/// compaction takes `.write()` briefly to atomically swap the compacted file and bump `epoch`.
pub struct PackReader {
    file: File,
    epoch: u64,
}

#[derive(Clone)]
pub struct PackHandle {
    inner: Arc<RwLock<PackReader>>,
}

impl PackHandle {
    fn new(file: File, epoch: u64) -> Self {
        Self {
            inner: Arc::new(RwLock::new(PackReader { file, epoch })),
        }
    }

    pub fn current_epoch(&self) -> u64 {
        self.inner.read().map(|g| g.epoch).unwrap_or(0)
    }

    pub fn read_blob(&self, loc: &BlobLoc) -> Option<Vec<u8>> {
        if loc.offset < PACK_HEADER_LEN || loc.len == 0 {
            return None;
        }
        let guard = self.inner.read().ok()?;
        if guard.epoch != loc.pack_epoch {
            return None;
        }
        let mut buf = vec![0u8; loc.len as usize];
        read_exact_at(&guard.file, &mut buf, loc.offset).ok()?;
        Some(buf)
    }

    fn read_raw_at(&self, offset: u64, len: u32) -> Option<Vec<u8>> {
        if offset < PACK_HEADER_LEN || len == 0 {
            return None;
        }
        let guard = self.inner.read().ok()?;
        let mut buf = vec![0u8; len as usize];
        read_exact_at(&guard.file, &mut buf, offset).ok()?;
        Some(buf)
    }
}

#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct CatalogRecord {
    pub id_thumb: i64,
    pub full_path: PathBuf,
    pub file_name: String,
    pub filetype: String,
    pub file_mtime_secs: i64,
    pub file_time_iso: String,
    pub file_length: u64,
    pub width: u32,
    pub height: u32,
    pub color_depth: u16,
    pub page_count: u32,
    pub rating: u8,
    pub annotation: String,
    pub keywords: Vec<String>,
    pub metadata: BTreeMap<String, String>,
    pub thumb_blob: Option<Vec<u8>>,
    pub thumb_fmt: String,
    pub blob_loc: Option<BlobLoc>,
    pub md5: String,
    pub visual_sig: Option<VisualSignature>,
}

/// Metadata-only cached entry returned by `get_folder_cached_meta` (zero blob disk reads).
#[derive(Debug, Clone)]
pub struct CachedFolderEntry {
    pub filetype: String,
    pub file_mtime_secs: i64,
    pub file_time_iso: String,
    pub file_length: u64,
    pub width: u32,
    pub height: u32,
    pub color_depth: u16,
    pub page_count: u32,
    pub rating: u8,
    pub annotation: String,
    pub keywords: Vec<String>,
    pub metadata: BTreeMap<String, String>,
    pub md5: String,
    pub blob_loc: Option<BlobLoc>,
}

/// Input item for batched transactional thumbnail upserts.
pub struct UpsertThumbInput<'a> {
    pub full_path: &'a Path,
    pub filetype: &'a str,
    pub file_mtime_secs: i64,
    pub file_time_iso: &'a str,
    pub file_length: u64,
    pub width: u32,
    pub height: u32,
    pub color_depth: u16,
    pub page_count: u32,
    pub extracted_keywords: &'a [String],
    pub metadata: &'a BTreeMap<String, String>,
    pub thumb_blob: Option<(&'a [u8], &'a str)>,
    pub md5: &'a str,
    pub visual_sig: Option<&'a VisualSignature>,
}

/// Returned directly from `upsert_thumbnails_tx` so callers never re-read freshly written blobs.
#[derive(Debug, Clone)]
pub struct UpsertThumbResult {
    pub id_thumb: i64,
    pub rating: u8,
    pub annotation: String,
    pub keywords: Vec<String>,
    pub blob_loc: Option<BlobLoc>,
}

#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct DuplicateGroup {
    pub group_index: usize,
    pub md5: String,
    pub file_size: u64,
    pub paths: Vec<PathBuf>,
}

#[derive(Debug, Clone)]
pub struct SimilarMatch {
    pub path: PathBuf,
    pub similarity: f32,
}

#[allow(dead_code)]
#[derive(Debug, Clone, Default)]
pub struct CatalogStats {
    pub total_thumbnails: usize,
    pub total_keywords: usize,
    pub total_folders: usize,
    pub total_galleries: usize,
    pub db_size_bytes: u64,
}

#[derive(Debug, Clone, Default)]
pub struct CompactReport {
    pub bytes_before: u64,
    pub bytes_after: u64,
    pub removed_thumbs: usize,
    pub removed_keywords: usize,
    pub removed_paths: usize,
}

// ---------------------------------------------------------------------------
// Legacy v1 (`TCDB0001` JSON+Zlib) structs — kept exclusively for seamless auto-migration
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Deserialize)]
struct LegacyStoredThumb {
    #[allow(dead_code)]
    id_thumb: i64,
    id_path: i64,
    name: String,
    filetype: String,
    file_time_iso: String,
    #[serde(default)]
    thumbnail_time_iso: String,
    filelength: u64,
    width: u32,
    height: u32,
    colordepth: u16,
    #[serde(default = "default_one_u32")]
    page_count: u32,
    #[serde(default)]
    rating: u8,
    #[serde(default)]
    annotation: String,
    #[serde(default)]
    metadata: BTreeMap<String, String>,
    #[serde(default)]
    md5: String,
    #[serde(default)]
    visual_sig: Option<VisualSignature>,
    #[serde(default)]
    blob_offset: u64,
    #[serde(default)]
    blob_len: u32,
    #[serde(default)]
    blob_fmt: String,
}

fn default_one_u32() -> u32 {
    1
}

#[derive(Debug, Clone, Default, Deserialize)]
struct LegacyStoredDb {
    #[serde(default)]
    paths: BTreeMap<i64, String>,
    #[serde(default)]
    thumbnails: BTreeMap<i64, LegacyStoredThumb>,
    #[serde(default)]
    keywords: BTreeMap<i64, String>,
    #[serde(default)]
    thumb_keywords: BTreeSet<(i64, i64)>,
    #[serde(default)]
    galleries: BTreeMap<i64, String>,
    #[serde(default)]
    thumb_galleries: BTreeMap<i64, Vec<i64>>,
    #[serde(default)]
    user_settings: BTreeMap<String, String>,
    #[serde(default)]
    scanned_folders: BTreeSet<String>,
}

// ---------------------------------------------------------------------------
// CatalogDb (SQLite WAL + FTS5 + Append-Only Packfile)
// ---------------------------------------------------------------------------

pub struct CatalogDb {
    db_path: PathBuf,
    pack_path: PathBuf,
    conn: SqliteConn,
    pack_writer: File,
    pack_cursor: u64,
    pack_handle: PackHandle,
    /// Tracks whether migration from v1 `.tcdb` or legacy JSON+`thumb_cache` occurred
    pub migrated_legacy_count: usize,
}

pub fn pack_path_for(db_path: &Path) -> PathBuf {
    let mut os = db_path.as_os_str().to_os_string();
    os.push(".pack");
    PathBuf::from(os)
}

fn suffix_path(base: &Path, suffix: &str) -> PathBuf {
    let mut os = base.as_os_str().to_os_string();
    os.push(suffix);
    PathBuf::from(os)
}

impl CatalogDb {
    pub fn open(db_path: &Path) -> Result<Self, String> {
        if let Some(parent) = db_path.parent() {
            if !parent.as_os_str().is_empty() {
                let _ = std::fs::create_dir_all(parent);
            }
        }

        let pack_path = pack_path_for(db_path);
        let mut migrated_v1_backup: Option<PathBuf> = None;

        // Detect legacy v1 (`TCDB0001`) single-file JSON+Zlib database and move aside for migration
        if db_path.is_file() {
            let mut hdr = [0u8; 16];
            let read_len = File::open(db_path)
                .and_then(|mut f| f.read(&mut hdr))
                .unwrap_or(0);
            if read_len >= 8 && &hdr[0..8] == TCDB_V1_MAGIC {
                let bak = suffix_path(db_path, ".v1.bak");
                let _ = std::fs::remove_file(&bak);
                std::fs::rename(db_path, &bak)
                    .map_err(|e| format!("Failed preparing v1 migration backup: {e}"))?;
                migrated_v1_backup = Some(bak);
            } else if read_len >= 16 && &hdr[0..16] != SQLITE_MAGIC {
                // Corrupt or unknown non-SQLite file: archive and start cleanly
                let bak = suffix_path(db_path, ".corrupt.bak");
                let _ = std::fs::rename(db_path, &bak);
            }
        }

        let conn = SqliteConn::open(db_path)?;
        configure_pragmas(&conn)?;
        init_schema(&conn)?;

        let (pack_writer, pack_cursor, pack_reader_file) = open_or_init_pack(&pack_path)?;
        let pack_handle = PackHandle::new(pack_reader_file, 1);

        let mut db = Self {
            db_path: db_path.to_path_buf(),
            pack_path,
            conn,
            pack_writer,
            pack_cursor,
            pack_handle,
            migrated_legacy_count: 0,
        };

        // 1. Migrate from v1 (`TCDB0001`) if present
        if let Some(bak_path) = migrated_v1_backup {
            match db.migrate_v1_tcdb(&bak_path) {
                Ok(cnt) => {
                    db.migrated_legacy_count = cnt;
                    let _ = std::fs::remove_file(&bak_path);
                }
                Err(e) => {
                    return Err(format!(
                        "Failed migrating v1 catalog (backup preserved at {}): {e}",
                        bak_path.display()
                    ));
                }
            }
        } else if db.total_thumbnail_count() == 0 {
            // 2. One-time migration from very old `thumbcraft_catalog.json` + `thumb_cache/`
            if let Some(parent) = db_path.parent() {
                let legacy_json = parent.join("thumbcraft_catalog.json");
                let legacy_cache = parent.join("thumb_cache");
                if legacy_json.is_file() {
                    if let Ok(cnt) = db.migrate_legacy_json(&legacy_json, &legacy_cache) {
                        db.migrated_legacy_count = cnt;
                        let _ = std::fs::remove_dir_all(&legacy_cache);
                        let _ = std::fs::remove_file(&legacy_json);
                    }
                }
            }
        }

        Ok(db)
    }

    pub fn pack_handle(&self) -> PackHandle {
        self.pack_handle.clone()
    }

    pub fn path(&self) -> &Path {
        &self.db_path
    }

    pub fn db_file_size(&self) -> u64 {
        let main_sz = std::fs::metadata(&self.db_path).map(|m| m.len()).unwrap_or(0);
        let wal_sz = std::fs::metadata(suffix_path(&self.db_path, "-wal"))
            .map(|m| m.len())
            .unwrap_or(0);
        let pack_sz = std::fs::metadata(&self.pack_path)
            .map(|m| m.len())
            .unwrap_or(0);
        main_sz + wal_sz + pack_sz
    }

    /// Checkpoints WAL and copies both `<db_path>` and `<db_path>.pack` to a new destination.
    pub fn copy_database_files(&mut self, dest_db_path: &Path) -> Result<(), String> {
        let _ = self.pack_writer.flush();
        let _ = self.conn.exec("PRAGMA wal_checkpoint(TRUNCATE);");
        if self.db_path.is_file() {
            std::fs::copy(&self.db_path, dest_db_path)
                .map_err(|e| format!("Failed to copy database to {}: {e}", dest_db_path.display()))?;
        }
        let dest_pack = pack_path_for(dest_db_path);
        if self.pack_path.is_file() {
            std::fs::copy(&self.pack_path, &dest_pack).map_err(|e| {
                format!(
                    "Failed to copy thumbnail packfile to {}: {e}",
                    dest_pack.display()
                )
            })?;
        }
        Ok(())
    }

    fn total_thumbnail_count(&self) -> usize {
        self.conn
            .prepare("SELECT COUNT(*) FROM thumbnails")
            .and_then(|mut s| {
                if s.step()? == StepResult::Row {
                    Ok(s.col_i64(0).max(0) as usize)
                } else {
                    Ok(0)
                }
            })
            .unwrap_or(0)
    }

    fn append_blob(&mut self, bytes: &[u8]) -> Result<(u64, u32), String> {
        let offset = self.pack_cursor;
        self.pack_writer
            .seek(SeekFrom::Start(offset))
            .map_err(|e| format!("Pack seek failed: {e}"))?;
        self.pack_writer
            .write_all(bytes)
            .map_err(|e| format!("Pack write failed: {e}"))?;
        let len = bytes.len() as u32;
        self.pack_cursor = offset + len as u64;
        Ok((offset, len))
    }

    fn read_blob_raw(&self, offset: u64, len: u32) -> Option<Vec<u8>> {
        self.pack_handle.read_raw_at(offset, len)
    }

    pub fn flush(&mut self) -> Result<(), String> {
        self.pack_writer
            .flush()
            .map_err(|e| format!("Pack flush failed: {e}"))?;
        let _ = self.conn.exec("PRAGMA wal_checkpoint(PASSIVE);");

        // Auto-compact packfile only when dead/superseded thumbnail blob space exceeds 50% and pack > 8 MB
        let pack_size = std::fs::metadata(&self.pack_path)
            .map(|m| m.len())
            .unwrap_or(0);
        if pack_size > 8 * 1024 * 1024 {
            let live_blobs: u64 = self
                .conn
                .prepare("SELECT COALESCE(SUM(blob_len), 0) FROM thumbnails")
                .and_then(|mut s| {
                    if s.step()? == StepResult::Row {
                        Ok(s.col_i64(0).max(0) as u64)
                    } else {
                        Ok(0)
                    }
                })
                .unwrap_or(pack_size);
            if pack_size > live_blobs.saturating_mul(2) + 4 * 1024 * 1024 {
                let _ = self.compact_internal(false);
            }
        }
        Ok(())
    }

    /// Prunes dangling/unused thumbnails, keywords, and folders, then rewrites the packfile cleanly
    /// with only live compressed blobs and runs `VACUUM` on SQLite.
    #[allow(dead_code)]
    pub fn compact(&mut self) -> Result<(u64, u64), String> {
        let rep = self.compact_with_report()?;
        Ok((rep.bytes_before, rep.bytes_after))
    }

    /// Full compaction with detailed counts of pruned dangling thumbnails, unused keywords, and paths.
    pub fn compact_with_report(&mut self) -> Result<CompactReport, String> {
        self.compact_internal(true)
    }

    fn prune_dangling_records(&self, check_disk_orphans: bool) -> Result<(usize, usize, usize), String> {
        let mut dead_thumb_ids: Vec<i64> = Vec::new();
        if check_disk_orphans {
            let mut stmt = self.conn.prepare(
                "SELECT t.id_thumb, p.dir_path, t.name \
                 FROM thumbnails t LEFT JOIN paths p ON p.id_path = t.id_path",
            )?;
            let mut mounted_cache: HashMap<PathBuf, bool> = HashMap::new();
            while stmt.step()? == StepResult::Row {
                let tid = stmt.col_i64(0);
                if stmt.col_is_null(1) {
                    dead_thumb_ids.push(tid);
                    continue;
                }
                let dir = stmt.col_str(1);
                let name = stmt.col_str(2);
                let dir_path = Path::new(&dir);
                let root_mounted = dir_path
                    .ancestors()
                    .last()
                    .map(|root| {
                        *mounted_cache
                            .entry(root.to_path_buf())
                            .or_insert_with(|| root.exists())
                    })
                    .unwrap_or(true);
                if root_mounted && !dir_path.join(&name).is_file() {
                    dead_thumb_ids.push(tid);
                }
            }
        }

        self.conn.transaction(|conn| {
            let removed_thumbs = dead_thumb_ids.len();
            if !dead_thumb_ids.is_empty() {
                let mut del_thumb = conn.prepare("DELETE FROM thumbnails WHERE id_thumb = ?1")?;
                let mut del_fts = conn.prepare("DELETE FROM search_fts WHERE rowid = ?1")?;
                for &tid in &dead_thumb_ids {
                    del_thumb.reset();
                    del_thumb.bind_i64(1, tid)?;
                    del_thumb.execute()?;

                    del_fts.reset();
                    del_fts.bind_i64(1, tid)?;
                    del_fts.execute()?;
                }
            }

            // Clean any dangling join rows (defensive; foreign keys cascade automatically)
            conn.exec(
                "DELETE FROM thumb_keywords \
                 WHERE id_thumb NOT IN (SELECT id_thumb FROM thumbnails) \
                    OR id_keyword NOT IN (SELECT id_keyword FROM keywords);",
            )?;
            conn.exec(
                "DELETE FROM thumb_galleries \
                 WHERE id_thumb NOT IN (SELECT id_thumb FROM thumbnails);",
            )?;

            // Remove ONLY keywords that have zero live thumbnails linked to them
            conn.exec(
                "DELETE FROM keywords \
                 WHERE NOT EXISTS (SELECT 1 FROM thumb_keywords tk WHERE tk.id_keyword = keywords.id_keyword);",
            )?;
            let removed_keywords = conn.changes();

            // Remove ONLY folder paths that have zero live thumbnails linked to them
            conn.exec(
                "DELETE FROM paths \
                 WHERE NOT EXISTS (SELECT 1 FROM thumbnails t WHERE t.id_path = paths.id_path);",
            )?;
            let removed_paths = conn.changes();

            Ok((removed_thumbs, removed_keywords, removed_paths))
        })
    }

    fn compact_internal(&mut self, check_disk_orphans: bool) -> Result<CompactReport, String> {
        let _ = self.pack_writer.flush();
        let before = self.db_file_size();
        let (removed_thumbs, removed_keywords, removed_paths) =
            self.prune_dangling_records(check_disk_orphans)?;

        // Collect all live blob descriptors
        let mut live_blobs: Vec<(i64, u64, u32)> = Vec::new();
        {
            let mut stmt = self
                .conn
                .prepare("SELECT id_thumb, blob_offset, blob_len FROM thumbnails ORDER BY blob_offset ASC")?;
            while stmt.step()? == StepResult::Row {
                let tid = stmt.col_i64(0);
                let off = stmt.col_i64(1).max(0) as u64;
                let len = stmt.col_i64(2).max(0) as u32;
                live_blobs.push((tid, off, len));
            }
        }

        // Stream live blobs into temporary packfile via 256 KB buffered writer
        let tmp_pack = suffix_path(&self.pack_path, ".tmp");
        let out_file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(&tmp_pack)
            .map_err(|e| format!("Compact pack create failed: {e}"))?;
        let mut writer = BufWriter::with_capacity(256 * 1024, out_file);
        writer.write_all(PACK_MAGIC).map_err(|e| e.to_string())?;

        let mut cursor = PACK_HEADER_LEN;
        let mut updated_locs: Vec<(i64, u64, u32)> = Vec::with_capacity(live_blobs.len());
        for (tid, old_off, old_len) in live_blobs {
            if let Some(blob) = self.read_blob_raw(old_off, old_len) {
                writer.write_all(&blob).map_err(|e| e.to_string())?;
                let len = blob.len() as u32;
                updated_locs.push((tid, cursor, len));
                cursor += len as u64;
            } else {
                updated_locs.push((tid, 0, 0));
            }
        }
        writer.flush().map_err(|e| e.to_string())?;
        drop(writer);

        // Atomically swap packfile under reader write-lock so Windows permits O(1) rename
        {
            let mut guard = self
                .pack_handle
                .inner
                .write()
                .map_err(|_| "Pack reader lock poisoned".to_string())?;
            let ph_w = open_null_placeholder(&self.pack_path)?;
            let ph_r = open_null_placeholder(&self.pack_path)?;
            let old_w = std::mem::replace(&mut self.pack_writer, ph_w);
            let old_r = std::mem::replace(&mut guard.file, ph_r);
            drop(old_w);
            drop(old_r);

            if std::fs::rename(&tmp_pack, &self.pack_path).is_err() {
                let _ = std::fs::remove_file(&self.pack_path);
                if std::fs::rename(&tmp_pack, &self.pack_path).is_err() {
                    std::fs::copy(&tmp_pack, &self.pack_path)
                        .map_err(|e| format!("Compact pack replace failed: {e}"))?;
                    let _ = std::fs::remove_file(&tmp_pack);
                }
            }

            let new_w = OpenOptions::new()
                .read(true)
                .write(true)
                .open(&self.pack_path)
                .map_err(|e| format!("Reopen compacted pack writer failed: {e}"))?;
            let new_r = OpenOptions::new()
                .read(true)
                .open(&self.pack_path)
                .map_err(|e| format!("Reopen compacted pack reader failed: {e}"))?;
            self.pack_writer = new_w;
            self.pack_cursor = cursor;
            guard.file = new_r;
            guard.epoch = guard.epoch.wrapping_add(1);
        }
        let _ = std::fs::remove_file(suffix_path(&self.pack_path, ".lock"));

        // Update all blob offsets in SQLite inside one fast transaction
        self.conn.transaction(|conn| {
            let mut upd = conn.prepare(
                "UPDATE thumbnails SET blob_offset = ?1, blob_len = ?2 WHERE id_thumb = ?3",
            )?;
            for (tid, off, len) in &updated_locs {
                upd.reset();
                upd.bind_i64(1, *off as i64)?;
                upd.bind_i64(2, *len as i64)?;
                upd.bind_i64(3, *tid)?;
                upd.execute()?;
            }
            Ok(())
        })?;

        // Optimize FTS5 segments, reclaim SQLite pages, and truncate WAL
        let _ = self
            .conn
            .exec("INSERT INTO search_fts(search_fts) VALUES('optimize');");
        let _ = self.conn.exec("VACUUM;");
        let _ = self.conn.exec("PRAGMA wal_checkpoint(TRUNCATE);");

        let after = self.db_file_size();
        Ok(CompactReport {
            bytes_before: before,
            bytes_after: after,
            removed_thumbs,
            removed_keywords,
            removed_paths,
        })
    }

    fn split_path(full_path: &Path) -> (String, String) {
        let dir = full_path
            .parent()
            .map(|p| p.to_string_lossy().to_string())
            .unwrap_or_default();
        let name = full_path
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default();
        (dir, name)
    }

    fn find_path_id(conn: &SqliteConn, dir: &str) -> Result<Option<i64>, String> {
        let key = dir.trim_end_matches(['\\', '/']).to_ascii_lowercase();
        let mut stmt = conn.prepare("SELECT id_path FROM paths WHERE dir_lower = ?1")?;
        stmt.bind_str(1, &key)?;
        if stmt.step()? == StepResult::Row {
            Ok(Some(stmt.col_i64(0)))
        } else {
            Ok(None)
        }
    }

    fn get_or_create_path_id(conn: &SqliteConn, dir: &str) -> Result<i64, String> {
        let clipped: String = dir.trim_end_matches(['\\', '/']).chars().take(400).collect();
        let dir_store = if clipped.is_empty() {
            dir.chars().take(400).collect::<String>()
        } else {
            clipped
        };
        let key = dir_store.to_ascii_lowercase();
        if let Some(id) = Self::find_path_id(conn, &key)? {
            return Ok(id);
        }
        let mut ins = conn.prepare(
            "INSERT OR IGNORE INTO paths(dir_path, dir_lower) VALUES (?1, ?2)",
        )?;
        ins.bind_str(1, &dir_store)?;
        ins.bind_str(2, &key)?;
        ins.execute()?;
        Self::find_path_id(conn, &key)?
            .ok_or_else(|| "Failed to retrieve inserted path ID".to_string())
    }

    fn find_thumb_id(&self, full_path: &Path) -> Result<Option<i64>, String> {
        let (dir, name) = Self::split_path(full_path);
        let dir_key = dir.trim_end_matches(['\\', '/']).to_ascii_lowercase();
        let name_key = name.to_ascii_lowercase();
        let mut stmt = self.conn.prepare(
            "SELECT t.id_thumb \
             FROM thumbnails t \
             JOIN paths p ON p.id_path = t.id_path \
             WHERE p.dir_lower = ?1 AND t.name_lower = ?2",
        )?;
        stmt.bind_str(1, &dir_key)?;
        stmt.bind_str(2, &name_key)?;
        if stmt.step()? == StepResult::Row {
            Ok(Some(stmt.col_i64(0)))
        } else {
            Ok(None)
        }
    }

    fn get_or_create_keyword_id(conn: &SqliteConn, kw: &str) -> Result<Option<i64>, String> {
        let clean: String = kw.trim().chars().take(255).collect();
        if clean.is_empty() {
            return Ok(None);
        }
        let key = clean.to_ascii_lowercase();
        {
            let mut sel = conn.prepare("SELECT id_keyword FROM keywords WHERE kw_lower = ?1")?;
            sel.bind_str(1, &key)?;
            if sel.step()? == StepResult::Row {
                return Ok(Some(sel.col_i64(0)));
            }
        }
        let mut ins = conn.prepare(
            "INSERT OR IGNORE INTO keywords(keyword, kw_lower) VALUES (?1, ?2)",
        )?;
        ins.bind_str(1, &clean)?;
        ins.bind_str(2, &key)?;
        ins.execute()?;

        let mut sel = conn.prepare("SELECT id_keyword FROM keywords WHERE kw_lower = ?1")?;
        sel.bind_str(1, &key)?;
        if sel.step()? == StepResult::Row {
            Ok(Some(sel.col_i64(0)))
        } else {
            Ok(None)
        }
    }

    fn fetch_keywords_for_thumb(conn: &SqliteConn, id_thumb: i64) -> Result<Vec<String>, String> {
        let mut stmt = conn.prepare(
            "SELECT k.keyword \
             FROM thumb_keywords tk \
             JOIN keywords k ON k.id_keyword = tk.id_keyword \
             WHERE tk.id_thumb = ?1 \
             ORDER BY k.kw_lower ASC",
        )?;
        stmt.bind_i64(1, id_thumb)?;
        let mut out = Vec::new();
        while stmt.step()? == StepResult::Row {
            out.push(stmt.col_str(0));
        }
        Ok(out)
    }

    fn sync_fts_for_thumb(conn: &SqliteConn, id_thumb: i64) -> Result<(), String> {
        let mut del = conn.prepare("DELETE FROM search_fts WHERE rowid = ?1")?;
        del.bind_i64(1, id_thumb)?;
        del.execute()?;

        let mut sel = conn.prepare(
            "SELECT t.name, t.filetype, t.annotation, p.dir_path \
             FROM thumbnails t \
             JOIN paths p ON p.id_path = t.id_path \
             WHERE t.id_thumb = ?1",
        )?;
        sel.bind_i64(1, id_thumb)?;
        if sel.step()? != StepResult::Row {
            return Ok(());
        }
        let name = sel.col_str(0);
        let filetype = sel.col_str(1);
        let annotation = sel.col_str(2);
        let dir_path = sel.col_str(3);
        drop(sel);

        let kws = Self::fetch_keywords_for_thumb(conn, id_thumb)?;
        let kw_joined = kws.join(" ");

        let mut ins = conn.prepare(
            "INSERT INTO search_fts(rowid, name, filetype, keywords, annotation, dir_path) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        )?;
        ins.bind_i64(1, id_thumb)?;
        ins.bind_str(2, &name)?;
        ins.bind_str(3, &filetype)?;
        ins.bind_str(4, &kw_joined)?;
        ins.bind_str(5, &annotation)?;
        ins.bind_str(6, &dir_path)?;
        ins.execute()
    }

    #[allow(dead_code)]
    pub fn get_by_path(&self, full_path: &Path) -> Result<Option<CatalogRecord>, String> {
        let (dir, name) = Self::split_path(full_path);
        let dir_key = dir.trim_end_matches(['\\', '/']).to_ascii_lowercase();
        let name_key = name.to_ascii_lowercase();
        let mut stmt = self.conn.prepare(
            "SELECT t.id_thumb, p.dir_path, t.name, t.filetype, t.file_mtime_secs, \
                    t.file_time_iso, t.file_length, t.width, t.height, t.color_depth, \
                    t.page_count, t.rating, t.annotation, t.metadata_json, t.md5, \
                    t.visual_sig, t.blob_offset, t.blob_len, t.blob_fmt \
             FROM thumbnails t \
             JOIN paths p ON p.id_path = t.id_path \
             WHERE p.dir_lower = ?1 AND t.name_lower = ?2",
        )?;
        stmt.bind_str(1, &dir_key)?;
        stmt.bind_str(2, &name_key)?;
        if stmt.step()? != StepResult::Row {
            return Ok(None);
        }

        let id_thumb = stmt.col_i64(0);
        let dir_path = stmt.col_str(1);
        let file_name = stmt.col_str(2);
        let filetype = stmt.col_str(3);
        let file_mtime_secs = stmt.col_i64(4);
        let file_time_iso = stmt.col_str(5);
        let file_length = stmt.col_i64(6).max(0) as u64;
        let width = stmt.col_i64(7).max(0) as u32;
        let height = stmt.col_i64(8).max(0) as u32;
        let color_depth = stmt.col_i64(9).max(0) as u16;
        let page_count = stmt.col_i64(10).max(1) as u32;
        let rating = stmt.col_i64(11).clamp(0, 5) as u8;
        let annotation = stmt.col_str(12);
        let meta_json = stmt.col_str(13);
        let md5 = stmt.col_str(14);
        let sig_blob = stmt.col_blob(15);
        let blob_offset = stmt.col_i64(16).max(0) as u64;
        let blob_len = stmt.col_i64(17).max(0) as u32;
        let raw_fmt = stmt.col_str(18);
        drop(stmt);

        let metadata: BTreeMap<String, String> = if meta_json.is_empty() {
            BTreeMap::new()
        } else {
            serde_json::from_str(&meta_json).unwrap_or_default()
        };
        let visual_sig = sig_blob.as_deref().and_then(decode_visual_sig);
        let thumb_fmt = if raw_fmt.is_empty() {
            "png".to_string()
        } else {
            raw_fmt
        };
        let blob_loc = if blob_offset >= PACK_HEADER_LEN && blob_len > 0 {
            Some(BlobLoc {
                offset: blob_offset,
                len: blob_len,
                fmt: thumb_fmt.clone(),
                pack_epoch: self.pack_handle.current_epoch(),
            })
        } else {
            None
        };
        let thumb_blob = blob_loc.as_ref().and_then(|l| self.pack_handle.read_blob(l));
        let keywords = Self::fetch_keywords_for_thumb(&self.conn, id_thumb)?;

        Ok(Some(CatalogRecord {
            id_thumb,
            full_path: PathBuf::from(dir_path).join(&file_name),
            file_name,
            filetype,
            file_mtime_secs,
            file_time_iso,
            file_length,
            width,
            height,
            color_depth,
            page_count,
            rating,
            annotation,
            keywords,
            metadata,
            thumb_blob,
            thumb_fmt,
            blob_loc,
            md5,
            visual_sig,
        }))
    }

    /// Targeted Change #4: Fetches ALL cached metadata, keywords, and packfile `BlobLoc`s for an
    /// entire folder in ONE indexed SQLite query (zero packfile disk reads!).
    /// Returned map is keyed by `name_lower`.
    pub fn get_folder_cached_meta(
        &self,
        dir: &Path,
    ) -> Result<HashMap<String, CachedFolderEntry>, String> {
        let dir_key = normalize_dir_lower(dir);
        let Some(id_path) = Self::find_path_id(&self.conn, &dir_key)? else {
            return Ok(HashMap::new());
        };
        let pack_epoch = self.pack_handle.current_epoch();

        // Fetch all keywords for thumbnails in this folder in a single indexed join
        let mut kw_by_thumb: HashMap<i64, Vec<String>> = HashMap::new();
        {
            let mut kw_stmt = self.conn.prepare(
                "SELECT tk.id_thumb, k.keyword \
                 FROM thumbnails t \
                 JOIN thumb_keywords tk ON tk.id_thumb = t.id_thumb \
                 JOIN keywords k ON k.id_keyword = tk.id_keyword \
                 WHERE t.id_path = ?1 \
                 ORDER BY tk.id_thumb ASC, k.kw_lower ASC",
            )?;
            kw_stmt.bind_i64(1, id_path)?;
            while kw_stmt.step()? == StepResult::Row {
                let tid = kw_stmt.col_i64(0);
                let kw = kw_stmt.col_str(1);
                kw_by_thumb.entry(tid).or_default().push(kw);
            }
        }

        let mut out = HashMap::new();
        let mut stmt = self.conn.prepare(
            "SELECT id_thumb, name_lower, filetype, file_mtime_secs, file_time_iso, \
                    file_length, width, height, color_depth, page_count, rating, annotation, \
                    metadata_json, md5, blob_offset, blob_len, blob_fmt \
             FROM thumbnails \
             WHERE id_path = ?1",
        )?;
        stmt.bind_i64(1, id_path)?;
        while stmt.step()? == StepResult::Row {
            let tid = stmt.col_i64(0);
            let name_lower = stmt.col_str(1);
            let filetype = stmt.col_str(2);
            let file_mtime_secs = stmt.col_i64(3);
            let file_time_iso = stmt.col_str(4);
            let file_length = stmt.col_i64(5).max(0) as u64;
            let width = stmt.col_i64(6).max(0) as u32;
            let height = stmt.col_i64(7).max(0) as u32;
            let color_depth = stmt.col_i64(8).max(0) as u16;
            let page_count = stmt.col_i64(9).max(1) as u32;
            let rating = stmt.col_i64(10).clamp(0, 5) as u8;
            let annotation = stmt.col_str(11);
            let meta_json = stmt.col_str(12);
            let md5 = stmt.col_str(13);
            let blob_offset = stmt.col_i64(14).max(0) as u64;
            let blob_len = stmt.col_i64(15).max(0) as u32;
            let raw_fmt = stmt.col_str(16);

            let metadata: BTreeMap<String, String> = if meta_json.is_empty() {
                BTreeMap::new()
            } else {
                serde_json::from_str(&meta_json).unwrap_or_default()
            };
            let blob_loc = if blob_offset >= PACK_HEADER_LEN && blob_len > 0 {
                Some(BlobLoc {
                    offset: blob_offset,
                    len: blob_len,
                    fmt: if raw_fmt.is_empty() {
                        "png".to_string()
                    } else {
                        raw_fmt
                    },
                    pack_epoch,
                })
            } else {
                None
            };
            let keywords = kw_by_thumb.remove(&tid).unwrap_or_default();

            out.insert(
                name_lower,
                CachedFolderEntry {
                    filetype,
                    file_mtime_secs,
                    file_time_iso,
                    file_length,
                    width,
                    height,
                    color_depth,
                    page_count,
                    rating,
                    annotation,
                    keywords,
                    metadata,
                    md5,
                    blob_loc,
                },
            );
        }
        Ok(out)
    }

    /// Batch integer-only cache check for streaming scanners: groups paths by parent folder
    /// so each folder requires at most one indexed SQLite lookup.
    pub fn check_up_to_date_batch(&self, files: &[(PathBuf, u64, i64)]) -> Vec<bool> {
        let mut results = vec![false; files.len()];
        if files.is_empty() {
            return results;
        }
        let mut by_dir: HashMap<String, Vec<(usize, String, u64, i64)>> = HashMap::new();
        for (i, (p, len, mtime)) in files.iter().enumerate() {
            let (dir, name) = Self::split_path(p);
            let dir_key = dir.trim_end_matches(['\\', '/']).to_ascii_lowercase();
            by_dir
                .entry(dir_key)
                .or_default()
                .push((i, name.to_ascii_lowercase(), *len, *mtime));
        }

        for (dir_key, entries) in by_dir {
            let Ok(Some(id_path)) = Self::find_path_id(&self.conn, &dir_key) else {
                continue;
            };
            // For small batches in a folder, point lookups use the covering index directly;
            // for >= 8 files in the same folder, load the folder's `(name_lower -> (len, mtime, blob_len))` in 1 query.
            if entries.len() >= 8 {
                let mut map: HashMap<String, (u64, i64, i64)> = HashMap::new();
                if let Ok(mut stmt) = self.conn.prepare(
                    "SELECT name_lower, file_length, file_mtime_secs, blob_len \
                     FROM thumbnails WHERE id_path = ?1",
                ) {
                    if stmt.bind_i64(1, id_path).is_ok() {
                        while let Ok(StepResult::Row) = stmt.step() {
                            map.insert(
                                stmt.col_str(0),
                                (stmt.col_i64(1).max(0) as u64, stmt.col_i64(2), stmt.col_i64(3)),
                            );
                        }
                    }
                }
                for (idx, name_low, len, mtime) in entries {
                    if let Some(&(db_len, db_mtime, db_blob)) = map.get(&name_low) {
                        results[idx] = db_blob > 0 && db_len == len && db_mtime == mtime;
                    }
                }
            } else if let Ok(mut stmt) = self.conn.prepare(
                "SELECT file_length, file_mtime_secs, blob_len \
                 FROM thumbnails WHERE id_path = ?1 AND name_lower = ?2",
            ) {
                for (idx, name_low, len, mtime) in entries {
                    stmt.reset();
                    if stmt.bind_i64(1, id_path).is_ok() && stmt.bind_str(2, &name_low).is_ok() {
                        if let Ok(StepResult::Row) = stmt.step() {
                            let db_len = stmt.col_i64(0).max(0) as u64;
                            let db_mtime = stmt.col_i64(1);
                            let db_blob = stmt.col_i64(2);
                            results[idx] = db_blob > 0 && db_len == len && db_mtime == mtime;
                        }
                    }
                }
            }
        }
        results
    }

    #[allow(dead_code)]
    pub fn is_up_to_date(&self, full_path: &Path, file_length: u64, file_time_iso: &str) -> bool {
        let (dir, name) = Self::split_path(full_path);
        let dir_key = dir.trim_end_matches(['\\', '/']).to_ascii_lowercase();
        let name_key = name.to_ascii_lowercase();
        let Ok(mut stmt) = self.conn.prepare(
            "SELECT t.file_length, t.file_time_iso, t.blob_len \
             FROM thumbnails t \
             JOIN paths p ON p.id_path = t.id_path \
             WHERE p.dir_lower = ?1 AND t.name_lower = ?2",
        ) else {
            return false;
        };
        if stmt.bind_str(1, &dir_key).is_err() || stmt.bind_str(2, &name_key).is_err() {
            return false;
        }
        match stmt.step() {
            Ok(StepResult::Row) => {
                let db_len = stmt.col_i64(0).max(0) as u64;
                let db_iso = stmt.col_str(1);
                let db_blob_len = stmt.col_i64(2);
                db_blob_len > 0 && db_len == file_length && db_iso == file_time_iso
            }
            _ => false,
        }
    }

    /// Targeted Change #1: Upserts an entire batch of newly decoded thumbnails inside ONE SQLite
    /// transaction and returns `(id_thumb, rating, annotation, merged_keywords, blob_loc)` directly —
    /// completely eliminating the wasted `get_by_path()` disk blob read after every insert!
    pub fn upsert_thumbnails_tx(
        &mut self,
        items: &[UpsertThumbInput<'_>],
    ) -> Result<Vec<UpsertThumbResult>, String> {
        if items.is_empty() {
            return Ok(Vec::new());
        }

        // 1. Append all non-empty blobs sequentially to `<db_path>.pack` and flush once
        let pack_epoch = self.pack_handle.current_epoch();
        let mut blob_locs: Vec<Option<BlobLoc>> = Vec::with_capacity(items.len());
        let mut wrote_any_blob = false;
        for item in items {
            if let Some((bytes, fmt)) = item.thumb_blob {
                if !bytes.is_empty() {
                    let (off, len) = self.append_blob(bytes)?;
                    wrote_any_blob = true;
                    blob_locs.push(Some(BlobLoc {
                        offset: off,
                        len,
                        fmt: fmt.to_string(),
                        pack_epoch,
                    }));
                } else {
                    blob_locs.push(None);
                }
            } else {
                blob_locs.push(None);
            }
        }
        if wrote_any_blob {
            self.pack_writer
                .flush()
                .map_err(|e| format!("Pack flush failed: {e}"))?;
        }

        let now_iso = chrono::Local::now().format("%Y-%m-%d %H:%M:%S").to_string();

        // 2. Commit all metadata, keywords, and FTS5 entries in a single ACID SQLite transaction
        self.conn.transaction(|conn| {
            let mut path_cache: HashMap<String, i64> = HashMap::new();
            let mut kw_cache: HashMap<String, i64> = HashMap::new();
            let mut out = Vec::with_capacity(items.len());

            let mut sel_existing = conn.prepare(
                "SELECT id_thumb, rating, annotation, md5, visual_sig, blob_offset, blob_len, blob_fmt \
                 FROM thumbnails WHERE id_path = ?1 AND name_lower = ?2",
            )?;
            let mut upd_thumb = conn.prepare(
                "UPDATE thumbnails SET \
                    filetype = ?1, file_mtime_secs = ?2, file_time_iso = ?3, \
                    thumbnail_time_iso = ?4, file_length = ?5, width = ?6, height = ?7, \
                    color_depth = ?8, page_count = ?9, metadata_json = ?10, md5 = ?11, \
                    visual_sig = ?12, blob_offset = ?13, blob_len = ?14, blob_fmt = ?15 \
                 WHERE id_thumb = ?16",
            )?;
            let mut ins_thumb = conn.prepare(
                "INSERT INTO thumbnails( \
                    id_path, name, name_lower, filetype, file_mtime_secs, file_time_iso, \
                    thumbnail_time_iso, file_length, width, height, color_depth, page_count, \
                    rating, annotation, metadata_json, md5, visual_sig, blob_offset, blob_len, blob_fmt \
                 ) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,0,'',?13,?14,?15,?16,?17,?18)",
            )?;
            let mut ins_tk = conn.prepare(
                "INSERT OR IGNORE INTO thumb_keywords(id_keyword, id_thumb) VALUES (?1, ?2)",
            )?;

            for (item, new_blob_loc) in items.iter().zip(blob_locs) {
                let (dir, name) = Self::split_path(item.full_path);
                let dir_key = dir.trim_end_matches(['\\', '/']).to_ascii_lowercase();
                let id_path = if let Some(&pid) = path_cache.get(&dir_key) {
                    pid
                } else {
                    let pid = Self::get_or_create_path_id(conn, &dir)?;
                    path_cache.insert(dir_key, pid);
                    pid
                };

                let name_lower = name.to_ascii_lowercase();
                let meta_json = if item.metadata.is_empty() {
                    String::new()
                } else {
                    serde_json::to_string(item.metadata).unwrap_or_default()
                };
                let sig_bytes = item.visual_sig.and_then(encode_visual_sig);

                sel_existing.reset();
                sel_existing.bind_i64(1, id_path)?;
                sel_existing.bind_str(2, &name_lower)?;

                let (id_thumb, rating, annotation, final_blob_loc) =
                    if sel_existing.step()? == StepResult::Row {
                        let existing_id = sel_existing.col_i64(0);
                        let existing_rating = sel_existing.col_i64(1).clamp(0, 5) as u8;
                        let existing_ann = sel_existing.col_str(2);
                        let existing_md5 = sel_existing.col_str(3);
                        let existing_sig = sel_existing.col_blob(4);
                        let existing_off = sel_existing.col_i64(5).max(0) as u64;
                        let existing_len = sel_existing.col_i64(6).max(0) as u32;
                        let existing_fmt = sel_existing.col_str(7);

                        let final_md5 = if item.md5.is_empty() {
                            existing_md5.as_str()
                        } else {
                            item.md5
                        };
                        let (b_off, b_len, b_fmt, loc_ret) = if let Some(loc) = new_blob_loc {
                            let off = loc.offset;
                            let len = loc.len;
                            let fmt = loc.fmt.clone();
                            (off, len, fmt, Some(loc))
                        } else if existing_off >= PACK_HEADER_LEN && existing_len > 0 {
                            let fmt = if existing_fmt.is_empty() {
                                "png".to_string()
                            } else {
                                existing_fmt
                            };
                            (
                                existing_off,
                                existing_len,
                                fmt.clone(),
                                Some(BlobLoc {
                                    offset: existing_off,
                                    len: existing_len,
                                    fmt,
                                    pack_epoch,
                                }),
                            )
                        } else {
                            (0, 0, String::new(), None)
                        };

                        upd_thumb.reset();
                        upd_thumb.bind_str(1, item.filetype)?;
                        upd_thumb.bind_i64(2, item.file_mtime_secs)?;
                        upd_thumb.bind_str(3, item.file_time_iso)?;
                        upd_thumb.bind_str(4, &now_iso)?;
                        upd_thumb.bind_i64(5, item.file_length as i64)?;
                        upd_thumb.bind_i64(6, item.width as i64)?;
                        upd_thumb.bind_i64(7, item.height as i64)?;
                        upd_thumb.bind_i64(8, item.color_depth as i64)?;
                        upd_thumb.bind_i64(9, item.page_count.max(1) as i64)?;
                        upd_thumb.bind_str(10, &meta_json)?;
                        upd_thumb.bind_str(11, final_md5)?;
                        if let Some(ref sb) = sig_bytes {
                            upd_thumb.bind_blob(12, sb)?;
                        } else if let Some(ref old_sb) = existing_sig {
                            upd_thumb.bind_blob(12, old_sb)?;
                        } else {
                            upd_thumb.bind_null(12)?;
                        }
                        upd_thumb.bind_i64(13, b_off as i64)?;
                        upd_thumb.bind_i64(14, b_len as i64)?;
                        upd_thumb.bind_str(15, &b_fmt)?;
                        upd_thumb.bind_i64(16, existing_id)?;
                        upd_thumb.execute()?;

                        (existing_id, existing_rating, existing_ann, loc_ret)
                    } else {
                        let (b_off, b_len, b_fmt, loc_ret) = if let Some(loc) = new_blob_loc {
                            let off = loc.offset;
                            let len = loc.len;
                            let fmt = loc.fmt.clone();
                            (off, len, fmt, Some(loc))
                        } else {
                            (0, 0, String::new(), None)
                        };

                        ins_thumb.reset();
                        ins_thumb.bind_i64(1, id_path)?;
                        ins_thumb.bind_str(2, &name)?;
                        ins_thumb.bind_str(3, &name_lower)?;
                        ins_thumb.bind_str(4, item.filetype)?;
                        ins_thumb.bind_i64(5, item.file_mtime_secs)?;
                        ins_thumb.bind_str(6, item.file_time_iso)?;
                        ins_thumb.bind_str(7, &now_iso)?;
                        ins_thumb.bind_i64(8, item.file_length as i64)?;
                        ins_thumb.bind_i64(9, item.width as i64)?;
                        ins_thumb.bind_i64(10, item.height as i64)?;
                        ins_thumb.bind_i64(11, item.color_depth as i64)?;
                        ins_thumb.bind_i64(12, item.page_count.max(1) as i64)?;
                        ins_thumb.bind_str(13, &meta_json)?;
                        ins_thumb.bind_str(14, item.md5)?;
                        if let Some(ref sb) = sig_bytes {
                            ins_thumb.bind_blob(15, sb)?;
                        } else {
                            ins_thumb.bind_null(15)?;
                        }
                        ins_thumb.bind_i64(16, b_off as i64)?;
                        ins_thumb.bind_i64(17, b_len as i64)?;
                        ins_thumb.bind_str(18, &b_fmt)?;
                        ins_thumb.execute()?;
                        let new_id = conn.last_insert_rowid();

                        (new_id, 0u8, String::new(), loc_ret)
                    };

                for kw in item.extracted_keywords {
                    let clean: String = kw.trim().chars().take(255).collect();
                    if clean.is_empty() {
                        continue;
                    }
                    let kw_key = clean.to_ascii_lowercase();
                    let kid_opt = if let Some(&cached_kid) = kw_cache.get(&kw_key) {
                        Some(cached_kid)
                    } else if let Some(kid) = Self::get_or_create_keyword_id(conn, &clean)? {
                        kw_cache.insert(kw_key, kid);
                        Some(kid)
                    } else {
                        None
                    };
                    if let Some(kid) = kid_opt {
                        ins_tk.reset();
                        ins_tk.bind_i64(1, kid)?;
                        ins_tk.bind_i64(2, id_thumb)?;
                        ins_tk.execute()?;
                    }
                }

                let merged_keywords = Self::fetch_keywords_for_thumb(conn, id_thumb)?;
                Self::sync_fts_for_thumb(conn, id_thumb)?;

                out.push(UpsertThumbResult {
                    id_thumb,
                    rating,
                    annotation,
                    keywords: merged_keywords,
                    blob_loc: final_blob_loc,
                });
            }

            Ok(out)
        })
    }

    #[allow(clippy::too_many_arguments)]
    #[allow(dead_code)]
    pub fn upsert_thumbnail_batch(
        &mut self,
        full_path: &Path,
        filetype: &str,
        file_time_iso: &str,
        file_length: u64,
        width: u32,
        height: u32,
        color_depth: u16,
        page_count: u32,
        extracted_keywords: &[String],
        metadata: &BTreeMap<String, String>,
        thumb_blob: Option<(&[u8], &str)>,
        md5: &str,
        visual_sig: Option<VisualSignature>,
    ) -> Result<i64, String> {
        let mtime_secs = parse_iso_to_epoch(file_time_iso);
        let input = UpsertThumbInput {
            full_path,
            filetype,
            file_mtime_secs: mtime_secs,
            file_time_iso,
            file_length,
            width,
            height,
            color_depth,
            page_count,
            extracted_keywords,
            metadata,
            thumb_blob,
            md5,
            visual_sig: visual_sig.as_ref(),
        };
        let res = self.upsert_thumbnails_tx(&[input])?;
        Ok(res.first().map(|r| r.id_thumb).unwrap_or(0))
    }

    #[allow(dead_code)]
    pub fn get_keywords_for_thumb(&self, id_thumb: i64) -> Result<Vec<String>, String> {
        Self::fetch_keywords_for_thumb(&self.conn, id_thumb)
    }

    #[allow(dead_code)]
    pub fn add_keyword_to_path(&mut self, full_path: &Path, keyword: &str) -> Result<(), String> {
        self.add_keywords_to_path(full_path, &[keyword.to_string()])
    }

    pub fn add_keywords_to_path(
        &mut self,
        full_path: &Path,
        keywords: &[String],
    ) -> Result<(), String> {
        let Some(id_thumb) = self.find_thumb_id(full_path)? else {
            return Ok(());
        };
        self.conn.transaction(|conn| {
            let mut changed = false;
            let mut ins_tk = conn.prepare(
                "INSERT OR IGNORE INTO thumb_keywords(id_keyword, id_thumb) VALUES (?1, ?2)",
            )?;
            for kw in keywords {
                if let Some(kid) = Self::get_or_create_keyword_id(conn, kw)? {
                    ins_tk.reset();
                    ins_tk.bind_i64(1, kid)?;
                    ins_tk.bind_i64(2, id_thumb)?;
                    ins_tk.execute()?;
                    if conn.changes() > 0 {
                        changed = true;
                    }
                }
            }
            if changed {
                Self::sync_fts_for_thumb(conn, id_thumb)?;
            }
            Ok(())
        })
    }

    /// Updates cached file size, modified timestamp, and MD5 after writing internal metadata
    /// (such as Windows Explorer keywords) to the file so the thumbnail cache stays valid.
    pub fn update_file_stat(
        &mut self,
        full_path: &Path,
        file_length: u64,
        file_mtime_secs: i64,
        file_time_iso: &str,
        md5: &str,
    ) -> Result<(), String> {
        let Some(id_thumb) = self.find_thumb_id(full_path)? else {
            return Ok(());
        };
        let mut stmt = self.conn.prepare(
            "UPDATE thumbnails SET file_length = ?1, file_mtime_secs = ?2, file_time_iso = ?3, md5 = ?4 \
             WHERE id_thumb = ?5",
        )?;
        stmt.bind_i64(1, file_length as i64)?;
        stmt.bind_i64(2, file_mtime_secs)?;
        stmt.bind_str(3, file_time_iso)?;
        stmt.bind_str(4, md5)?;
        stmt.bind_i64(5, id_thumb)?;
        stmt.execute()
    }

    pub fn remove_keyword_from_path(
        &mut self,
        full_path: &Path,
        keyword: &str,
    ) -> Result<(), String> {
        let Some(id_thumb) = self.find_thumb_id(full_path)? else {
            return Ok(());
        };
        let target_key = keyword.trim().to_ascii_lowercase();
        self.conn.transaction(|conn| {
            let mut sel = conn.prepare("SELECT id_keyword FROM keywords WHERE kw_lower = ?1")?;
            sel.bind_str(1, &target_key)?;
            if sel.step()? != StepResult::Row {
                return Ok(());
            }
            let kid = sel.col_i64(0);
            drop(sel);

            let mut del = conn.prepare(
                "DELETE FROM thumb_keywords WHERE id_keyword = ?1 AND id_thumb = ?2",
            )?;
            del.bind_i64(1, kid)?;
            del.bind_i64(2, id_thumb)?;
            del.execute()?;

            let mut chk = conn.prepare(
                "SELECT 1 FROM thumb_keywords WHERE id_keyword = ?1 LIMIT 1",
            )?;
            chk.bind_i64(1, kid)?;
            let still_used = chk.step()? == StepResult::Row;
            drop(chk);
            if !still_used {
                let mut del_kw = conn.prepare("DELETE FROM keywords WHERE id_keyword = ?1")?;
                del_kw.bind_i64(1, kid)?;
                del_kw.execute()?;
            }
            Self::sync_fts_for_thumb(conn, id_thumb)?;
            Ok(())
        })
    }

    pub fn set_rating(&mut self, full_path: &Path, rating: u8) -> Result<(), String> {
        let Some(id_thumb) = self.find_thumb_id(full_path)? else {
            return Ok(());
        };
        let mut stmt = self
            .conn
            .prepare("UPDATE thumbnails SET rating = ?1 WHERE id_thumb = ?2")?;
        stmt.bind_i64(1, rating.min(5) as i64)?;
        stmt.bind_i64(2, id_thumb)?;
        stmt.execute()
    }

    pub fn set_annotation(&mut self, full_path: &Path, annotation: &str) -> Result<(), String> {
        let Some(id_thumb) = self.find_thumb_id(full_path)? else {
            return Ok(());
        };
        let clipped: String = annotation.chars().take(4095).collect();
        self.conn.transaction(|conn| {
            let mut stmt =
                conn.prepare("UPDATE thumbnails SET annotation = ?1 WHERE id_thumb = ?2")?;
            stmt.bind_str(1, &clipped)?;
            stmt.bind_i64(2, id_thumb)?;
            stmt.execute()?;
            Self::sync_fts_for_thumb(conn, id_thumb)?;
            Ok(())
        })
    }

    pub fn list_all_keywords(&self) -> Result<Vec<(String, usize)>, String> {
        let mut stmt = self.conn.prepare(
            "SELECT k.keyword, COUNT(tk.id_thumb) AS cnt \
             FROM thumb_keywords tk \
             JOIN keywords k ON k.id_keyword = tk.id_keyword \
             GROUP BY tk.id_keyword \
             ORDER BY cnt DESC, k.kw_lower ASC",
        )?;
        let mut out = Vec::new();
        while stmt.step()? == StepResult::Row {
            out.push((stmt.col_str(0), stmt.col_i64(1).max(0) as usize));
        }
        Ok(out)
    }

    pub fn find_paths_by_keyword(&self, keyword: &str) -> Result<Vec<PathBuf>, String> {
        let key = keyword.trim().to_ascii_lowercase();
        let mut stmt = self.conn.prepare(
            "SELECT p.dir_path, t.name \
             FROM keywords k \
             JOIN thumb_keywords tk ON tk.id_keyword = k.id_keyword \
             JOIN thumbnails t ON t.id_thumb = tk.id_thumb \
             JOIN paths p ON p.id_path = t.id_path \
             WHERE k.kw_lower = ?1 \
             ORDER BY p.dir_lower ASC, t.name_lower ASC",
        )?;
        stmt.bind_str(1, &key)?;
        let mut out = Vec::new();
        while stmt.step()? == StepResult::Row {
            out.push(PathBuf::from(stmt.col_str(0)).join(stmt.col_str(1)));
        }
        Ok(out)
    }

    /// Global FTS5 trigram search across all cataloged thumbnails (filename, filetype, keywords,
    /// annotation, and folder path).
    /// Unquoted words are matched individually (AND across any field); `"quoted phrases"` require
    /// an exact verbatim substring inside a single field; `-word` / `-"phrase"` excludes matches.
    pub fn search_catalog(
        &self,
        query: &str,
        scope: Option<(&Path, bool)>,
        limit: usize,
    ) -> Result<Vec<PathBuf>, String> {
        let tokens = parse_search_tokens(query);
        if tokens.is_empty() {
            return Ok(Vec::new());
        }

        let mut fts_pos: Vec<String> = Vec::new();
        let mut fts_neg: Vec<String> = Vec::new();
        let mut short_pos: Vec<(bool, String)> = Vec::new();
        let mut short_neg: Vec<(bool, String)> = Vec::new();
        let mut quoted_pos: Vec<String> = Vec::new();
        let mut quoted_neg: Vec<String> = Vec::new();

        for tok in tokens {
            let low = tok.text.to_ascii_lowercase();
            if tok.quoted {
                if tok.negated {
                    quoted_neg.push(low.clone());
                } else {
                    quoted_pos.push(low.clone());
                }
            }
            if tok.text.chars().count() >= 3 {
                let escaped = tok.text.replace('"', "\"\"");
                if tok.negated {
                    // Only push into FTS NOT when unquoted; quoted negations are checked per-field
                    // so `-"blue logo"` doesn't falsely exclude two separate keywords `blue` and `logo`.
                    if !tok.quoted {
                        fts_neg.push(format!("\"{escaped}\""));
                    }
                } else {
                    fts_pos.push(format!("\"{escaped}\""));
                }
            } else if tok.negated {
                short_neg.push((tok.quoted, low));
            } else {
                short_pos.push((tok.quoted, low));
            }
        }

        let scope_prefix = scope.map(|(d, rec)| (normalize_dir_lower(d), rec));
        let max_rows = limit.max(1) as i64;
        let need_verbatim_check = !quoted_pos.is_empty() || !quoted_neg.is_empty();
        let mut out = Vec::new();

        let matches_verbatim_fields = |conn: &SqliteConn,
                                       id_thumb: i64,
                                       name: &str,
                                       filetype: &str,
                                       annotation: &str,
                                       dir: &str|
         -> bool {
            let kws = Self::fetch_keywords_for_thumb(conn, id_thumb).unwrap_or_default();
            let field_has = |needle: &str| -> bool {
                name.to_ascii_lowercase().contains(needle)
                    || filetype.to_ascii_lowercase().contains(needle)
                    || annotation.to_ascii_lowercase().contains(needle)
                    || dir.to_ascii_lowercase().contains(needle)
                    || kws.iter().any(|k| k.to_ascii_lowercase().contains(needle))
            };
            quoted_pos.iter().all(|q| field_has(q)) && !quoted_neg.iter().any(|q| field_has(q))
        };

        if !fts_pos.is_empty() {
            let mut match_expr = fts_pos.join(" ");
            for neg in &fts_neg {
                match_expr.push_str(" NOT ");
                match_expr.push_str(neg);
            }

            let mut stmt = self.conn.prepare(
                "SELECT t.id_thumb, p.dir_path, t.name, t.filetype, t.annotation, f.keywords \
                 FROM search_fts f \
                 JOIN thumbnails t ON t.id_thumb = f.rowid \
                 JOIN paths p ON p.id_path = t.id_path \
                 WHERE search_fts MATCH ?1 \
                 ORDER BY f.rank ASC, t.name_lower ASC \
                 LIMIT ?2",
            )?;
            stmt.bind_str(1, &match_expr)?;
            // Fetch extra headroom when post-filtering by scope, short terms, or exact quoted fields
            let fetch_limit = if scope_prefix.is_some()
                || !short_pos.is_empty()
                || !short_neg.is_empty()
                || need_verbatim_check
            {
                (max_rows * 4).min(50_000)
            } else {
                max_rows
            };
            stmt.bind_i64(2, fetch_limit)?;

            while stmt.step()? == StepResult::Row {
                let id_thumb = stmt.col_i64(0);
                let dir = stmt.col_str(1);
                if let Some((ref pref, recursive)) = scope_prefix {
                    if !matches_scope_dir(&dir, pref, recursive) {
                        continue;
                    }
                }
                let name = stmt.col_str(2);
                let filetype = stmt.col_str(3);
                let annotation = stmt.col_str(4);
                if !short_pos.is_empty() || !short_neg.is_empty() {
                    let haystack = format!(
                        "{name} {filetype} {annotation} {} {dir}",
                        stmt.col_str(5)
                    )
                    .to_ascii_lowercase();
                    if !short_pos.iter().all(|(_, t)| haystack.contains(t)) {
                        continue;
                    }
                    if short_neg.iter().any(|(q, t)| !q && haystack.contains(t)) {
                        continue;
                    }
                }
                if need_verbatim_check
                    && !matches_verbatim_fields(&self.conn, id_thumb, &name, &filetype, &annotation, &dir)
                {
                    continue;
                }
                out.push(PathBuf::from(dir).join(name));
                if out.len() >= limit {
                    break;
                }
            }
        } else {
            // Only short (1-2 char) terms or negative-only terms: scan FTS5 text table cleanly
            let mut stmt = self.conn.prepare(
                "SELECT t.id_thumb, p.dir_path, t.name, t.filetype, t.annotation, f.keywords \
                 FROM search_fts f \
                 JOIN thumbnails t ON t.id_thumb = f.rowid \
                 JOIN paths p ON p.id_path = t.id_path \
                 ORDER BY t.name_lower ASC",
            )?;
            while stmt.step()? == StepResult::Row {
                let id_thumb = stmt.col_i64(0);
                let dir = stmt.col_str(1);
                if let Some((ref pref, recursive)) = scope_prefix {
                    if !matches_scope_dir(&dir, pref, recursive) {
                        continue;
                    }
                }
                let name = stmt.col_str(2);
                let filetype = stmt.col_str(3);
                let annotation = stmt.col_str(4);
                let haystack = format!(
                    "{name} {filetype} {annotation} {} {dir}",
                    stmt.col_str(5)
                )
                .to_ascii_lowercase();
                if !short_pos.iter().all(|(_, t)| haystack.contains(t)) {
                    continue;
                }
                if short_neg.iter().any(|(q, t)| !q && haystack.contains(t)) {
                    continue;
                }
                if fts_neg
                    .iter()
                    .any(|q| haystack.contains(&q.trim_matches('"').to_ascii_lowercase()))
                {
                    continue;
                }
                if need_verbatim_check
                    && !matches_verbatim_fields(&self.conn, id_thumb, &name, &filetype, &annotation, &dir)
                {
                    continue;
                }
                out.push(PathBuf::from(dir).join(name));
                if out.len() >= limit {
                    break;
                }
            }
        }

        Ok(out)
    }

    pub fn list_galleries(&self) -> Result<Vec<(String, usize)>, String> {
        let mut stmt = self.conn.prepare(
            "SELECT g.name, COUNT(tg.id_thumb) \
             FROM galleries g \
             LEFT JOIN thumb_galleries tg ON tg.id_gallery = g.id_gallery \
             GROUP BY g.id_gallery \
             ORDER BY g.name_lower ASC",
        )?;
        let mut out = Vec::new();
        while stmt.step()? == StepResult::Row {
            out.push((stmt.col_str(0), stmt.col_i64(1).max(0) as usize));
        }
        Ok(out)
    }

    pub fn create_gallery(&mut self, name: &str) -> Result<(), String> {
        let clean = name.trim();
        if clean.is_empty() {
            return Ok(());
        }
        let key = clean.to_ascii_lowercase();
        let mut ins = self.conn.prepare(
            "INSERT OR IGNORE INTO galleries(name, name_lower) VALUES (?1, ?2)",
        )?;
        ins.bind_str(1, clean)?;
        ins.bind_str(2, &key)?;
        ins.execute()
    }

    pub fn delete_gallery(&mut self, name: &str) -> Result<(), String> {
        let key = name.trim().to_ascii_lowercase();
        let mut del = self
            .conn
            .prepare("DELETE FROM galleries WHERE name_lower = ?1")?;
        del.bind_str(1, &key)?;
        del.execute()
    }

    pub fn add_path_to_gallery(
        &mut self,
        gallery_name: &str,
        full_path: &Path,
    ) -> Result<(), String> {
        self.create_gallery(gallery_name)?;
        let Some(id_thumb) = self.find_thumb_id(full_path)? else {
            return Ok(());
        };
        let key = gallery_name.trim().to_ascii_lowercase();
        self.conn.transaction(|conn| {
            let mut sel = conn.prepare("SELECT id_gallery FROM galleries WHERE name_lower = ?1")?;
            sel.bind_str(1, &key)?;
            if sel.step()? != StepResult::Row {
                return Ok(());
            }
            let gid = sel.col_i64(0);
            drop(sel);

            let mut pos_stmt = conn.prepare(
                "SELECT COALESCE(MAX(position), -1) + 1 FROM thumb_galleries WHERE id_gallery = ?1",
            )?;
            pos_stmt.bind_i64(1, gid)?;
            let next_pos = if pos_stmt.step()? == StepResult::Row {
                pos_stmt.col_i64(0)
            } else {
                0
            };
            drop(pos_stmt);

            let mut ins = conn.prepare(
                "INSERT OR IGNORE INTO thumb_galleries(id_gallery, id_thumb, position) VALUES (?1, ?2, ?3)",
            )?;
            ins.bind_i64(1, gid)?;
            ins.bind_i64(2, id_thumb)?;
            ins.bind_i64(3, next_pos)?;
            ins.execute()
        })
    }

    pub fn get_gallery_paths(&self, gallery_name: &str) -> Result<Vec<PathBuf>, String> {
        let key = gallery_name.trim().to_ascii_lowercase();
        let mut stmt = self.conn.prepare(
            "SELECT p.dir_path, t.name \
             FROM galleries g \
             JOIN thumb_galleries tg ON tg.id_gallery = g.id_gallery \
             JOIN thumbnails t ON t.id_thumb = tg.id_thumb \
             JOIN paths p ON p.id_path = t.id_path \
             WHERE g.name_lower = ?1 \
             ORDER BY tg.position ASC, tg.id_thumb ASC",
        )?;
        stmt.bind_str(1, &key)?;
        let mut out = Vec::new();
        while stmt.step()? == StepResult::Row {
            out.push(PathBuf::from(stmt.col_str(0)).join(stmt.col_str(1)));
        }
        Ok(out)
    }

    #[allow(dead_code)]
    pub fn remove_path(&mut self, full_path: &Path) -> Result<(), String> {
        let _ = self.remove_paths(&[full_path.to_path_buf()])?;
        Ok(())
    }

    pub fn remove_paths(&mut self, paths: &[PathBuf]) -> Result<usize, String> {
        if paths.is_empty() {
            return Ok(0);
        }
        let mut ids = Vec::new();
        for p in paths {
            if let Some(tid) = self.find_thumb_id(p)? {
                ids.push(tid);
            }
        }
        if ids.is_empty() {
            return Ok(0);
        }
        self.conn.transaction(|conn| {
            let mut del_t = conn.prepare("DELETE FROM thumbnails WHERE id_thumb = ?1")?;
            let mut del_f = conn.prepare("DELETE FROM search_fts WHERE rowid = ?1")?;
            for &tid in &ids {
                del_t.reset();
                del_t.bind_i64(1, tid)?;
                del_t.execute()?;
                del_f.reset();
                del_f.bind_i64(1, tid)?;
                del_f.execute()?;
            }
            Ok(ids.len())
        })
    }

    pub fn rename_path(&mut self, old_path: &Path, new_path: &Path) -> Result<(), String> {
        self.rename_paths(&[(old_path.to_path_buf(), new_path.to_path_buf())])
    }

    pub fn rename_paths(&mut self, pairs: &[(PathBuf, PathBuf)]) -> Result<(), String> {
        if pairs.is_empty() {
            return Ok(());
        }
        self.conn.transaction(|conn| {
            let mut sel = conn.prepare(
                "SELECT t.id_thumb \
                 FROM thumbnails t \
                 JOIN paths p ON p.id_path = t.id_path \
                 WHERE p.dir_lower = ?1 AND t.name_lower = ?2",
            )?;
            let mut del_conflict = conn.prepare(
                "DELETE FROM thumbnails WHERE id_path = ?1 AND name_lower = ?2 AND id_thumb != ?3",
            )?;
            let mut upd = conn.prepare(
                "UPDATE thumbnails SET id_path = ?1, name = ?2, name_lower = ?3 WHERE id_thumb = ?4",
            )?;

            for (old_path, new_path) in pairs {
                let (old_dir, old_name) = Self::split_path(old_path);
                let old_dir_key = old_dir.trim_end_matches(['\\', '/']).to_ascii_lowercase();
                let old_name_key = old_name.to_ascii_lowercase();
                sel.reset();
                sel.bind_str(1, &old_dir_key)?;
                sel.bind_str(2, &old_name_key)?;
                if sel.step()? != StepResult::Row {
                    continue;
                }
                let tid = sel.col_i64(0);

                let (new_dir, new_name) = Self::split_path(new_path);
                let new_path_id = Self::get_or_create_path_id(conn, &new_dir)?;
                let new_name_key = new_name.to_ascii_lowercase();

                del_conflict.reset();
                del_conflict.bind_i64(1, new_path_id)?;
                del_conflict.bind_str(2, &new_name_key)?;
                del_conflict.bind_i64(3, tid)?;
                del_conflict.execute()?;

                upd.reset();
                upd.bind_i64(1, new_path_id)?;
                upd.bind_str(2, &new_name)?;
                upd.bind_str(3, &new_name_key)?;
                upd.bind_i64(4, tid)?;
                upd.execute()?;

                Self::sync_fts_for_thumb(conn, tid)?;
            }
            Ok(())
        })
    }

    /// Marks one or more folders as fully scanned and commits in one transaction.
    pub fn mark_folders_scanned(&mut self, dirs: &[PathBuf]) -> Result<(), String> {
        if dirs.is_empty() {
            return Ok(());
        }
        self.conn.transaction(|conn| {
            let mut ins =
                conn.prepare("INSERT OR IGNORE INTO scanned_folders(dir_lower) VALUES (?1)")?;
            for d in dirs {
                let key = normalize_dir_lower(d);
                if !key.is_empty() {
                    ins.reset();
                    ins.bind_str(1, &key)?;
                    ins.execute()?;
                }
            }
            Ok(())
        })
    }

    /// Returns the normalized set of fully scanned folder paths for fast O(1) tree badge lookups.
    pub fn scanned_folders_set(&self) -> HashSet<String> {
        let mut out = HashSet::new();
        if let Ok(mut stmt) = self.conn.prepare("SELECT dir_lower FROM scanned_folders") {
            while let Ok(StepResult::Row) = stmt.step() {
                let k = stmt.col_str(0);
                if !k.is_empty() {
                    out.insert(k);
                }
            }
        }
        if !out.is_empty() {
            return out;
        }
        if let Ok(mut stmt) = self.conn.prepare("SELECT dir_lower FROM paths") {
            while let Ok(StepResult::Row) = stmt.step() {
                let k = stmt.col_str(0);
                if !k.is_empty() {
                    out.insert(k);
                }
            }
        }
        out
    }

    /// Removes a folder and all its subfolders from the catalog database (does NOT delete files on disk).
    pub fn remove_folder_tree(&mut self, dir: &Path) -> Result<usize, String> {
        let prefix = normalize_dir_lower(dir);
        let mut path_ids = Vec::new();
        {
            let mut stmt = self.conn.prepare("SELECT id_path, dir_lower FROM paths")?;
            while stmt.step()? == StepResult::Row {
                let pid = stmt.col_i64(0);
                let dl = stmt.col_str(1);
                if is_same_or_child_dir(&dl, &prefix) {
                    path_ids.push(pid);
                }
            }
        }
        if path_ids.is_empty() {
            return Ok(0);
        }

        self.conn.transaction(|conn| {
            let mut removed_thumbs = 0usize;
            let mut sel_t = conn.prepare("SELECT id_thumb FROM thumbnails WHERE id_path = ?1")?;
            let mut del_f = conn.prepare("DELETE FROM search_fts WHERE rowid = ?1")?;
            let mut del_p = conn.prepare("DELETE FROM paths WHERE id_path = ?1")?;

            for pid in &path_ids {
                sel_t.reset();
                sel_t.bind_i64(1, *pid)?;
                let mut tids = Vec::new();
                while sel_t.step()? == StepResult::Row {
                    tids.push(sel_t.col_i64(0));
                }
                for tid in tids {
                    del_f.reset();
                    del_f.bind_i64(1, tid)?;
                    del_f.execute()?;
                    removed_thumbs += 1;
                }
                del_p.reset();
                del_p.bind_i64(1, *pid)?;
                del_p.execute()?;
            }

            let mut scanned_del = Vec::new();
            {
                let mut sel_s = conn.prepare("SELECT dir_lower FROM scanned_folders")?;
                while sel_s.step()? == StepResult::Row {
                    let s = sel_s.col_str(0);
                    if is_same_or_child_dir(&s, &prefix) {
                        scanned_del.push(s);
                    }
                }
            }
            let mut del_s =
                conn.prepare("DELETE FROM scanned_folders WHERE dir_lower = ?1")?;
            for s in scanned_del {
                del_s.reset();
                del_s.bind_str(1, &s)?;
                del_s.execute()?;
            }

            Ok(removed_thumbs)
        })
    }

    /// Updates catalog paths after renaming or moving a folder on disk.
    pub fn rename_folder_tree(&mut self, old_dir: &Path, new_dir: &Path) -> Result<usize, String> {
        let old_str = old_dir.to_string_lossy().to_string();
        let new_str = new_dir.to_string_lossy().to_string();
        let old_low = normalize_dir_lower(old_dir);
        let old_trimmed = old_str.trim_end_matches(['\\', '/']);
        let new_trimmed = new_str.trim_end_matches(['\\', '/']);
        let new_trimmed_low = new_trimmed.to_ascii_lowercase();

        let mut to_update: Vec<(i64, String, String)> = Vec::new();
        {
            let mut stmt = self.conn.prepare("SELECT id_path, dir_path FROM paths")?;
            while stmt.step()? == StepResult::Row {
                let pid = stmt.col_i64(0);
                let p = stmt.col_str(1);
                if is_same_or_child_dir(&p, &old_low) {
                    let p_trimmed = p.trim_end_matches(['\\', '/']);
                    if p_trimmed.len() >= old_trimmed.len() {
                        let suffix = &p_trimmed[old_trimmed.len()..];
                        let renamed = format!("{new_trimmed}{suffix}");
                        let renamed_low = renamed.to_ascii_lowercase();
                        to_update.push((pid, renamed, renamed_low));
                    }
                }
            }
        }
        if to_update.is_empty() {
            return Ok(0);
        }

        let updated = to_update.len();
        self.conn.transaction(|conn| {
            let mut upd_p = conn.prepare(
                "UPDATE paths SET dir_path = ?1, dir_lower = ?2 WHERE id_path = ?3",
            )?;
            let mut sel_t = conn.prepare("SELECT id_thumb FROM thumbnails WHERE id_path = ?1")?;
            let mut fts_ids = Vec::new();
            for (pid, renamed, renamed_low) in &to_update {
                upd_p.reset();
                upd_p.bind_str(1, renamed)?;
                upd_p.bind_str(2, renamed_low)?;
                upd_p.bind_i64(3, *pid)?;
                upd_p.execute()?;

                sel_t.reset();
                sel_t.bind_i64(1, *pid)?;
                while sel_t.step()? == StepResult::Row {
                    fts_ids.push(sel_t.col_i64(0));
                }
            }
            for tid in fts_ids {
                Self::sync_fts_for_thumb(conn, tid)?;
            }

            let mut old_scanned = Vec::new();
            {
                let mut sel_s = conn.prepare("SELECT dir_lower FROM scanned_folders")?;
                while sel_s.step()? == StepResult::Row {
                    let s = sel_s.col_str(0);
                    if is_same_or_child_dir(&s, &old_low) {
                        old_scanned.push(s);
                    }
                }
            }
            let mut del_s =
                conn.prepare("DELETE FROM scanned_folders WHERE dir_lower = ?1")?;
            let mut ins_s =
                conn.prepare("INSERT OR IGNORE INTO scanned_folders(dir_lower) VALUES (?1)")?;
            for s in old_scanned {
                del_s.reset();
                del_s.bind_str(1, &s)?;
                del_s.execute()?;
                let s_trimmed = s.trim_end_matches(['\\', '/']);
                if s_trimmed.len() >= old_low.len() {
                    let suffix = &s_trimmed[old_low.len()..];
                    let renamed = format!("{new_trimmed_low}{suffix}");
                    ins_s.reset();
                    ins_s.bind_str(1, &renamed)?;
                    ins_s.execute()?;
                }
            }
            Ok(updated)
        })
    }

    /// Removes catalog entries whose files no longer exist on disk (optionally scoped to `scope_dir`).
    pub fn remove_orphans(&mut self, scope_dir: Option<&Path>) -> Result<usize, String> {
        let prefix = scope_dir.map(normalize_dir_lower);
        let mut orphan_ids = Vec::new();
        {
            let mut stmt = self.conn.prepare(
                "SELECT t.id_thumb, p.dir_path, t.name \
                 FROM thumbnails t JOIN paths p ON p.id_path = t.id_path",
            )?;
            while stmt.step()? == StepResult::Row {
                let tid = stmt.col_i64(0);
                let dir = stmt.col_str(1);
                if let Some(ref pref) = prefix {
                    if !is_same_or_child_dir(&dir, pref) {
                        continue;
                    }
                }
                let name = stmt.col_str(2);
                if !Path::new(&dir).join(&name).is_file() {
                    orphan_ids.push(tid);
                }
            }
        }
        if orphan_ids.is_empty() {
            return Ok(0);
        }

        self.conn.transaction(|conn| {
            let mut del_t = conn.prepare("DELETE FROM thumbnails WHERE id_thumb = ?1")?;
            let mut del_f = conn.prepare("DELETE FROM search_fts WHERE rowid = ?1")?;
            for &tid in &orphan_ids {
                del_t.reset();
                del_t.bind_i64(1, tid)?;
                del_t.execute()?;
                del_f.reset();
                del_f.bind_i64(1, tid)?;
                del_f.execute()?;
            }
            conn.exec(
                "DELETE FROM keywords \
                 WHERE NOT EXISTS (SELECT 1 FROM thumb_keywords tk WHERE tk.id_keyword = keywords.id_keyword);",
            )?;
            conn.exec(
                "DELETE FROM paths \
                 WHERE NOT EXISTS (SELECT 1 FROM thumbnails t WHERE t.id_path = paths.id_path);",
            )?;
            Ok(orphan_ids.len())
        })
    }

    pub fn folder_catalog_count(&self, dir: &Path) -> usize {
        let prefix = normalize_dir_lower(dir);
        let Ok(mut stmt) = self.conn.prepare(
            "SELECT p.dir_lower, COUNT(t.id_thumb) \
             FROM paths p JOIN thumbnails t ON t.id_path = p.id_path \
             GROUP BY p.id_path",
        ) else {
            return 0;
        };
        let mut total = 0usize;
        while let Ok(StepResult::Row) = stmt.step() {
            let dl = stmt.col_str(0);
            if is_same_or_child_dir(&dl, &prefix) {
                total += stmt.col_i64(1).max(0) as usize;
            }
        }
        total
    }

    /// Fast batch lookup of cached 120-byte binary `VisualSignature` entries for a list of paths.
    pub fn get_visual_signatures_for_paths(&self, paths: &[&Path]) -> Vec<Option<VisualSignature>> {
        let mut out = vec![None; paths.len()];
        if paths.is_empty() {
            return out;
        }
        let mut by_dir: HashMap<String, Vec<(usize, String)>> = HashMap::new();
        for (i, p) in paths.iter().enumerate() {
            let (dir, name) = Self::split_path(p);
            by_dir
                .entry(dir.trim_end_matches(['\\', '/']).to_ascii_lowercase())
                .or_default()
                .push((i, name.to_ascii_lowercase()));
        }

        for (dir_key, entries) in by_dir {
            let Ok(Some(id_path)) = Self::find_path_id(&self.conn, &dir_key) else {
                continue;
            };
            let mut map: HashMap<String, VisualSignature> = HashMap::new();
            if let Ok(mut stmt) = self.conn.prepare(
                "SELECT name_lower, visual_sig FROM thumbnails \
                 WHERE id_path = ?1 AND visual_sig IS NOT NULL",
            ) {
                if stmt.bind_i64(1, id_path).is_ok() {
                    while let Ok(StepResult::Row) = stmt.step() {
                        if let Some(blob) = stmt.col_blob(1) {
                            if let Some(sig) = decode_visual_sig(&blob) {
                                map.insert(stmt.col_str(0), sig);
                            }
                        }
                    }
                }
            }
            for (idx, name_low) in entries {
                if let Some(sig) = map.get(&name_low) {
                    out[idx] = Some(sig.clone());
                }
            }
        }
        out
    }

    /// Backfills missing visual signatures from stored thumbnail blobs and searches the catalog
    /// (scoped to Entire Database, Current Tree, or Current Folder) for visually similar images.
    pub fn find_similar_to(
        &mut self,
        target_path: &Path,
        min_similarity: f32,
        color_weight: f32,
        scope: Option<(&Path, bool)>,
        only_filetype: Option<&str>,
    ) -> Result<Vec<SimilarMatch>, String> {
        let scope_prefix = scope.map(|(d, rec)| (normalize_dir_lower(d), rec));
        let ext_filter = only_filetype.map(|s| s.to_ascii_uppercase());
        let target_id = self.find_thumb_id(target_path)?;

        // Backfill missing signatures in scope (plus target itself) in parallel from the packfile
        let mut to_backfill: Vec<(i64, u64, u32, String)> = Vec::new();
        {
            let mut stmt = self.conn.prepare(
                "SELECT t.id_thumb, p.dir_path, t.blob_offset, t.blob_len, t.blob_fmt \
                 FROM thumbnails t JOIN paths p ON p.id_path = t.id_path \
                 WHERE t.visual_sig IS NULL AND t.blob_len > 0",
            )?;
            while stmt.step()? == StepResult::Row {
                let tid = stmt.col_i64(0);
                let dir = stmt.col_str(1);
                let is_target = Some(tid) == target_id;
                if !is_target {
                    if let Some((ref pref, recursive)) = scope_prefix {
                        if !matches_scope_dir(&dir, pref, recursive) {
                            continue;
                        }
                    }
                }
                to_backfill.push((
                    tid,
                    stmt.col_i64(2).max(0) as u64,
                    stmt.col_i64(3).max(0) as u32,
                    stmt.col_str(4),
                ));
            }
        }

        if !to_backfill.is_empty() {
            let pack = self.pack_handle.clone();
            let computed: Vec<(i64, [u8; 120])> = to_backfill
                .par_iter()
                .filter_map(|(tid, off, len, fmt)| {
                    let bytes = pack.read_raw_at(*off, *len)?;
                    let img = decoder::decode_thumbnail_blob(&bytes, fmt)?;
                    let sig = VisualSignature::from_image(&img);
                    let enc = encode_visual_sig(&sig)?;
                    Some((*tid, enc))
                })
                .collect();
            if !computed.is_empty() {
                self.conn.transaction(|conn| {
                    let mut upd =
                        conn.prepare("UPDATE thumbnails SET visual_sig = ?1 WHERE id_thumb = ?2")?;
                    for (tid, enc) in &computed {
                        upd.reset();
                        upd.bind_blob(1, enc)?;
                        upd.bind_i64(2, *tid)?;
                        upd.execute()?;
                    }
                    Ok(())
                })?;
            }
        }

        let target_sig = target_id
            .and_then(|id| {
                let mut stmt = self
                    .conn
                    .prepare("SELECT visual_sig FROM thumbnails WHERE id_thumb = ?1")
                    .ok()?;
                stmt.bind_i64(1, id).ok()?;
                if stmt.step().ok()? == StepResult::Row {
                    stmt.col_blob(0).as_deref().and_then(decode_visual_sig)
                } else {
                    None
                }
            })
            .ok_or_else(|| "Selected file has no indexed thumbnail signature yet.".to_string())?;

        // Load compact 120-byte signatures for in-scope candidates in one pass
        let mut candidates: Vec<(bool, String, String, VisualSignature)> = Vec::new();
        {
            let mut stmt = self.conn.prepare(
                "SELECT t.id_thumb, p.dir_path, t.name, t.filetype, t.visual_sig \
                 FROM thumbnails t JOIN paths p ON p.id_path = t.id_path \
                 WHERE t.visual_sig IS NOT NULL",
            )?;
            while stmt.step()? == StepResult::Row {
                let tid = stmt.col_i64(0);
                let dir = stmt.col_str(1);
                let is_target = Some(tid) == target_id;
                if !is_target {
                    if let Some((ref pref, recursive)) = scope_prefix {
                        if !matches_scope_dir(&dir, pref, recursive) {
                            continue;
                        }
                    }
                    if let Some(ref ext) = ext_filter {
                        if !stmt.col_str(3).eq_ignore_ascii_case(ext) {
                            continue;
                        }
                    }
                }
                if let Some(sig) = stmt.col_blob(4).as_deref().and_then(decode_visual_sig) {
                    candidates.push((is_target, dir, stmt.col_str(2), sig));
                }
            }
        }

        let score_one = |(is_target, dir, name, sig): &(bool, String, String, VisualSignature)| -> Option<SimilarMatch> {
            let sim = if *is_target {
                1.0
            } else {
                similarity::similarity_score(&target_sig, sig, color_weight)
            };
            if sim >= min_similarity || *is_target {
                let p = PathBuf::from(dir).join(name);
                if p.is_file() {
                    return Some(SimilarMatch {
                        path: p,
                        similarity: sim,
                    });
                }
            }
            None
        };

        let mut matches: Vec<SimilarMatch> = if candidates.len() >= 512 {
            candidates.par_iter().filter_map(score_one).collect()
        } else {
            candidates.iter().filter_map(score_one).collect()
        };

        matches.sort_by(|a, b| {
            b.similarity
                .partial_cmp(&a.similarity)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        Ok(matches)
    }

    /// Scans MD5 content hashes across the catalog database (Entire Database, Current Tree, or Current Folder)
    /// and returns all duplicate groups (2+ existing files with identical MD5).
    pub fn find_hash_duplicates(
        &mut self,
        scope: Option<(&Path, bool)>,
    ) -> Result<(Vec<DuplicateGroup>, usize), String> {
        let scope_prefix = scope.map(|(d, rec)| (normalize_dir_lower(d), rec));
        let mut scanned = 0usize;

        // Group live in-scope files by exact on-disk byte size first (1 metadata syscall per file):
        // files with a unique byte length cannot be exact duplicates and never need full MD5 I/O.
        let mut by_size: HashMap<u64, Vec<(i64, PathBuf, String)>> = HashMap::new();
        {
            let mut stmt = self.conn.prepare(
                "SELECT t.id_thumb, p.dir_path, t.name, t.md5 \
                 FROM thumbnails t JOIN paths p ON p.id_path = t.id_path",
            )?;
            while stmt.step()? == StepResult::Row {
                let tid = stmt.col_i64(0);
                let dir = stmt.col_str(1);
                if let Some((ref pref, recursive)) = scope_prefix {
                    if !matches_scope_dir(&dir, pref, recursive) {
                        continue;
                    }
                }
                let full_path = PathBuf::from(dir).join(stmt.col_str(2));
                let Ok(md) = std::fs::metadata(&full_path) else {
                    continue;
                };
                if !md.is_file() {
                    continue;
                }
                scanned += 1;
                by_size
                    .entry(md.len())
                    .or_default()
                    .push((tid, full_path, stmt.col_str(3)));
            }
        }

        // Backfill missing MD5s ONLY for files that share their exact byte size with >= 1 other file
        let mut to_hash: Vec<(i64, PathBuf)> = Vec::new();
        for bucket in by_size.values() {
            if bucket.len() < 2 {
                continue;
            }
            for (tid, path, md5) in bucket {
                if md5.is_empty() {
                    to_hash.push((*tid, path.clone()));
                }
            }
        }

        if !to_hash.is_empty() {
            let computed: Vec<(i64, Option<String>)> = if to_hash.len() >= 4 {
                to_hash
                    .par_iter()
                    .map(|(tid, p)| (*tid, similarity::md5_file(p).ok()))
                    .collect()
            } else {
                to_hash
                    .iter()
                    .map(|(tid, p)| (*tid, similarity::md5_file(p).ok()))
                    .collect()
            };
            let mut new_hashes: HashMap<i64, String> = HashMap::with_capacity(computed.len());
            for (tid, hash_opt) in computed {
                if let Some(hash) = hash_opt {
                    new_hashes.insert(tid, hash);
                }
            }
            if !new_hashes.is_empty() {
                self.conn.transaction(|conn| {
                    let mut upd =
                        conn.prepare("UPDATE thumbnails SET md5 = ?1 WHERE id_thumb = ?2")?;
                    for (&tid, hash) in &new_hashes {
                        upd.reset();
                        upd.bind_str(1, hash)?;
                        upd.bind_i64(2, tid)?;
                        upd.execute()?;
                    }
                    Ok(())
                })?;
                for bucket in by_size.values_mut() {
                    if bucket.len() < 2 {
                        continue;
                    }
                    for (tid, _, md5) in bucket.iter_mut() {
                        if md5.is_empty() {
                            if let Some(h) = new_hashes.get(tid) {
                                *md5 = h.clone();
                            }
                        }
                    }
                }
            }
        }

        let mut by_hash: BTreeMap<String, (u64, Vec<PathBuf>)> = BTreeMap::new();
        for (size, bucket) in by_size {
            if bucket.len() < 2 {
                continue;
            }
            for (_, p, md5) in bucket {
                if md5.is_empty() {
                    continue;
                }
                let entry = by_hash.entry(md5).or_insert_with(|| (size, Vec::new()));
                entry.1.push(p);
            }
        }

        let mut groups = Vec::new();
        for (md5, (size, mut paths)) in by_hash {
            if paths.len() > 1 {
                paths.sort();
                groups.push(DuplicateGroup {
                    group_index: 0,
                    md5,
                    file_size: size,
                    paths,
                });
            }
        }
        groups.sort_by(|a, b| {
            (b.file_size * b.paths.len() as u64).cmp(&(a.file_size * a.paths.len() as u64))
        });
        for (i, g) in groups.iter_mut().enumerate() {
            g.group_index = i + 1;
        }
        Ok((groups, scanned))
    }

    pub fn stats(&self) -> CatalogStats {
        let count_query = |sql: &str| -> usize {
            self.conn
                .prepare(sql)
                .and_then(|mut s| {
                    if s.step()? == StepResult::Row {
                        Ok(s.col_i64(0).max(0) as usize)
                    } else {
                        Ok(0)
                    }
                })
                .unwrap_or(0)
        };
        CatalogStats {
            total_thumbnails: count_query("SELECT COUNT(*) FROM thumbnails"),
            total_keywords: count_query("SELECT COUNT(DISTINCT id_keyword) FROM thumb_keywords"),
            total_folders: count_query("SELECT COUNT(*) FROM paths"),
            total_galleries: count_query("SELECT COUNT(*) FROM galleries"),
            db_size_bytes: self.db_file_size(),
        }
    }

    // -----------------------------------------------------------------------
    // Seamless One-Time Migrations (v1 `TCDB0001` & Legacy JSON+`thumb_cache`)
    // -----------------------------------------------------------------------

    fn migrate_v1_tcdb(&mut self, v1_path: &Path) -> Result<usize, String> {
        let mut v1_file =
            File::open(v1_path).map_err(|e| format!("Failed opening v1 DB for migration: {e}"))?;
        let mut hdr = [0u8; 16];
        v1_file
            .read_exact(&mut hdr)
            .map_err(|e| format!("Failed reading v1 header: {e}"))?;
        if &hdr[0..8] != TCDB_V1_MAGIC {
            return Err("Invalid v1 header magic".to_string());
        }
        let index_offset = u64::from_le_bytes(hdr[8..16].try_into().unwrap());
        let legacy = read_v1_index_at(&mut v1_file, index_offset)?;
        self.import_legacy_db(&legacy, |t| {
            if t.blob_offset >= TCDB_V1_HEADER_LEN && t.blob_len > 0 {
                let mut buf = vec![0u8; t.blob_len as usize];
                if read_exact_at(&v1_file, &mut buf, t.blob_offset).is_ok() {
                    let fmt = if t.blob_fmt.is_empty() {
                        "png".to_string()
                    } else {
                        t.blob_fmt.clone()
                    };
                    return Some((buf, fmt));
                }
            }
            None
        })
    }

    fn migrate_legacy_json(
        &mut self,
        legacy_json: &Path,
        legacy_cache: &Path,
    ) -> Result<usize, String> {
        let raw = std::fs::read_to_string(legacy_json).map_err(|e| e.to_string())?;
        let legacy: LegacyStoredDb = serde_json::from_str(&raw).map_err(|e| e.to_string())?;
        self.import_legacy_db(&legacy, |t| {
            let png_path = legacy_cache.join(format!("t_{}.png", t.id_thumb));
            let bytes = std::fs::read(&png_path).ok()?;
            if bytes.is_empty() {
                None
            } else {
                Some((bytes, "png".to_string()))
            }
        })
    }

    fn import_legacy_db<F>(&mut self, legacy: &LegacyStoredDb, mut load_blob: F) -> Result<usize, String>
    where
        F: FnMut(&LegacyStoredThumb) -> Option<(Vec<u8>, String)>,
    {
        // Stream all legacy blobs into the new packfile first
        let mut migrated_blobs: HashMap<i64, (u64, u32, String)> =
            HashMap::with_capacity(legacy.thumbnails.len());
        for (&old_tid, t) in &legacy.thumbnails {
            if let Some((bytes, fmt)) = load_blob(t) {
                if let Ok((off, len)) = self.append_blob(&bytes) {
                    migrated_blobs.insert(old_tid, (off, len, fmt));
                }
            }
        }
        let _ = self.pack_writer.flush();

        let total = legacy.thumbnails.len();
        self.conn.transaction(|conn| {
            let mut path_id_map: HashMap<i64, i64> = HashMap::with_capacity(legacy.paths.len());
            for (&old_pid, dir) in &legacy.paths {
                let new_pid = Self::get_or_create_path_id(conn, dir)?;
                path_id_map.insert(old_pid, new_pid);
            }

            let mut kw_id_map: HashMap<i64, i64> = HashMap::with_capacity(legacy.keywords.len());
            for (&old_kid, kw) in &legacy.keywords {
                if let Some(new_kid) = Self::get_or_create_keyword_id(conn, kw)? {
                    kw_id_map.insert(old_kid, new_kid);
                }
            }

            let mut thumb_id_map: HashMap<i64, i64> =
                HashMap::with_capacity(legacy.thumbnails.len());
            {
                let mut ins_t = conn.prepare(
                    "INSERT OR REPLACE INTO thumbnails( \
                        id_path, name, name_lower, filetype, file_mtime_secs, file_time_iso, \
                        thumbnail_time_iso, file_length, width, height, color_depth, page_count, \
                        rating, annotation, metadata_json, md5, visual_sig, blob_offset, blob_len, blob_fmt \
                     ) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19,?20)",
                )?;
                for (&old_tid, t) in &legacy.thumbnails {
                    let Some(&new_pid) = path_id_map.get(&t.id_path) else {
                        continue;
                    };
                    let name_lower = t.name.to_ascii_lowercase();
                    let mtime_secs = parse_iso_to_epoch(&t.file_time_iso);
                    let meta_json = if t.metadata.is_empty() {
                        String::new()
                    } else {
                        serde_json::to_string(&t.metadata).unwrap_or_default()
                    };
                    let sig_bytes = t.visual_sig.as_ref().and_then(encode_visual_sig);
                    let (b_off, b_len, b_fmt) = migrated_blobs
                        .get(&old_tid)
                        .cloned()
                        .unwrap_or((0, 0, String::new()));

                    ins_t.reset();
                    ins_t.bind_i64(1, new_pid)?;
                    ins_t.bind_str(2, &t.name)?;
                    ins_t.bind_str(3, &name_lower)?;
                    ins_t.bind_str(4, &t.filetype)?;
                    ins_t.bind_i64(5, mtime_secs)?;
                    ins_t.bind_str(6, &t.file_time_iso)?;
                    ins_t.bind_str(7, &t.thumbnail_time_iso)?;
                    ins_t.bind_i64(8, t.filelength as i64)?;
                    ins_t.bind_i64(9, t.width as i64)?;
                    ins_t.bind_i64(10, t.height as i64)?;
                    ins_t.bind_i64(11, t.colordepth as i64)?;
                    ins_t.bind_i64(12, t.page_count.max(1) as i64)?;
                    ins_t.bind_i64(13, t.rating.min(5) as i64)?;
                    ins_t.bind_str(14, &t.annotation)?;
                    ins_t.bind_str(15, &meta_json)?;
                    ins_t.bind_str(16, &t.md5)?;
                    if let Some(ref sb) = sig_bytes {
                        ins_t.bind_blob(17, sb)?;
                    } else {
                        ins_t.bind_null(17)?;
                    }
                    ins_t.bind_i64(18, b_off as i64)?;
                    ins_t.bind_i64(19, b_len as i64)?;
                    ins_t.bind_str(20, &b_fmt)?;
                    ins_t.execute()?;
                    thumb_id_map.insert(old_tid, conn.last_insert_rowid());
                }
            }

            {
                let mut ins_tk = conn.prepare(
                    "INSERT OR IGNORE INTO thumb_keywords(id_keyword, id_thumb) VALUES (?1, ?2)",
                )?;
                for &(old_kid, old_tid) in &legacy.thumb_keywords {
                    if let (Some(&new_kid), Some(&new_tid)) =
                        (kw_id_map.get(&old_kid), thumb_id_map.get(&old_tid))
                    {
                        ins_tk.reset();
                        ins_tk.bind_i64(1, new_kid)?;
                        ins_tk.bind_i64(2, new_tid)?;
                        ins_tk.execute()?;
                    }
                }
            }

            for (&old_gid, gname) in &legacy.galleries {
                let clean = gname.trim();
                if clean.is_empty() {
                    continue;
                }
                let gkey = clean.to_ascii_lowercase();
                let mut ins_g = conn.prepare(
                    "INSERT OR IGNORE INTO galleries(name, name_lower) VALUES (?1, ?2)",
                )?;
                ins_g.bind_str(1, clean)?;
                ins_g.bind_str(2, &gkey)?;
                ins_g.execute()?;
                drop(ins_g);

                let mut sel_g =
                    conn.prepare("SELECT id_gallery FROM galleries WHERE name_lower = ?1")?;
                sel_g.bind_str(1, &gkey)?;
                if sel_g.step()? == StepResult::Row {
                    let new_gid = sel_g.col_i64(0);
                    drop(sel_g);
                    if let Some(old_tids) = legacy.thumb_galleries.get(&old_gid) {
                        let mut ins_tg = conn.prepare(
                            "INSERT OR IGNORE INTO thumb_galleries(id_gallery, id_thumb, position) \
                             VALUES (?1, ?2, ?3)",
                        )?;
                        for (pos, old_tid) in old_tids.iter().enumerate() {
                            if let Some(&new_tid) = thumb_id_map.get(old_tid) {
                                ins_tg.reset();
                                ins_tg.bind_i64(1, new_gid)?;
                                ins_tg.bind_i64(2, new_tid)?;
                                ins_tg.bind_i64(3, pos as i64)?;
                                ins_tg.execute()?;
                            }
                        }
                    }
                }
            }

            {
                let mut ins_sf =
                    conn.prepare("INSERT OR IGNORE INTO scanned_folders(dir_lower) VALUES (?1)")?;
                for sf in &legacy.scanned_folders {
                    if !sf.is_empty() {
                        ins_sf.reset();
                        ins_sf.bind_str(1, sf)?;
                        ins_sf.execute()?;
                    }
                }
            }

            {
                let mut ins_us = conn.prepare(
                    "INSERT OR REPLACE INTO user_settings(key, value) VALUES (?1, ?2)",
                )?;
                for (k, v) in &legacy.user_settings {
                    ins_us.reset();
                    ins_us.bind_str(1, k)?;
                    ins_us.bind_str(2, v)?;
                    ins_us.execute()?;
                }
            }

            // Populate FTS5 index for every migrated thumbnail in bulk
            for &new_tid in thumb_id_map.values() {
                Self::sync_fts_for_thumb(conn, new_tid)?;
            }

            Ok(total)
        })
    }
}

// ---------------------------------------------------------------------------
// Schema, PRAGMAs, Packfile I/O, and Helpers
// ---------------------------------------------------------------------------

fn configure_pragmas(conn: &SqliteConn) -> Result<(), String> {
    conn.exec(
        "PRAGMA journal_mode = WAL;\
         PRAGMA synchronous = NORMAL;\
         PRAGMA temp_store = MEMORY;\
         PRAGMA cache_size = -32768;\
         PRAGMA mmap_size = 268435456;\
         PRAGMA foreign_keys = ON;",
    )
}

fn init_schema(conn: &SqliteConn) -> Result<(), String> {
    conn.exec(
        "CREATE TABLE IF NOT EXISTS paths (\
            id_path    INTEGER PRIMARY KEY,\
            dir_path   TEXT NOT NULL,\
            dir_lower  TEXT NOT NULL UNIQUE\
        );\
        CREATE TABLE IF NOT EXISTS thumbnails (\
            id_thumb           INTEGER PRIMARY KEY,\
            id_path            INTEGER NOT NULL REFERENCES paths(id_path) ON DELETE CASCADE,\
            name               TEXT NOT NULL,\
            name_lower         TEXT NOT NULL,\
            filetype           TEXT NOT NULL,\
            file_mtime_secs    INTEGER NOT NULL DEFAULT 0,\
            file_time_iso      TEXT NOT NULL DEFAULT '',\
            thumbnail_time_iso TEXT NOT NULL DEFAULT '',\
            file_length        INTEGER NOT NULL DEFAULT 0,\
            width              INTEGER NOT NULL DEFAULT 0,\
            height             INTEGER NOT NULL DEFAULT 0,\
            color_depth        INTEGER NOT NULL DEFAULT 0,\
            page_count         INTEGER NOT NULL DEFAULT 1,\
            rating             INTEGER NOT NULL DEFAULT 0,\
            annotation         TEXT NOT NULL DEFAULT '',\
            metadata_json      TEXT NOT NULL DEFAULT '',\
            md5                TEXT NOT NULL DEFAULT '',\
            visual_sig         BLOB,\
            blob_offset        INTEGER NOT NULL DEFAULT 0,\
            blob_len           INTEGER NOT NULL DEFAULT 0,\
            blob_fmt           TEXT NOT NULL DEFAULT '',\
            UNIQUE(id_path, name_lower)\
        );\
        CREATE INDEX IF NOT EXISTS idx_thumbs_path_name ON thumbnails(id_path, name_lower);\
        CREATE INDEX IF NOT EXISTS idx_thumbs_size_md5  ON thumbnails(file_length, md5) WHERE md5 != '';\
        CREATE INDEX IF NOT EXISTS idx_thumbs_md5       ON thumbnails(md5) WHERE md5 != '';\
        CREATE TABLE IF NOT EXISTS keywords (\
            id_keyword INTEGER PRIMARY KEY,\
            keyword    TEXT NOT NULL,\
            kw_lower   TEXT NOT NULL UNIQUE\
        );\
        CREATE TABLE IF NOT EXISTS thumb_keywords (\
            id_keyword INTEGER NOT NULL REFERENCES keywords(id_keyword) ON DELETE CASCADE,\
            id_thumb   INTEGER NOT NULL REFERENCES thumbnails(id_thumb) ON DELETE CASCADE,\
            PRIMARY KEY (id_keyword, id_thumb)\
        ) WITHOUT ROWID;\
        CREATE INDEX IF NOT EXISTS idx_tk_thumb ON thumb_keywords(id_thumb, id_keyword);\
        CREATE TABLE IF NOT EXISTS galleries (\
            id_gallery INTEGER PRIMARY KEY,\
            name       TEXT NOT NULL,\
            name_lower TEXT NOT NULL UNIQUE\
        );\
        CREATE TABLE IF NOT EXISTS thumb_galleries (\
            id_gallery INTEGER NOT NULL REFERENCES galleries(id_gallery) ON DELETE CASCADE,\
            id_thumb   INTEGER NOT NULL REFERENCES thumbnails(id_thumb) ON DELETE CASCADE,\
            position   INTEGER NOT NULL DEFAULT 0,\
            PRIMARY KEY (id_gallery, id_thumb)\
        ) WITHOUT ROWID;\
        CREATE INDEX IF NOT EXISTS idx_tg_gal_pos ON thumb_galleries(id_gallery, position);\
        CREATE INDEX IF NOT EXISTS idx_tg_thumb   ON thumb_galleries(id_thumb);\
        CREATE TABLE IF NOT EXISTS scanned_folders (\
            dir_lower TEXT PRIMARY KEY\
        ) WITHOUT ROWID;\
        CREATE TABLE IF NOT EXISTS user_settings (\
            key   TEXT PRIMARY KEY,\
            value TEXT NOT NULL\
        ) WITHOUT ROWID;\
        CREATE VIRTUAL TABLE IF NOT EXISTS search_fts USING fts5(\
            name,\
            filetype,\
            keywords,\
            annotation,\
            dir_path,\
            tokenize='trigram'\
        );",
    )
}

fn open_or_init_pack(pack_path: &Path) -> Result<(File, u64, File), String> {
    let mut needs_init = true;
    if pack_path.is_file() {
        if let Ok(mut f) = File::open(pack_path) {
            let mut hdr = [0u8; 8];
            if f.read_exact(&mut hdr).is_ok() && &hdr == PACK_MAGIC {
                needs_init = false;
            }
        }
    }

    let mut writer = if needs_init {
        let mut f = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(pack_path)
            .map_err(|e| format!("Failed creating packfile {}: {e}", pack_path.display()))?;
        f.write_all(PACK_MAGIC)
            .map_err(|e| format!("Pack header write failed: {e}"))?;
        f.flush().map_err(|e| format!("Pack flush failed: {e}"))?;
        f
    } else {
        OpenOptions::new()
            .read(true)
            .write(true)
            .open(pack_path)
            .map_err(|e| format!("Failed opening packfile {}: {e}", pack_path.display()))?
    };

    let cursor = writer
        .seek(SeekFrom::End(0))
        .unwrap_or(PACK_HEADER_LEN)
        .max(PACK_HEADER_LEN);
    let reader = OpenOptions::new()
        .read(true)
        .open(pack_path)
        .map_err(|e| format!("Failed opening pack reader {}: {e}", pack_path.display()))?;

    Ok((writer, cursor, reader))
}

fn encode_visual_sig(sig: &VisualSignature) -> Option<[u8; 120]> {
    if !sig.is_valid() {
        return None;
    }
    let mut out = [0u8; 120];
    out[0..8].copy_from_slice(&sig.dhash.to_le_bytes());
    out[8..72].copy_from_slice(&sig.luma_8x8);
    out[72..120].copy_from_slice(&sig.color_4x4);
    Some(out)
}

fn decode_visual_sig(bytes: &[u8]) -> Option<VisualSignature> {
    if bytes.len() != 120 {
        return None;
    }
    let dhash = u64::from_le_bytes(bytes[0..8].try_into().ok()?);
    Some(VisualSignature {
        dhash,
        luma_8x8: bytes[8..72].to_vec(),
        color_4x4: bytes[72..120].to_vec(),
    })
}

/// A parsed search token: unquoted words match independently as keywords, while
/// `"quoted phrases"` match verbatim as a contiguous substring. Prefix `-` excludes matches.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchToken {
    pub negated: bool,
    pub quoted: bool,
    pub text: String,
}

/// Parses a search query into individual keyword tokens and `"verbatim quoted phrases"`.
pub fn parse_search_tokens(query: &str) -> Vec<SearchToken> {
    let mut out = Vec::new();
    let chars: Vec<char> = query.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        while i < chars.len() && (chars[i].is_whitespace() || chars[i] == ',' || chars[i] == ';') {
            i += 1;
        }
        if i >= chars.len() {
            break;
        }
        let mut negated = false;
        if chars[i] == '-'
            && i + 1 < chars.len()
            && !chars[i + 1].is_whitespace()
            && chars[i + 1] != ','
            && chars[i + 1] != ';'
        {
            negated = true;
            i += 1;
        }
        let mut tok = String::new();
        let quoted = if i < chars.len() && chars[i] == '"' {
            i += 1;
            while i < chars.len() && chars[i] != '"' {
                tok.push(chars[i]);
                i += 1;
            }
            if i < chars.len() && chars[i] == '"' {
                i += 1;
            }
            true
        } else {
            while i < chars.len()
                && !chars[i].is_whitespace()
                && chars[i] != ','
                && chars[i] != ';'
                && chars[i] != '"'
            {
                tok.push(chars[i]);
                i += 1;
            }
            false
        };
        let trimmed = tok.trim();
        if !trimmed.is_empty() && (quoted || !trimmed.eq_ignore_ascii_case("AND")) {
            out.push(SearchToken {
                negated,
                quoted,
                text: trimmed.to_string(),
            });
        }
    }
    out
}

fn parse_iso_to_epoch(iso: &str) -> i64 {
    use chrono::TimeZone;
    chrono::NaiveDateTime::parse_from_str(iso.trim(), "%Y-%m-%d %H:%M:%S")
        .ok()
        .and_then(|ndt| chrono::Local.from_local_datetime(&ndt).earliest())
        .map(|dt| dt.timestamp())
        .unwrap_or(0)
}

fn read_v1_index_at(file: &mut File, index_offset: u64) -> Result<LegacyStoredDb, String> {
    file.seek(SeekFrom::Start(index_offset))
        .map_err(|e| e.to_string())?;
    let mut len_buf = [0u8; 4];
    file.read_exact(&mut len_buf).map_err(|e| e.to_string())?;
    let comp_len = u32::from_le_bytes(len_buf) as usize;
    let mut comp = vec![0u8; comp_len];
    file.read_exact(&mut comp).map_err(|e| e.to_string())?;
    let mut dec = ZlibDecoder::new(&comp[..]);
    let mut json = Vec::new();
    dec.read_to_end(&mut json).map_err(|e| e.to_string())?;
    serde_json::from_slice::<LegacyStoredDb>(&json).map_err(|e| e.to_string())
}

fn read_exact_at(file: &File, mut buf: &mut [u8], mut offset: u64) -> std::io::Result<()> {
    #[cfg(windows)]
    {
        use std::os::windows::fs::FileExt;
        while !buf.is_empty() {
            match file.seek_read(buf, offset) {
                Ok(0) => {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::UnexpectedEof,
                        "unexpected EOF reading pack blob",
                    ));
                }
                Ok(n) => {
                    buf = &mut buf[n..];
                    offset += n as u64;
                }
                Err(ref e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::FileExt;
        file.read_exact_at(buf, offset)
    }
    #[cfg(not(any(windows, unix)))]
    {
        let mut cloned = file.try_clone()?;
        cloned.seek(SeekFrom::Start(offset))?;
        cloned.read_exact(buf)
    }
}

fn open_null_placeholder(pack_path: &Path) -> Result<File, String> {
    #[cfg(windows)]
    if let Ok(f) = OpenOptions::new().read(true).open("NUL") {
        return Ok(f);
    }
    #[cfg(unix)]
    if let Ok(f) = OpenOptions::new().read(true).open("/dev/null") {
        return Ok(f);
    }
    let lock_path = suffix_path(pack_path, ".lock");
    OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(true)
        .open(&lock_path)
        .map_err(|e| e.to_string())
}

pub fn normalize_dir_key(dir: &Path) -> String {
    normalize_dir_lower(dir)
}

fn normalize_dir_lower(dir: &Path) -> String {
    dir.to_string_lossy()
        .trim_end_matches(['\\', '/'])
        .to_ascii_lowercase()
}

fn is_same_or_child_dir(candidate: &str, prefix_lower: &str) -> bool {
    let c = candidate
        .trim_end_matches(['\\', '/'])
        .to_ascii_lowercase();
    if c == prefix_lower {
        return true;
    }
    if let Some(rest) = c.strip_prefix(prefix_lower) {
        rest.starts_with('\\') || rest.starts_with('/')
    } else {
        false
    }
}

fn matches_scope_dir(candidate: &str, prefix_lower: &str, recursive: bool) -> bool {
    if recursive {
        is_same_or_child_dir(candidate, prefix_lower)
    } else {
        candidate
            .trim_end_matches(['\\', '/'])
            .to_ascii_lowercase()
            == prefix_lower
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::write::ZlibEncoder;
    use flate2::Compression;

    #[test]
    fn tcdb_roundtrip_and_compact() {
        let dir = std::env::temp_dir().join(format!("tcdb_sql_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("thumbcraft.tcdb");
        let sample_file = dir.join("sample.cdr");
        std::fs::write(&sample_file, b"live cdr file").unwrap();

        {
            let mut db = CatalogDb::open(&db_path).unwrap();
            let blob = vec![0x52, 0x49, 0x46, 0x46, 1, 2, 3, 4, 5, 6];
            db.upsert_thumbnail_batch(
                &sample_file,
                "CDR",
                "2026-01-01 00:00:00",
                1234,
                200,
                150,
                24,
                1,
                &["vector".to_string(), "badge".to_string()],
                &BTreeMap::new(),
                Some((&blob, "webp")),
                "abcdef0123456789abcdef0123456789",
                None,
            )
            .unwrap();
            db.flush().unwrap();
        }

        // Reopen and verify blob + keywords + lazy pack read + compaction
        {
            let mut db = CatalogDb::open(&db_path).unwrap();
            let rec = db.get_by_path(&sample_file).unwrap().expect("record");
            assert_eq!(rec.thumb_fmt, "webp");
            assert_eq!(
                rec.thumb_blob.as_deref(),
                Some(&[0x52, 0x49, 0x46, 0x46, 1, 2, 3, 4, 5, 6][..])
            );
            assert_eq!(rec.keywords, vec!["badge".to_string(), "vector".to_string()]);

            // Verify batch folder meta + lock-free pack handle
            let folder_map = db.get_folder_cached_meta(&dir).unwrap();
            let entry = folder_map.get("sample.cdr").expect("folder meta");
            let loc = entry.blob_loc.as_ref().expect("blob loc");
            assert_eq!(
                db.pack_handle().read_blob(loc).as_deref(),
                Some(&[0x52, 0x49, 0x46, 0x46, 1, 2, 3, 4, 5, 6][..])
            );

            let (before, after) = db.compact().unwrap();
            assert!(before > 0 && after > 0);
            // Old BlobLoc with stale pack_epoch must safely return None after compaction
            assert!(db.pack_handle().read_blob(loc).is_none());

            let rec2 = db
                .get_by_path(&sample_file)
                .unwrap()
                .expect("record after compact");
            assert_eq!(rec2.thumb_blob, rec.thumb_blob);
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn compact_removes_only_dangling_thumbnails_and_unused_keywords() {
        let dir =
            std::env::temp_dir().join(format!("tcdb_sql_compact_dangling_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let sub_live = dir.join("live");
        let sub_dead = dir.join("dead");
        std::fs::create_dir_all(&sub_live).unwrap();
        std::fs::create_dir_all(&sub_dead).unwrap();

        let keep_file = sub_live.join("keep.png");
        let deleted_file = sub_dead.join("deleted.png");
        std::fs::write(&keep_file, b"keep").unwrap();
        std::fs::write(&deleted_file, b"delete me").unwrap();

        let db_path = dir.join("thumbcraft.tcdb");
        let mut db = CatalogDb::open(&db_path).unwrap();
        let blob_keep = vec![1u8, 2, 3, 4, 5, 6, 7, 8];
        let blob_del = vec![9u8; 64 * 1024];

        db.upsert_thumbnail_batch(
            &keep_file,
            "PNG",
            "2026-01-01 00:00:00",
            4,
            100,
            100,
            24,
            1,
            &["shared".to_string(), "keep_only".to_string()],
            &BTreeMap::new(),
            Some((&blob_keep, "webp")),
            "11111111111111111111111111111111",
            None,
        )
        .unwrap();
        db.upsert_thumbnail_batch(
            &deleted_file,
            "PNG",
            "2026-01-01 00:00:00",
            9,
            100,
            100,
            24,
            1,
            &["shared".to_string(), "orphan_only".to_string()],
            &BTreeMap::new(),
            Some((&blob_del, "webp")),
            "22222222222222222222222222222222",
            None,
        )
        .unwrap();
        db.create_gallery("TestGal").unwrap();
        db.add_path_to_gallery("TestGal", &keep_file).unwrap();
        db.add_path_to_gallery("TestGal", &deleted_file).unwrap();
        db.flush().unwrap();

        // Simulate low-latency delete: remove file from disk WITHOUT touching the database
        std::fs::remove_file(&deleted_file).unwrap();

        let rep = db.compact_with_report().unwrap();
        assert_eq!(rep.removed_thumbs, 1, "should remove only 1 dangling thumbnail");
        assert_eq!(rep.removed_keywords, 1, "should remove only 'orphan_only' keyword");
        assert_eq!(rep.removed_paths, 1, "should remove only the empty 'dead' folder record");
        assert!(
            rep.bytes_after < rep.bytes_before,
            "compacted DB+pack should reclaim dead blob space ({} -> {})",
            rep.bytes_before,
            rep.bytes_after
        );

        let kept = db
            .get_by_path(&keep_file)
            .unwrap()
            .expect("live file must remain");
        assert_eq!(kept.thumb_blob.as_deref(), Some(blob_keep.as_slice()));
        assert_eq!(
            kept.keywords,
            vec!["keep_only".to_string(), "shared".to_string()]
        );
        assert!(db.get_by_path(&deleted_file).unwrap().is_none());

        // Verify raw SQLite keywords table contains ONLY linked keywords
        let mut all_kws = Vec::new();
        {
            let mut stmt = db.conn.prepare("SELECT keyword FROM keywords").unwrap();
            while stmt.step().unwrap() == StepResult::Row {
                all_kws.push(stmt.col_str(0));
            }
        }
        assert_eq!(all_kws.len(), 2);
        assert!(all_kws.contains(&"shared".to_string()));
        assert!(all_kws.contains(&"keep_only".to_string()));
        assert!(!all_kws.contains(&"orphan_only".to_string()));

        // Gallery should keep only the live file
        let gal_paths = db.get_gallery_paths("TestGal").unwrap();
        assert_eq!(gal_paths, vec![keep_file]);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn fts5_trigram_search_supports_substrings_multiword_and_negation() {
        let dir = std::env::temp_dir().join(format!("tcdb_sql_fts5_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let sub_a = dir.join("landscapes");
        let sub_b = dir.join("logos");
        std::fs::create_dir_all(&sub_a).unwrap();
        std::fs::create_dir_all(&sub_b).unwrap();

        let f1 = sub_a.join("07_Sunset_Landscape.png");
        let f2 = sub_a.join("08_Sunset_Draft.png");
        let f3 = sub_b.join("3d_Emblem.cdr");
        std::fs::write(&f1, b"a").unwrap();
        std::fs::write(&f2, b"b").unwrap();
        std::fs::write(&f3, b"c").unwrap();

        let mut db = CatalogDb::open(&dir.join("thumbcraft.tcdb")).unwrap();
        let blob = vec![1u8, 2, 3, 4];
        db.upsert_thumbnails_tx(&[
            UpsertThumbInput {
                full_path: &f1,
                filetype: "PNG",
                file_mtime_secs: 1000,
                file_time_iso: "2026-01-01 00:00:00",
                file_length: 1,
                width: 640,
                height: 480,
                color_depth: 24,
                page_count: 1,
                extracted_keywords: &["nature".into(), "golden_hour".into()],
                metadata: &BTreeMap::new(),
                thumb_blob: Some((&blob, "webp")),
                md5: "aaaa",
                visual_sig: None,
            },
            UpsertThumbInput {
                full_path: &f2,
                filetype: "PNG",
                file_mtime_secs: 1000,
                file_time_iso: "2026-01-01 00:00:00",
                file_length: 1,
                width: 640,
                height: 480,
                color_depth: 24,
                page_count: 1,
                extracted_keywords: &["nature".into(), "draft".into()],
                metadata: &BTreeMap::new(),
                thumb_blob: Some((&blob, "webp")),
                md5: "bbbb",
                visual_sig: None,
            },
            UpsertThumbInput {
                full_path: &f3,
                filetype: "CDR",
                file_mtime_secs: 1000,
                file_time_iso: "2026-01-01 00:00:00",
                file_length: 1,
                width: 800,
                height: 800,
                color_depth: 24,
                page_count: 1,
                extracted_keywords: &["vector".into(), "badge".into()],
                metadata: &BTreeMap::new(),
                thumb_blob: Some((&blob, "webp")),
                md5: "cccc",
                visual_sig: None,
            },
        ])
        .unwrap();

        // Substring trigram match
        let r_sun = db.search_catalog("sun", None, 100).unwrap();
        assert_eq!(r_sun.len(), 2);
        assert!(r_sun.contains(&f1) && r_sun.contains(&f2));

        // Multi-word AND + negation
        let r_no_draft = db.search_catalog("sunset nature -draft", None, 100).unwrap();
        assert_eq!(r_no_draft, vec![f1.clone()]);

        // Unquoted words match independently in any order across filename & keywords
        let r_reordered = db.search_catalog("badge vector", None, 100).unwrap();
        assert_eq!(r_reordered, vec![f3.clone()]);

        // Quoted phrase requires exact verbatim sequence inside a single field
        // ("vector badge" are two separate keywords on f3, NOT a single verbatim phrase!)
        let r_quoted_split = db.search_catalog("\"vector badge\"", None, 100).unwrap();
        assert!(
            r_quoted_split.is_empty(),
            "quoted phrase should not bridge two separate keywords: {r_quoted_split:?}"
        );

        // Quoted verbatim substring inside filename succeeds
        let r_quoted_exact = db.search_catalog("\"Sunset_Landscape\"", None, 100).unwrap();
        assert_eq!(r_quoted_exact, vec![f1.clone()]);

        // Multi-word quoted phrase with space in annotation matches verbatim, while reversed does not
        db.set_annotation(&f1, "warm golden sky").unwrap();
        assert_eq!(
            db.search_catalog("\"warm golden\"", None, 100).unwrap(),
            vec![f1.clone()]
        );
        assert!(db
            .search_catalog("\"golden warm\"", None, 100)
            .unwrap()
            .is_empty());
        // Unquoted reversed words DO match individually
        assert_eq!(
            db.search_catalog("golden warm", None, 100).unwrap(),
            vec![f1.clone()]
        );

        // Negated quoted phrase only excludes exact phrase, not split words
        let r_neg_quoted = db.search_catalog("badge -\"vector badge\"", None, 100).unwrap();
        assert_eq!(r_neg_quoted, vec![f3.clone()]);

        // Short 2-char fallback
        let r_3d = db.search_catalog("3d", None, 100).unwrap();
        assert_eq!(r_3d, vec![f3.clone()]);

        // Scoped search
        let r_scoped = db
            .search_catalog("sun", Some((&sub_b, false)), 100)
            .unwrap();
        assert!(r_scoped.is_empty());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn migrates_v1_tcdb_transparently_to_sqlite_and_packfile() {
        let dir = std::env::temp_dir().join(format!("tcdb_v1_migrate_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("thumbcraft.tcdb");
        let img_path = dir.join("legacy.cdr");
        std::fs::write(&img_path, b"cdr").unwrap();

        // Synthesize a genuine v1 TCDB0001 file on disk
        let blob = vec![0xAA, 0xBB, 0xCC, 0xDD, 0xEE];
        let v1_json = serde_json::json!({
            "next_path_id": 2,
            "next_thumb_id": 2,
            "next_keyword_id": 2,
            "next_gallery_id": 2,
            "paths": { "1": dir.to_string_lossy().to_string() },
            "thumbnails": {
                "1": {
                    "id_thumb": 1,
                    "id_path": 1,
                    "name": "legacy.cdr",
                    "filetype": "CDR",
                    "file_time_iso": "2026-05-10 12:30:00",
                    "thumbnail_time_iso": "2026-05-10 12:31:00",
                    "filelength": 3,
                    "width": 320,
                    "height": 240,
                    "colordepth": 24,
                    "page_count": 2,
                    "rating": 4,
                    "annotation": "Migrated design",
                    "metadata": { "Author": "Studio" },
                    "md5": "0123456789abcdef0123456789abcdef",
                    "blob_offset": 16,
                    "blob_len": blob.len(),
                    "blob_fmt": "webp"
                }
            },
            "keywords": { "1": "vintage" },
            "thumb_keywords": [[1, 1]],
            "galleries": { "1": "Favorites" },
            "thumb_galleries": { "1": [1] },
            "user_settings": {},
            "scanned_folders": [normalize_dir_lower(&dir)]
        });
        let raw_json = serde_json::to_vec(&v1_json).unwrap();
        let mut enc = ZlibEncoder::new(Vec::new(), Compression::fast());
        enc.write_all(&raw_json).unwrap();
        let comp = enc.finish().unwrap();

        let index_offset = 16u64 + blob.len() as u64;
        let mut f = File::create(&db_path).unwrap();
        f.write_all(TCDB_V1_MAGIC).unwrap();
        f.write_all(&index_offset.to_le_bytes()).unwrap();
        f.write_all(&blob).unwrap();
        f.write_all(&(comp.len() as u32).to_le_bytes()).unwrap();
        f.write_all(&comp).unwrap();
        drop(f);

        // Open with new CatalogDb -> auto-migrates to SQLite WAL + packfile
        let db = CatalogDb::open(&db_path).unwrap();
        assert_eq!(db.migrated_legacy_count, 1);
        let rec = db.get_by_path(&img_path).unwrap().expect("migrated record");
        assert_eq!(rec.rating, 4);
        assert_eq!(rec.annotation, "Migrated design");
        assert_eq!(rec.keywords, vec!["vintage".to_string()]);
        assert_eq!(rec.thumb_blob.as_deref(), Some(blob.as_slice()));
        assert_eq!(rec.page_count, 2);
        assert_eq!(db.get_gallery_paths("Favorites").unwrap(), vec![img_path.clone()]);
        // Verify FTS5 index was populated during migration
        assert_eq!(db.search_catalog("vintag", None, 10).unwrap(), vec![img_path]);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
