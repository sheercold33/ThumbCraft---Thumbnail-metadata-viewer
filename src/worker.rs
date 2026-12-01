use crate::catalog::{BlobLoc, CachedFolderEntry, CatalogDb, PackHandle, UpsertThumbInput};
use crate::config::{GhostscriptConfig, ThumbFormat, MAX_MD5_FILE_KB};
use crate::decoder::{self, DecodedMedia};
use crate::gpu_accel;
use crate::similarity::{self, VisualSignature};
use rayon::prelude::*;
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, Sender, SyncSender, TrySendError};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, UNIX_EPOCH};

const DB_COMMIT_BATCH_SIZE: usize = 64;
const DB_COMMIT_INTERVAL_MS: u64 = 1200;

#[derive(Debug, Clone)]
pub struct ThumbEncodeConfig {
    pub format: ThumbFormat,
    pub quality: u8,
    pub max_dim: u32,
    pub use_gpu: bool,
    pub cpu_threads: usize,
}

#[derive(Clone)]
pub struct WorkerRequest {
    pub files: Vec<PathBuf>,
    pub gs_config: GhostscriptConfig,
    pub thumb_cfg: ThumbEncodeConfig,
    pub db: Arc<Mutex<CatalogDb>>,
    pub force_redecode: bool,
    pub generation: u64,
    /// When true (large folders), skips pre-decoding RGBA so only visible tiles read from `.pack` on scroll.
    pub send_blob_only: bool,
    /// When true (Auto-Scan OFF), loads already-cached DB thumbnails/metadata without decoding uncached files.
    pub cache_only: bool,
}

#[derive(Debug, Clone)]
pub struct ItemReadyEvent {
    pub generation: u64,
    pub path: PathBuf,
    pub filetype: String,
    pub width: u32,
    pub height: u32,
    pub color_depth: u16,
    pub page_count: u32,
    pub file_length: u64,
    pub file_time_iso: String,
    pub rating: u8,
    pub annotation: String,
    pub keywords: Vec<String>,
    pub metadata: BTreeMap<String, String>,
    pub rgba: Option<(u32, u32, Vec<u8>)>,
    pub thumb_blob: Option<(Vec<u8>, String)>,
    pub blob_loc: Option<BlobLoc>,
    pub md5: String,
    pub source_note: String,
}

#[derive(Debug, Clone)]
pub enum WorkerEvent {
    ItemReady(Box<ItemReadyEvent>),
    Progress {
        generation: u64,
        done: usize,
        total: usize,
        current_file: String,
    },
    Log(String),
    BatchDone {
        generation: u64,
        total: usize,
    },
}

pub struct BackgroundWorker {
    tx_req: Sender<WorkerRequest>,
    rx_evt: Receiver<WorkerEvent>,
}

impl BackgroundWorker {
    pub fn spawn() -> Self {
        let (tx_req, rx_req) = mpsc::channel::<WorkerRequest>();
        let (tx_evt, rx_evt) = mpsc::channel::<WorkerEvent>();

        thread::spawn(move || {
            let mut pending: Option<WorkerRequest> = None;
            loop {
                let mut req = match pending.take() {
                    Some(r) => r,
                    None => match rx_req.recv() {
                        Ok(r) => r,
                        Err(_) => break,
                    },
                };
                while let Ok(newer) = rx_req.try_recv() {
                    req = newer;
                }
                pending = process_batch(&req, &rx_req, &tx_evt);
            }
        });

        Self { tx_req, rx_evt }
    }

    pub fn submit(&self, req: WorkerRequest) {
        let _ = self.tx_req.send(req);
    }

    pub fn drain_events(&self) -> Vec<WorkerEvent> {
        let mut out = Vec::new();
        while let Ok(evt) = self.rx_evt.try_recv() {
            out.push(evt);
        }
        out
    }
}

struct DecodedThumbPayload {
    path: PathBuf,
    file_length: u64,
    file_mtime_secs: i64,
    file_time_iso: String,
    decoded: DecodedMedia,
    md5_hex: String,
    rgba: Option<(u32, u32, Vec<u8>)>,
    encoded_blob: Option<(Vec<u8>, String)>,
    visual_sig: Option<VisualSignature>,
}

fn decode_and_encode_one(
    path: &Path,
    file_length: u64,
    file_mtime_secs: i64,
    gs_config: &GhostscriptConfig,
    thumb_cfg: &ThumbEncodeConfig,
    want_rgba: bool,
) -> DecodedThumbPayload {
    let max_md5_bytes = MAX_MD5_FILE_KB * 1024;
    let decoded: DecodedMedia = decoder::decode_thumbnail(path, gs_config);
    let md5_hex = decoded.md5.clone().unwrap_or_else(|| {
        similarity::md5_file_capped(path, max_md5_bytes)
            .ok()
            .flatten()
            .unwrap_or_default()
    });

    let (rgba, encoded_blob, visual_sig) = if let Some(img) = decoded.image.as_ref() {
        let max_cache = thumb_cfg.max_dim.clamp(64, 320);
        let (thumb, _used_gpu) =
            gpu_accel::resize_thumbnail_hybrid(img, max_cache, thumb_cfg.use_gpu);
        let sig = VisualSignature::from_image(&thumb);
        let (blob, fmt_tag) = decoder::encode_thumbnail(&thumb, thumb_cfg.format, thumb_cfg.quality);
        let rgba_opt = if want_rgba {
            let r = thumb.into_rgba8();
            Some((r.width(), r.height(), r.into_raw()))
        } else {
            None
        };
        (rgba_opt, Some((blob, fmt_tag.to_string())), Some(sig))
    } else {
        (None, None, None)
    };

    DecodedThumbPayload {
        path: path.to_path_buf(),
        file_length,
        file_mtime_secs,
        file_time_iso: format_mtime_iso(file_mtime_secs),
        decoded,
        md5_hex,
        rgba,
        encoded_blob,
        visual_sig,
    }
}

fn run_parallel<T: Sync, R: Send, F: Fn(&T) -> R + Sync + Send>(
    items: &[T],
    cpu_threads: usize,
    f: F,
) -> Vec<R> {
    if items.len() <= 1 || cpu_threads == 1 {
        return items.iter().map(&f).collect();
    }
    if cpu_threads > 1 && cpu_threads < rayon::current_num_threads() {
        if let Ok(pool) = rayon::ThreadPoolBuilder::new()
            .num_threads(cpu_threads)
            .build()
        {
            return pool.install(|| items.par_iter().map(&f).collect());
        }
    }
    items.par_iter().map(&f).collect()
}

fn process_batch(
    req: &WorkerRequest,
    rx_req: &Receiver<WorkerRequest>,
    tx_evt: &Sender<WorkerEvent>,
) -> Option<WorkerRequest> {
    let total = req.files.len();
    let max_md5_bytes = MAX_MD5_FILE_KB * 1024;
    let accel_tag = if req.thumb_cfg.use_gpu && gpu_accel::gpu_adapter_info().is_some() {
        "GPU+CPU"
    } else {
        "Multi-CPU"
    };
    let _ = tx_evt.send(WorkerEvent::Log(format!(
        "Indexing {} file(s) ({} Q{}, {}px | {} | GS DPI: {})...",
        total,
        req.thumb_cfg.format.short_name(),
        req.thumb_cfg.quality,
        req.thumb_cfg.max_dim,
        accel_tag,
        req.gs_config.thumbnail_dpi
    )));

    // Pre-fetch folder metadata in bulk (Targeted Change #4: 1 indexed SQLite query per folder,
    // ZERO packfile blob disk reads during open!).
    let mut folder_cache: HashMap<PathBuf, HashMap<String, CachedFolderEntry>> = HashMap::new();
    let pack_handle: Option<PackHandle> = if let Ok(cat) = req.db.lock() {
        if !req.force_redecode {
            let mut unique_dirs: Vec<PathBuf> = Vec::new();
            let mut seen_dirs = std::collections::HashSet::new();
            for p in &req.files {
                if let Some(parent) = p.parent() {
                    let pb = parent.to_path_buf();
                    if seen_dirs.insert(pb.clone()) {
                        unique_dirs.push(pb);
                    }
                }
            }
            for dir in unique_dirs {
                if let Ok(map) = cat.get_folder_cached_meta(&dir) {
                    folder_cache.insert(dir, map);
                }
            }
        }
        Some(cat.pack_handle())
    } else {
        None
    };

    let mut next_req: Option<WorkerRequest> = None;
    let mut processed = 0usize;
    let mut wrote_any = false;

    // Larger chunks for cache hits (instant metadata emission), responsive chunks for decodes
    let chunk_size = if total <= 32 {
        16
    } else if req.send_blob_only {
        128
    } else {
        24
    };

    for chunk in req.files.chunks(chunk_size) {
        if let Ok(mut newer) = rx_req.try_recv() {
            while let Ok(even_newer) = rx_req.try_recv() {
                newer = even_newer;
            }
            next_req = Some(newer);
            break;
        }

        if let Some(first_path) = chunk.first() {
            let fname = first_path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("")
                .to_string();
            let _ = tx_evt.send(WorkerEvent::Progress {
                generation: req.generation,
                done: processed,
                total,
                current_file: fname,
            });
        }

        // Targeted Change #3: integer-only `(len, mtime_secs)` stat without `chrono` string formatting
        let stats: Vec<(PathBuf, u64, i64)> = chunk
            .iter()
            .map(|p| {
                let (len, mtime_secs) = file_stat_fast(p);
                (p.clone(), len, mtime_secs)
            })
            .collect();

        let mut to_decode: Vec<(PathBuf, u64, i64)> = Vec::new();
        let mut cache_hits: Vec<(PathBuf, u64, i64, CachedFolderEntry)> = Vec::new();

        if !req.force_redecode {
            for (path, file_length, file_mtime_secs) in stats {
                let cached_hit = path.parent().and_then(|dir| {
                    let map = folder_cache.get(dir)?;
                    let name_low = path.file_name()?.to_string_lossy().to_ascii_lowercase();
                    let entry = map.get(&name_low)?;
                    let time_ok = entry.file_mtime_secs == file_mtime_secs
                        || (entry.file_mtime_secs == 0
                            && entry.file_time_iso == format_mtime_iso(file_mtime_secs));
                    if entry.file_length == file_length && time_ok && entry.blob_loc.is_some() {
                        Some(entry.clone())
                    } else {
                        None
                    }
                });
                if let Some(cached) = cached_hit {
                    cache_hits.push((path, file_length, file_mtime_secs, cached));
                } else {
                    to_decode.push((path, file_length, file_mtime_secs));
                }
            }
        } else {
            to_decode = stats;
        }

        // Emit cached items:
        // - In lazy mode (`send_blob_only`), emit metadata + `BlobLoc` immediately with ZERO disk blob reads!
        //   Visible tiles read & decode directly from `<db>.pack` in parallel via `ThumbDecodePool` as you scroll.
        // - For small folders (`!send_blob_only`), decode RGBA in parallel via lock-free `PackHandle`.
        if !cache_hits.is_empty() {
            if req.send_blob_only {
                for (path, file_length, file_mtime_secs, cached) in cache_hits {
                    let fmt_upper = cached
                        .blob_loc
                        .as_ref()
                        .map(|l| l.fmt.to_uppercase())
                        .unwrap_or_else(|| "DB".to_string());
                    let file_time_iso = if cached.file_time_iso.is_empty() {
                        format_mtime_iso(file_mtime_secs)
                    } else {
                        cached.file_time_iso
                    };
                    let _ = tx_evt.send(WorkerEvent::ItemReady(Box::new(ItemReadyEvent {
                        generation: req.generation,
                        path,
                        filetype: cached.filetype,
                        width: cached.width,
                        height: cached.height,
                        color_depth: cached.color_depth,
                        page_count: cached.page_count,
                        file_length,
                        file_time_iso,
                        rating: cached.rating,
                        annotation: cached.annotation,
                        keywords: cached.keywords,
                        metadata: cached.metadata,
                        rgba: None,
                        thumb_blob: None,
                        blob_loc: cached.blob_loc,
                        md5: cached.md5,
                        source_note: format!("DB ({fmt_upper})"),
                    })));
                    processed += 1;
                }
            } else {
                let pack_ref = pack_handle.as_ref();
                let cached_events: Vec<Option<WorkerEvent>> = run_parallel(
                    &cache_hits,
                    req.thumb_cfg.cpu_threads,
                    |(path, file_length, file_mtime_secs, cached)| {
                        let loc = cached.blob_loc.as_ref()?;
                        let blob = pack_ref?.read_blob(loc)?;
                        let rgba = decoder::decode_thumbnail_blob(&blob, &loc.fmt).map(|img| {
                            let r = img.into_rgba8();
                            (r.width(), r.height(), r.into_raw())
                        })?;
                        let md5_val = if cached.md5.is_empty() {
                            similarity::md5_file_capped(path, max_md5_bytes)
                                .ok()
                                .flatten()
                                .unwrap_or_default()
                        } else {
                            cached.md5.clone()
                        };
                        let file_time_iso = if cached.file_time_iso.is_empty() {
                            format_mtime_iso(*file_mtime_secs)
                        } else {
                            cached.file_time_iso.clone()
                        };
                        Some(WorkerEvent::ItemReady(Box::new(ItemReadyEvent {
                            generation: req.generation,
                            path: path.clone(),
                            filetype: cached.filetype.clone(),
                            width: cached.width,
                            height: cached.height,
                            color_depth: cached.color_depth,
                            page_count: cached.page_count,
                            file_length: *file_length,
                            file_time_iso,
                            rating: cached.rating,
                            annotation: cached.annotation.clone(),
                            keywords: cached.keywords.clone(),
                            metadata: cached.metadata.clone(),
                            rgba: Some(rgba),
                            thumb_blob: None,
                            blob_loc: Some(loc.clone()),
                            md5: md5_val,
                            source_note: format!("DB ({})", loc.fmt.to_uppercase()),
                        })))
                    },
                );

                for (i, evt_opt) in cached_events.into_iter().enumerate() {
                    if let Some(evt) = evt_opt {
                        let _ = tx_evt.send(evt);
                        processed += 1;
                    } else {
                        let (p, len, mtime, _) = &cache_hits[i];
                        to_decode.push((p.clone(), *len, *mtime));
                    }
                }
            }
        }

        if !to_decode.is_empty() && req.cache_only {
            for (path, file_length, file_mtime_secs) in to_decode {
                let ext = path
                    .extension()
                    .and_then(|e| e.to_str())
                    .map(|e| e.to_ascii_uppercase())
                    .unwrap_or_else(|| "FILE".to_string());
                let _ = tx_evt.send(WorkerEvent::ItemReady(Box::new(ItemReadyEvent {
                    generation: req.generation,
                    path,
                    filetype: ext,
                    width: 0,
                    height: 0,
                    color_depth: 0,
                    page_count: 1,
                    file_length,
                    file_time_iso: format_mtime_iso(file_mtime_secs),
                    rating: 0,
                    annotation: String::new(),
                    keywords: Vec::new(),
                    metadata: BTreeMap::new(),
                    rgba: None,
                    thumb_blob: None,
                    blob_loc: None,
                    md5: String::new(),
                    source_note: "Not scanned".to_string(),
                })));
                processed += 1;
            }
        } else if !to_decode.is_empty() {
            let decoded_results: Vec<DecodedThumbPayload> =
                run_parallel(&to_decode, req.thumb_cfg.cpu_threads, |(path, len, mtime)| {
                    decode_and_encode_one(
                        path,
                        *len,
                        *mtime,
                        &req.gs_config,
                        &req.thumb_cfg,
                        !req.send_blob_only,
                    )
                });

            // Targeted Change #1: Single transactional upsert returning `(rating, annotation,
            // keywords, blob_loc)` directly — ZERO `get_by_path()` blob read-back!
            let db_results = if let Ok(mut cat) = req.db.lock() {
                let inputs: Vec<UpsertThumbInput<'_>> = decoded_results
                    .iter()
                    .map(|item| UpsertThumbInput {
                        full_path: &item.path,
                        filetype: &item.decoded.filetype,
                        file_mtime_secs: item.file_mtime_secs,
                        file_time_iso: &item.file_time_iso,
                        file_length: item.file_length,
                        width: item.decoded.width,
                        height: item.decoded.height,
                        color_depth: item.decoded.color_depth,
                        page_count: item.decoded.page_count,
                        extracted_keywords: &item.decoded.keywords,
                        metadata: &item.decoded.metadata,
                        thumb_blob: item
                            .encoded_blob
                            .as_ref()
                            .map(|(b, f)| (b.as_slice(), f.as_str())),
                        md5: &item.md5_hex,
                        visual_sig: item.visual_sig.as_ref(),
                    })
                    .collect();
                wrote_any = true;
                cat.upsert_thumbnails_tx(&inputs).ok()
            } else {
                None
            };

            for (i, item) in decoded_results.into_iter().enumerate() {
                let (rating, annotation, merged_keywords, blob_loc) = db_results
                    .as_ref()
                    .and_then(|v| v.get(i))
                    .map(|r| {
                        (
                            r.rating,
                            r.annotation.clone(),
                            r.keywords.clone(),
                            r.blob_loc.clone(),
                        )
                    })
                    .unwrap_or_else(|| (0, String::new(), item.decoded.keywords, None));

                if total <= 100 && !item.decoded.log_line.is_empty() {
                    let _ = tx_evt.send(WorkerEvent::Log(item.decoded.log_line));
                }
                // Once stored in `.pack` with a `blob_loc`, no need to pin compressed bytes in RAM
                let thumb_blob = if blob_loc.is_some() {
                    None
                } else {
                    item.encoded_blob
                };
                let _ = tx_evt.send(WorkerEvent::ItemReady(Box::new(ItemReadyEvent {
                    generation: req.generation,
                    path: item.path,
                    filetype: item.decoded.filetype,
                    width: item.decoded.width,
                    height: item.decoded.height,
                    color_depth: item.decoded.color_depth,
                    page_count: item.decoded.page_count,
                    file_length: item.file_length,
                    file_time_iso: item.file_time_iso,
                    rating,
                    annotation,
                    keywords: merged_keywords,
                    metadata: item.decoded.metadata,
                    rgba: item.rgba,
                    thumb_blob,
                    blob_loc,
                    md5: item.md5_hex,
                    source_note: item.decoded.source_note,
                })));
                processed += 1;
            }
        }
    }

    if wrote_any {
        if let Ok(mut cat) = req.db.lock() {
            let _ = cat.flush();
        }
    }

    if next_req.is_none() {
        let _ = tx_evt.send(WorkerEvent::BatchDone {
            generation: req.generation,
            total,
        });
    }
    next_req
}

// ---------------------------------------------------------------------------
// Managed Background Task Queue (Scan Folder / Scan Tree / Remake / F3 Rebuild Selected)
// Streamed work-stealing pipeline: DirEntry walk -> batch DB skip -> worker pool -> batched SQLite TX
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskState {
    Queued,
    Running,
    Paused,
    Completed,
    Cancelled,
}

impl TaskState {
    pub fn label(&self) -> &'static str {
        match self {
            Self::Queued => "Queued",
            Self::Running => "Running",
            Self::Paused => "Paused",
            Self::Completed => "Completed",
            Self::Cancelled => "Cancelled",
        }
    }

    pub fn is_active(&self) -> bool {
        matches!(self, Self::Queued | Self::Running | Self::Paused)
    }
}

#[derive(Default)]
pub struct TaskControl {
    pub paused: AtomicBool,
    pub cancelled: AtomicBool,
}

#[derive(Clone)]
pub struct FolderScanJob {
    pub task_id: u64,
    pub display_text: String,
    pub root_dir: PathBuf,
    /// When `Some`, processes ONLY these explicit files (used by F3 Rebuild Selected!).
    pub explicit_files: Option<Vec<PathBuf>>,
    pub recursive: bool,
    pub force_redecode: bool,
    pub gs_config: GhostscriptConfig,
    pub thumb_cfg: ThumbEncodeConfig,
    pub db: Arc<Mutex<CatalogDb>>,
    pub control: Arc<TaskControl>,
}

#[derive(Debug, Clone)]
pub enum ScanEvent {
    Started {
        task_id: u64,
        started_at: String,
        thread_id: u64,
        total: usize,
        seen: usize,
    },
    Progress {
        task_id: u64,
        done: usize,
        total: usize,
        seen: usize,
        indexed: usize,
        skipped: usize,
        current_file: String,
        elapsed_ms: u64,
        active_ms: u64,
        state: TaskState,
    },
    ItemRefreshed {
        path: PathBuf,
        filetype: String,
        width: u32,
        height: u32,
        color_depth: u16,
        page_count: u32,
        file_length: u64,
        file_time_iso: String,
        keywords: Vec<String>,
        metadata: BTreeMap<String, String>,
        thumb_blob: Option<(Vec<u8>, String)>,
        blob_loc: Option<BlobLoc>,
        md5: String,
        source_note: String,
    },
    TaskMessage {
        task_id: u64,
        message: String,
        is_error: bool,
    },
    Log(String),
    Finished {
        task_id: u64,
        completed_at: String,
        elapsed_ms: u64,
        active_ms: u64,
        done: usize,
        total: usize,
        seen: usize,
        indexed: usize,
        skipped: usize,
        cancelled: bool,
        scanned_dirs: Vec<PathBuf>,
    },
}

pub struct FolderScanner {
    tx_job: Sender<FolderScanJob>,
    rx_evt: Receiver<ScanEvent>,
}

impl FolderScanner {
    pub fn spawn() -> Self {
        let (tx_job, rx_job) = mpsc::channel::<FolderScanJob>();
        let (tx_evt, rx_evt) = mpsc::channel::<ScanEvent>();
        let shared_rx = Arc::new(Mutex::new(rx_job));

        // Spawn a pool of concurrent scan workers so multiple Scan Folder / Scan Tree / Remake
        // tasks can run simultaneously in parallel, each with independent Pause/Resume/Cancel.
        let worker_count = thread::available_parallelism()
            .map(|n| n.get().clamp(3, 6))
            .unwrap_or(4);

        for _ in 0..worker_count {
            let rx_clone = shared_rx.clone();
            let tx_clone = tx_evt.clone();
            thread::spawn(move || {
                let tid = current_thread_numeric_id();
                loop {
                    let job = {
                        let Ok(guard) = rx_clone.lock() else {
                            break;
                        };
                        match guard.recv() {
                            Ok(j) => j,
                            Err(_) => break,
                        }
                    };
                    run_folder_scan(&job, tid, &tx_clone);
                }
            });
        }

        Self { tx_job, rx_evt }
    }

    pub fn enqueue(&self, job: FolderScanJob) {
        let _ = self.tx_job.send(job);
    }

    pub fn drain_events(&self) -> Vec<ScanEvent> {
        let mut out = Vec::new();
        while let Ok(e) = self.rx_evt.try_recv() {
            out.push(e);
        }
        out
    }
}

// ---------------------------------------------------------------------------
// Async Preview Decoder Worker (keeps clicking/arrow-keying 100% lag-free)
// ---------------------------------------------------------------------------

pub struct PreviewRequest {
    pub generation: u64,
    pub path: PathBuf,
    pub gs_config: GhostscriptConfig,
    pub page: usize,
    pub full_res: bool,
    pub max_preview_dim: u32,
    pub ctx: Option<egui::Context>,
}

pub struct PreviewEvent {
    pub generation: u64,
    pub path: PathBuf,
    pub image: Option<image::DynamicImage>,
    pub tech_meta: BTreeMap<String, String>,
}

pub struct PreviewWorker {
    tx_req: Sender<PreviewRequest>,
    rx_evt: Receiver<PreviewEvent>,
}

impl PreviewWorker {
    pub fn spawn() -> Self {
        let (tx_req, rx_req) = mpsc::channel::<PreviewRequest>();
        let (tx_evt, rx_evt) = mpsc::channel::<PreviewEvent>();

        thread::spawn(move || {
            while let Ok(mut req) = rx_req.recv() {
                // Coalesce rapid clicks/arrow-key presses so obsolete decodes are skipped
                while let Ok(newer) = rx_req.try_recv() {
                    req = newer;
                }
                let decoded = decoder::decode_preview_page(
                    &req.path,
                    &req.gs_config,
                    req.page,
                    req.full_res,
                );
                let mut tech_meta = BTreeMap::new();
                for k in [
                    crate::image_meta::KEY_SUBSAMPLING,
                    crate::image_meta::KEY_ESTIMATED_QUALITY,
                    crate::image_meta::KEY_BITS_PER_CHANNEL,
                    crate::image_meta::KEY_DPI,
                ] {
                    if let Some(v) = decoded.metadata.get(k) {
                        tech_meta.insert(k.to_string(), v.clone());
                    }
                }
                if tech_meta.len() < 4 {
                    let probed = crate::image_meta::inspect_file_technical_metadata(
                        &req.path,
                        Some(&req.gs_config),
                    );
                    let mut probed_map = BTreeMap::new();
                    probed.insert_into(&mut probed_map);
                    for (k, v) in probed_map {
                        tech_meta.entry(k).or_insert(v);
                    }
                }
                let clamped_image = decoded.image.map(|img| {
                    let limit = req.max_preview_dim.max(512);
                    if img.width() > limit || img.height() > limit {
                        let (dw, dh) =
                            gpu_accel::fit_thumbnail_dims(img.width(), img.height(), limit);
                        gpu_accel::fast_cpu_area_resize(&img, dw, dh)
                    } else {
                        img
                    }
                });
                let _ = tx_evt.send(PreviewEvent {
                    generation: req.generation,
                    path: req.path,
                    image: clamped_image,
                    tech_meta,
                });
                if let Some(ref ctx) = req.ctx {
                    ctx.request_repaint();
                }
            }
        });

        Self { tx_req, rx_evt }
    }

    pub fn submit(&self, req: PreviewRequest) {
        let _ = self.tx_req.send(req);
    }

    pub fn drain_events(&self) -> Vec<PreviewEvent> {
        let mut out = Vec::new();
        while let Ok(e) = self.rx_evt.try_recv() {
            out.push(e);
        }
        out
    }
}

// ---------------------------------------------------------------------------
// Async Thumbnail Blob -> RGBA Pool (offloads lock-free pack reads + WEBP/JXL decode on scroll)
// ---------------------------------------------------------------------------

pub enum ThumbBlobSource {
    InMemory(Arc<Vec<u8>>),
    PackRef { pack: PackHandle, loc: BlobLoc },
}

pub struct ThumbDecodeRequest {
    pub generation: u64,
    pub index: usize,
    pub source: ThumbBlobSource,
    pub fmt: String,
    pub ctx: Option<egui::Context>,
}

pub struct ThumbDecodeEvent {
    pub generation: u64,
    pub index: usize,
    pub rgba: Option<(u32, u32, Vec<u8>)>,
}

pub struct ThumbDecodePool {
    tx_req: Sender<ThumbDecodeRequest>,
    rx_evt: Receiver<ThumbDecodeEvent>,
}

impl ThumbDecodePool {
    pub fn spawn() -> Self {
        let (tx_req, rx_req) = mpsc::channel::<ThumbDecodeRequest>();
        let (tx_evt, rx_evt) = mpsc::channel::<ThumbDecodeEvent>();

        thread::spawn(move || {
            while let Ok(first) = rx_req.recv() {
                let mut batch = vec![first];
                while batch.len() < 32 {
                    match rx_req.try_recv() {
                        Ok(more) => batch.push(more),
                        Err(_) => break,
                    }
                }
                let latest_gen = batch.iter().map(|r| r.generation).max().unwrap_or(0);
                let wake_ctx = batch.iter().rev().find_map(|r| r.ctx.clone());
                let active: Vec<ThumbDecodeRequest> = batch
                    .into_iter()
                    .filter(|r| r.generation == latest_gen)
                    .collect();

                let results: Vec<ThumbDecodeEvent> = active
                    .par_iter()
                    .map(|req| {
                        let bytes_cow: Option<std::borrow::Cow<'_, [u8]>> = match &req.source {
                            ThumbBlobSource::InMemory(arc) => {
                                Some(std::borrow::Cow::Borrowed(arc.as_slice()))
                            }
                            ThumbBlobSource::PackRef { pack, loc } => {
                                pack.read_blob(loc).map(std::borrow::Cow::Owned)
                            }
                        };
                        let rgba = bytes_cow
                            .as_deref()
                            .and_then(|bytes| decoder::decode_thumbnail_blob(bytes, &req.fmt))
                            .map(|img| {
                                let r = img.into_rgba8();
                                (r.width(), r.height(), r.into_raw())
                            });
                        ThumbDecodeEvent {
                            generation: req.generation,
                            index: req.index,
                            rgba,
                        }
                    })
                    .collect();

                for evt in results {
                    let _ = tx_evt.send(evt);
                }
                if let Some(ctx) = wake_ctx {
                    ctx.request_repaint();
                }
            }
        });

        Self { tx_req, rx_evt }
    }

    pub fn submit(&self, req: ThumbDecodeRequest) {
        let _ = self.tx_req.send(req);
    }

    pub fn drain_events(&self) -> Vec<ThumbDecodeEvent> {
        let mut out = Vec::new();
        while let Ok(e) = self.rx_evt.try_recv() {
            out.push(e);
        }
        out
    }
}

fn current_thread_numeric_id() -> u64 {
    let s = format!("{:?}", thread::current().id());
    s.chars()
        .filter(|c| c.is_ascii_digit())
        .collect::<String>()
        .parse::<u64>()
        .unwrap_or(1)
}

fn wait_while_paused(control: &TaskControl) -> bool {
    while control.paused.load(Ordering::SeqCst) {
        if control.cancelled.load(Ordering::SeqCst) {
            return true;
        }
        thread::sleep(Duration::from_millis(50));
    }
    control.cancelled.load(Ordering::SeqCst)
}

fn send_cancellable<T>(tx: &SyncSender<T>, mut item: T, control: &TaskControl) -> bool {
    loop {
        if control.cancelled.load(Ordering::Relaxed) {
            return false;
        }
        match tx.try_send(item) {
            Ok(()) => return true,
            Err(TrySendError::Full(returned)) => {
                item = returned;
                thread::sleep(Duration::from_millis(10));
            }
            Err(TrySendError::Disconnected(_)) => return false,
        }
    }
}

/// Streamed work-stealing folder/tree scan pipeline (Targeted Changes #1, #2, #3):
/// 1. Producer thread walks directories using `DirEntry::file_type()` & `DirEntry::metadata()` (zero
///    duplicate `stat` syscalls, integer epoch mtimes) and pre-filters up-to-date entries in 32-item
///    SQLite batches.
/// 2. Work-stealing worker threads pull continuously from a bounded channel (zero 24-file chunk
///    straggler barriers).
/// 3. Coordinator thread commits decoded payloads in batched SQLite transactions (`upsert_thumbnails_tx`)
///    without ever re-reading thumbnail blobs from disk.
fn run_folder_scan(job: &FolderScanJob, thread_id: u64, tx_evt: &Sender<ScanEvent>) {
    let wall_start = Instant::now();
    let started_at = chrono::Local::now()
        .format("%m/%d/%Y  %I:%M:%S %p")
        .to_string();

    if job.control.cancelled.load(Ordering::SeqCst) {
        let _ = tx_evt.send(ScanEvent::Finished {
            task_id: job.task_id,
            completed_at: started_at,
            elapsed_ms: 0,
            active_ms: 0,
            done: 0,
            total: 0,
            seen: 0,
            indexed: 0,
            skipped: 0,
            cancelled: true,
            scanned_dirs: Vec::new(),
        });
        return;
    }

    // If paused while queued, wait here before walking disk
    if wait_while_paused(&job.control) {
        let _ = tx_evt.send(ScanEvent::Finished {
            task_id: job.task_id,
            completed_at: chrono::Local::now()
                .format("%m/%d/%Y  %I:%M:%S %p")
                .to_string(),
            elapsed_ms: wall_start.elapsed().as_millis() as u64,
            active_ms: 0,
            done: 0,
            total: 0,
            seen: 0,
            indexed: 0,
            skipped: 0,
            cancelled: true,
            scanned_dirs: Vec::new(),
        });
        return;
    }

    let _ = tx_evt.send(ScanEvent::Log(format!(
        "{} — starting ({} Q{}, {}px)...",
        job.display_text,
        job.thumb_cfg.format.short_name(),
        job.thumb_cfg.quality,
        job.thumb_cfg.max_dim
    )));

    let initial_total = job.explicit_files.as_ref().map(|v| v.len()).unwrap_or(0);
    let _ = tx_evt.send(ScanEvent::Started {
        task_id: job.task_id,
        started_at,
        thread_id,
        total: initial_total,
        seen: initial_total,
    });

    let seen_atomic = AtomicUsize::new(0);
    let total_atomic = AtomicUsize::new(initial_total);
    let skipped_atomic = AtomicUsize::new(0);
    let visited_dirs_mu: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());
    let emit_item_refresh = job.explicit_files.is_some();

    let default_threads = thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4);
    let mut num_workers = if job.thumb_cfg.cpu_threads > 0 {
        job.thumb_cfg.cpu_threads
    } else {
        default_threads
    }
    .clamp(1, 16);
    if let Some(ref explicit) = job.explicit_files {
        num_workers = num_workers.min(explicit.len().max(1));
    }

    let (tx_work, rx_work) = mpsc::sync_channel::<(PathBuf, u64, i64)>(256);
    let rx_work = Arc::new(Mutex::new(rx_work));
    let (tx_decoded, rx_decoded) = mpsc::sync_channel::<DecodedThumbPayload>(128);

    let mut indexed = 0usize;
    let mut active_ms = 0u64;
    let mut last_file = String::new();
    let mut wrote_any = false;

    thread::scope(|scope| {
        // 1. Producer thread: streams `(path, len, mtime_secs)` directly from OS directory listings
        scope.spawn(|| {
            let flush_candidates = |batch: &mut Vec<(PathBuf, u64, i64)>| -> bool {
                if batch.is_empty() {
                    return true;
                }
                let up_to_date = if !job.force_redecode {
                    job.db
                        .lock()
                        .ok()
                        .map(|cat| cat.check_up_to_date_batch(batch))
                        .unwrap_or_else(|| vec![false; batch.len()])
                } else {
                    vec![false; batch.len()]
                };
                let drained = std::mem::take(batch);
                for (item, is_fresh) in drained.into_iter().zip(up_to_date) {
                    if is_fresh {
                        skipped_atomic.fetch_add(1, Ordering::Relaxed);
                    } else if !send_cancellable(&tx_work, item, &job.control) {
                        return false;
                    }
                }
                true
            };

            let mut candidate_batch: Vec<(PathBuf, u64, i64)> = Vec::with_capacity(32);

            if let Some(ref explicit) = job.explicit_files {
                seen_atomic.store(explicit.len(), Ordering::Relaxed);
                for p in explicit {
                    if wait_while_paused(&job.control) {
                        break;
                    }
                    let (len, mtime) = file_stat_fast(p);
                    candidate_batch.push((p.clone(), len, mtime));
                    if candidate_batch.len() >= 32 && !flush_candidates(&mut candidate_batch) {
                        break;
                    }
                }
                let _ = flush_candidates(&mut candidate_batch);
            } else {
                if let Ok(mut dirs) = visited_dirs_mu.lock() {
                    dirs.push(job.root_dir.clone());
                }
                if job.recursive {
                    for entry in walkdir::WalkDir::new(&job.root_dir).into_iter().flatten() {
                        if wait_while_paused(&job.control) {
                            break;
                        }
                        let ft = entry.file_type();
                        if ft.is_dir() {
                            let p = entry.path();
                            if p != job.root_dir {
                                if let Ok(mut dirs) = visited_dirs_mu.lock() {
                                    dirs.push(p.to_path_buf());
                                }
                            }
                        } else if ft.is_file() {
                            seen_atomic.fetch_add(1, Ordering::Relaxed);
                            let p = entry.path();
                            if decoder::is_supported_file(p) {
                                total_atomic.fetch_add(1, Ordering::Relaxed);
                                let (len, mtime) = entry
                                    .metadata()
                                    .map(|m| metadata_stat_fast(&m))
                                    .unwrap_or_else(|_| file_stat_fast(p));
                                candidate_batch.push((p.to_path_buf(), len, mtime));
                                if candidate_batch.len() >= 32
                                    && !flush_candidates(&mut candidate_batch)
                                {
                                    break;
                                }
                            }
                        }
                    }
                } else if let Ok(rd) = std::fs::read_dir(&job.root_dir) {
                    for entry in rd.flatten() {
                        if wait_while_paused(&job.control) {
                            break;
                        }
                        let is_file = entry.file_type().map(|ft| ft.is_file()).unwrap_or(false);
                        if is_file {
                            seen_atomic.fetch_add(1, Ordering::Relaxed);
                            let p = entry.path();
                            if decoder::is_supported_file(&p) {
                                total_atomic.fetch_add(1, Ordering::Relaxed);
                                let (len, mtime) = entry
                                    .metadata()
                                    .map(|m| metadata_stat_fast(&m))
                                    .unwrap_or_else(|_| file_stat_fast(&p));
                                candidate_batch.push((p, len, mtime));
                                if candidate_batch.len() >= 32
                                    && !flush_candidates(&mut candidate_batch)
                                {
                                    break;
                                }
                            }
                        }
                    }
                }
                if !job.control.cancelled.load(Ordering::Relaxed) {
                    let _ = flush_candidates(&mut candidate_batch);
                }
            }
            drop(tx_work);
        });

        // 2. Work-stealing decoder worker pool (zero chunk barriers)
        for _ in 0..num_workers {
            let rx_w = rx_work.clone();
            let tx_d = tx_decoded.clone();
            scope.spawn(move || loop {
                if wait_while_paused(&job.control) {
                    break;
                }
                let next_item = {
                    let Ok(guard) = rx_w.lock() else {
                        break;
                    };
                    guard.recv().ok()
                };
                let Some((path, len, mtime_secs)) = next_item else {
                    break;
                };
                if job.control.cancelled.load(Ordering::Relaxed) {
                    break;
                }
                let payload = decode_and_encode_one(
                    &path,
                    len,
                    mtime_secs,
                    &job.gs_config,
                    &job.thumb_cfg,
                    false,
                );
                if tx_d.send(payload).is_err() {
                    break;
                }
            });
        }
        drop(tx_decoded);

        // 3. Single DB writer + progress coordinator
        let mut pending_db: Vec<DecodedThumbPayload> = Vec::with_capacity(DB_COMMIT_BATCH_SIZE);
        let mut last_commit = Instant::now();
        let mut last_progress = Instant::now();
        let mut last_active_tick = Instant::now();
        let mut was_paused = false;

        let commit_pending = |pending: &mut Vec<DecodedThumbPayload>,
                              indexed_cnt: &mut usize,
                              wrote_flag: &mut bool| {
            if pending.is_empty() {
                return;
            }
            let batch = std::mem::take(pending);
            for item in &batch {
                if item.encoded_blob.is_none() {
                    let _ = tx_evt.send(ScanEvent::TaskMessage {
                        task_id: job.task_id,
                        message: format!("{}: {}", item.path.display(), item.decoded.log_line),
                        is_error: true,
                    });
                }
            }

            let db_results = if let Ok(mut cat) = job.db.lock() {
                let inputs: Vec<UpsertThumbInput<'_>> = batch
                    .iter()
                    .map(|item| UpsertThumbInput {
                        full_path: &item.path,
                        filetype: &item.decoded.filetype,
                        file_mtime_secs: item.file_mtime_secs,
                        file_time_iso: &item.file_time_iso,
                        file_length: item.file_length,
                        width: item.decoded.width,
                        height: item.decoded.height,
                        color_depth: item.decoded.color_depth,
                        page_count: item.decoded.page_count,
                        extracted_keywords: &item.decoded.keywords,
                        metadata: &item.decoded.metadata,
                        thumb_blob: item
                            .encoded_blob
                            .as_ref()
                            .map(|(b, f)| (b.as_slice(), f.as_str())),
                        md5: &item.md5_hex,
                        visual_sig: item.visual_sig.as_ref(),
                    })
                    .collect();
                match cat.upsert_thumbnails_tx(&inputs) {
                    Ok(res) => {
                        *wrote_flag = true;
                        Some(res)
                    }
                    Err(e) => {
                        let _ = tx_evt.send(ScanEvent::TaskMessage {
                            task_id: job.task_id,
                            message: format!("DB batch write error: {e}"),
                            is_error: true,
                        });
                        None
                    }
                }
            } else {
                None
            };

            *indexed_cnt += batch.len();

            if emit_item_refresh {
                for (i, item) in batch.into_iter().enumerate() {
                    let (merged_keywords, blob_loc) = db_results
                        .as_ref()
                        .and_then(|v| v.get(i))
                        .map(|r| (r.keywords.clone(), r.blob_loc.clone()))
                        .unwrap_or_else(|| (item.decoded.keywords, None));
                    let _ = tx_evt.send(ScanEvent::ItemRefreshed {
                        path: item.path,
                        filetype: item.decoded.filetype,
                        width: item.decoded.width,
                        height: item.decoded.height,
                        color_depth: item.decoded.color_depth,
                        page_count: item.decoded.page_count,
                        file_length: item.file_length,
                        file_time_iso: item.file_time_iso,
                        keywords: merged_keywords,
                        metadata: item.decoded.metadata,
                        thumb_blob: item.encoded_blob,
                        blob_loc,
                        md5: item.md5_hex,
                        source_note: item.decoded.source_note,
                    });
                }
            }
        };

        loop {
            match rx_decoded.recv_timeout(Duration::from_millis(120)) {
                Ok(payload) => {
                    last_file = payload.path.to_string_lossy().to_string();
                    pending_db.push(payload);
                    // Drain any immediately ready items without waiting
                    while pending_db.len() < DB_COMMIT_BATCH_SIZE {
                        match rx_decoded.try_recv() {
                            Ok(more) => {
                                last_file = more.path.to_string_lossy().to_string();
                                pending_db.push(more);
                            }
                            Err(_) => break,
                        }
                    }
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    commit_pending(&mut pending_db, &mut indexed, &mut wrote_any);
                    break;
                }
            }

            let is_paused = job.control.paused.load(Ordering::Relaxed);
            if !is_paused {
                active_ms += last_active_tick.elapsed().as_millis() as u64;
            }
            last_active_tick = Instant::now();

            if pending_db.len() >= DB_COMMIT_BATCH_SIZE
                || (!pending_db.is_empty()
                    && last_commit.elapsed() >= Duration::from_millis(DB_COMMIT_INTERVAL_MS))
            {
                commit_pending(&mut pending_db, &mut indexed, &mut wrote_any);
                last_commit = Instant::now();
            }

            if last_progress.elapsed() >= Duration::from_millis(150) || is_paused != was_paused {
                was_paused = is_paused;
                last_progress = Instant::now();
                let skipped_now = skipped_atomic.load(Ordering::Relaxed);
                let total_now = total_atomic.load(Ordering::Relaxed);
                let seen_now = seen_atomic.load(Ordering::Relaxed);
                let _ = tx_evt.send(ScanEvent::Progress {
                    task_id: job.task_id,
                    done: indexed + skipped_now,
                    total: total_now,
                    seen: seen_now,
                    indexed,
                    skipped: skipped_now,
                    current_file: last_file.clone(),
                    elapsed_ms: wall_start.elapsed().as_millis() as u64,
                    active_ms,
                    state: if is_paused {
                        TaskState::Paused
                    } else {
                        TaskState::Running
                    },
                });
            }
        }
    });

    if wrote_any {
        if let Ok(mut cat) = job.db.lock() {
            let _ = cat.flush();
        }
    }

    let cancelled = job.control.cancelled.load(Ordering::SeqCst);
    let visited_dirs = visited_dirs_mu.into_inner().unwrap_or_default();
    let scanned_dirs = if !cancelled && job.explicit_files.is_none() {
        if let Ok(mut cat) = job.db.lock() {
            let _ = cat.mark_folders_scanned(&visited_dirs);
        }
        visited_dirs
    } else {
        Vec::new()
    };

    let skipped = skipped_atomic.load(Ordering::Relaxed);
    let total = total_atomic.load(Ordering::Relaxed);
    let seen = seen_atomic.load(Ordering::Relaxed);
    let completed_at = chrono::Local::now()
        .format("%m/%d/%Y  %I:%M:%S %p")
        .to_string();
    let _ = tx_evt.send(ScanEvent::Finished {
        task_id: job.task_id,
        completed_at,
        elapsed_ms: wall_start.elapsed().as_millis() as u64,
        active_ms,
        done: indexed + skipped,
        total,
        seen,
        indexed,
        skipped,
        cancelled,
        scanned_dirs,
    });
}

/// Fast allocation-free stat from an already-fetched `std::fs::Metadata` (e.g. `DirEntry::metadata()`).
pub fn metadata_stat_fast(md: &std::fs::Metadata) -> (u64, i64) {
    let len = md.len();
    let secs = md
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    (len, secs)
}

/// Fast integer-only file stat (no `chrono` formatting).
pub fn file_stat_fast(path: &Path) -> (u64, i64) {
    std::fs::metadata(path)
        .map(|md| metadata_stat_fast(&md))
        .unwrap_or((0, 0))
}

/// Formats Unix epoch seconds into local ISO `"YYYY-MM-DD HH:MM:SS"` for display / DB storage.
pub fn format_mtime_iso(mtime_secs: i64) -> String {
    if mtime_secs <= 0 {
        return "1970-01-01 00:00:00".to_string();
    }
    chrono::DateTime::from_timestamp(mtime_secs, 0)
        .map(|utc| {
            let local: chrono::DateTime<chrono::Local> = utc.into();
            local.format("%Y-%m-%d %H:%M:%S").to_string()
        })
        .unwrap_or_else(|| "1970-01-01 00:00:00".to_string())
}

pub fn file_stat(path: &Path) -> (u64, String) {
    let (len, mtime_secs) = file_stat_fast(path);
    (len, format_mtime_iso(mtime_secs))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn background_worker_never_drops_superseding_request() {
        let tmp = std::env::temp_dir().join(format!(
            "thumbcraft_worker_test_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&tmp);
        let sample_dir = crate::sample_gen::ensure_sample_library(&tmp);
        let db = Arc::new(Mutex::new(CatalogDb::open(&tmp.join("test.tcdb")).unwrap()));

        let f1 = sample_dir.join("07_Sunset_Landscape.png");
        let f2 = sample_dir.join("10_Technical_Grid.jpg");

        let worker = BackgroundWorker::spawn();
        let make_req = |gen: u64, files: Vec<PathBuf>| WorkerRequest {
            files,
            gs_config: GhostscriptConfig {
                gs_path: String::new(),
                ..Default::default()
            },
            thumb_cfg: ThumbEncodeConfig {
                format: ThumbFormat::Webp,
                quality: 80,
                max_dim: 120,
                use_gpu: false,
                cpu_threads: 0,
            },
            db: db.clone(),
            force_redecode: true,
            generation: gen,
            send_blob_only: true,
            cache_only: false,
        };

        // Submit batch 1 (many repeats to keep worker busy), then immediately supersede with batch 2
        worker.submit(make_req(1, vec![f1.clone(); 20]));
        thread::sleep(Duration::from_millis(5));
        worker.submit(make_req(2, vec![f2.clone()]));

        let deadline = Instant::now() + Duration::from_secs(10);
        let mut saw_gen2_done = false;
        let mut saw_gen2_item = false;
        while Instant::now() < deadline && !saw_gen2_done {
            for evt in worker.drain_events() {
                match evt {
                    WorkerEvent::ItemReady(ev) if ev.generation == 2 && ev.path == f2 => {
                        saw_gen2_item = true;
                    }
                    WorkerEvent::BatchDone { generation: 2, .. } => {
                        saw_gen2_done = true;
                    }
                    _ => {}
                }
            }
            thread::sleep(Duration::from_millis(10));
        }

        assert!(saw_gen2_item, "Superseded batch 2 item was dropped!");
        assert!(saw_gen2_done, "Superseded batch 2 never finished!");

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn folder_scanner_runs_multiple_scans_simultaneously_and_marks_scanned() {
        let tmp = std::env::temp_dir().join(format!(
            "thumbcraft_concurrent_scan_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&tmp);
        let dir1 = tmp.join("folder_a");
        let dir2 = tmp.join("folder_b");
        let s1 = crate::sample_gen::ensure_sample_library(&dir1);
        let s2 = crate::sample_gen::ensure_sample_library(&dir2);

        let db = Arc::new(Mutex::new(CatalogDb::open(&tmp.join("test.tcdb")).unwrap()));
        let scanner = FolderScanner::spawn();

        // Pause scan 1 immediately, enqueue scan 2 right behind it:
        // With concurrent workers, scan 2 MUST finish even while scan 1 is paused!
        let ctrl1 = Arc::new(TaskControl::default());
        ctrl1.paused.store(true, Ordering::SeqCst);
        let ctrl2 = Arc::new(TaskControl::default());

        let mk_job = |task_id: u64, root: PathBuf, control: Arc<TaskControl>| FolderScanJob {
            task_id,
            display_text: format!("Scan {task_id}"),
            root_dir: root,
            explicit_files: None,
            recursive: false,
            force_redecode: false,
            gs_config: GhostscriptConfig {
                gs_path: String::new(),
                ..Default::default()
            },
            thumb_cfg: ThumbEncodeConfig {
                format: ThumbFormat::Webp,
                quality: 80,
                max_dim: 120,
                use_gpu: false,
                cpu_threads: 0,
            },
            db: db.clone(),
            control,
        };

        scanner.enqueue(mk_job(1, s1.clone(), ctrl1.clone()));
        scanner.enqueue(mk_job(2, s2.clone(), ctrl2.clone()));

        let deadline = Instant::now() + Duration::from_secs(15);
        let mut job2_done = false;
        let mut job1_done = false;
        let mut job1_cancelled = false;

        while Instant::now() < deadline && !job2_done {
            for evt in scanner.drain_events() {
                if let ScanEvent::Finished {
                    task_id: 2,
                    cancelled,
                    ..
                } = evt
                {
                    assert!(!cancelled);
                    job2_done = true;
                }
            }
            thread::sleep(Duration::from_millis(20));
        }
        assert!(
            job2_done,
            "Job 2 was blocked by paused Job 1 — scans are not running simultaneously!"
        );

        // Verify folder 2 is marked as fully scanned, while paused/cancelled folder 1 is NOT
        {
            let scanned = db.lock().unwrap().scanned_folders_set();
            assert!(scanned.contains(&crate::catalog::normalize_dir_key(&s2)));
            assert!(!scanned.contains(&crate::catalog::normalize_dir_key(&s1)));
        }

        // Now cancel paused job 1 and ensure it exits cleanly as cancelled
        ctrl1.cancelled.store(true, Ordering::SeqCst);
        ctrl1.paused.store(false, Ordering::SeqCst);
        let deadline2 = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline2 && !job1_done {
            for evt in scanner.drain_events() {
                if let ScanEvent::Finished {
                    task_id: 1,
                    cancelled,
                    ..
                } = evt
                {
                    job1_done = true;
                    job1_cancelled = cancelled;
                }
            }
            thread::sleep(Duration::from_millis(20));
        }
        assert!(
            job1_done && job1_cancelled,
            "Paused Job 1 did not cancel cleanly!"
        );

        let _ = std::fs::remove_dir_all(&tmp);
    }
}
