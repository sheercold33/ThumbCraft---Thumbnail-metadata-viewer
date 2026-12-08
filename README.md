# ThumbCraft Studio

A fast, native desktop media browser, thumbnail cataloger, and metadata manager built in Rust with `egui`/`eframe`, GPU-accelerated `wgpu` compute downscaling, and optional Ghostscript rendering.

---

## Features

- **5-Pane Dockable Workspace** — Folder / Keyword / Gallery tree, live Preview pane, central Thumbnail Grid / Details Table / Filmstrip view, File Info & Keywords inspector, and Background Tasks & Log pane. Includes 5 layout presets and 4 color themes (*Classic Light*, *Studio Neutral*, *Darkroom*, *High Contrast*).
- **SQLite WAL + FTS5 Catalog & Blob Packfile (`.tcdb` + `.tcdb.pack`)** — Stores relational metadata, covering indexes, 120-byte binary perceptual fingerprints, MD5 hashes, keywords, ratings, annotations, and an FTS5 trigram full-text index in SQLite WAL mode (`thumbcraft.tcdb`, zero external dependencies via OS `winsqlite3.dll`), paired with an append-only compressed thumbnail packfile (`thumbcraft.tcdb.pack`) for lock-free parallel scroll reads and on-demand **Compact Database** cleanup. Seamlessly migrates existing v1 `.tcdb` databases on first open.
- **Hybrid GPU + Multi-Core CPU Indexing** — Offloads large raster downscaling (`>= 0.5 MP`) to a `wgpu` WGSL compute shader while decoding smaller assets in parallel across CPU cores via `rayon`, with off-thread thumbnail texture decoding and virtualized scrolling for large folders.
- **Broad Format Support (Pure-Rust + Ghostscript)**:
  - **CorelDRAW & Corel PHOTO-PAINT**: `.cdr`, `.cmx`, `.ccx`, `.pat` (ZIP X4+ & RIFF v3–v13, legacy v2 `WL`, `@CorelBMF`, damaged-EOCD ZIP recovery, embedded keyword/XMP extraction) and `.cpt` (`CPT9FILE` / `CPT7`–`8` tiled delta-UP decompression with thumbnail + full-resolution + alpha mask support).
  - **Adobe Photoshop**: `.psd`, `.psb` (native composite & RLE/raw layer reader + XMP keywords).
  - **PostScript / PDF / Illustrator**: `.pdf`, `.ai`, `.eps`, `.epsi`, `.epsf`, `.ps`, `.prn` via Ghostscript (with configurable Thumbnail / Preview / Full-View DPI, bounding-box DPI capping for oversized artwork, and multi-page navigation).
  - **Modern & Common Raster**: `.webp`, `.avif`, `.jxl`, `.png`, `.jpg`/`.jpeg`, `.gif` (multi-frame), `.bmp`/`.dib` (including OS/2 v2 64-byte headers), `.tif`/`.tiff`, `.ico`/`.cur`, `.tga`, `.pnm`/`.ppm`/`.pgm`/`.pbm`, `.qoi`, `.hdr`, `.exr`.
  - **DirectDraw Surface (`.dds`)**: Pure-Rust decoder supporting uncompressed bitmask RGB/RGBA/Luminance/Alpha/BumpDuDv, `DXT1`–`DXT5`, `ATI1`/`BC4`, `ATI2`/`BC5`, `BC7`, DX10 extended headers, half/full float, and `YUY2`/`UYVY`.
  - **Vector**: `.svg`, `.svgz` via `resvg`.
  - **Fonts**: `.otf` (OpenType CFF/CFF2) and `.ttf` (TrueType) via `ttf-parser` + `tiny-skia` (anti-aliased specimen thumbnails, full typographic specimen sheets in Preview/Lightbox, automatic glyph-grid rendering for symbol/dingbat/non-Latin fonts, and OpenType metadata + keyword indexing).
  - **All Other File Types**: Displayed in the browser using native Windows Shell file icons without bloating the catalog database.
  - **Resilient Fallback Decoding**: Content-based magic-byte sniffing handles misnamed extensions (e.g., WebP saved as `.jpg`, PNG saved as `.webp`) and partial recovery for truncated GIF, PNG, and JPEG streams.
- **Visual Similarity & Duplicate Finding** — Perceptual 2D gradient (H+V dHash), contrast-normalized shape correlation, opponent Lab spatial & palette quantiles, and foreground chromaticity similarity search (configurable threshold & color weight), **Sort by Similarity** (OPTICS/Prim cluster ordering + 2-opt polish), and capped MD5 exact-duplicate detection across Current Folder, Current Tree, or Entire Database.
- **Keywords & Metadata** — Reads and writes keywords to both the `.tcdb` catalog and embedded file metadata (XMP / EXIF / Windows Explorer `XPKeywords` / CDR metadata). Inspects Dimensions (with Megapixels), Subsampling, Estimated Quality, Bits Per Channel, and DPI.
- **Workflow & Windows Integration** — Native Windows `CF_HDROP` clipboard Copy/Cut/Paste (`Ctrl+C` / `Ctrl+X` / `Ctrl+V`, fully interoperable with Windows Explorer), empty-space right-click menu (Copy, Cut, Paste, Refresh, Remake Folder/Tree, Add to Favorites), marquee box multi-select (`Drag` to select, `Shift+Drag` to add, `Alt+Drag` to remove — including below Star Ratings in Thumbnails view and to the right of File Name in Details view), resizable Details view thumbnails, Known File Types & Associated Programs settings tab, word-by-word keyword search (`"quotes"` for verbatim phrases, `-word` to exclude), 1000ms type-ahead jump-to-file, customizable external application hotkeys (`Alt+0`–`Alt+9`), multi-file OLE drag-and-drop, safe Rename, instant delete (`Del` / `Ctrl+D`), live folder watcher, and an **Auto-Scan ON/OFF** toggle.

---

## How It Works

### 1. Application Architecture
The application is organized into clean Rust modules under `src/`:

| Module | Responsibility |
| --- | --- |
| `src/main.rs` | Entry point, CLI flags (`[folder]`, `--screenshot`), window/icon initialization via `eframe`. |
| `src/ui/` | `egui` immediate-mode UI: `mod.rs` (app state, event polling, caching, keyboard shortcuts), `thumb_pane.rs` (virtualized Grid/Details/Filmstrip), `tree_pane.rs`, `preview_pane.rs`, `info_pane.rs`, `tasks_pane.rs`, `dialogs.rs`, `theme.rs`. |
| `src/worker.rs` | Asynchronous background pipelines: `BackgroundWorker` (folder-level batch metadata lookups), `FolderScanner` (streamed work-stealing Scan Folder / Scan Tree / `F3` rebuild pipeline with pause/resume/cancel), `PreviewWorker` (non-blocking full preview decoding), and `ThumbDecodePool` (lock-free parallel `.pack` reads + blob-to-RGBA decoding during scroll). |
| `src/catalog.rs`, `src/sqlite_ffi.rs` | SQLite WAL + FTS5 trigram catalog (`thumbcraft.tcdb`) and append-only thumbnail packfile (`thumbcraft.tcdb.pack`) with automatic v1 migration, batched transactional upserts, global FTS5 search, visual similarity/duplicate indexing, and compaction (`prune_dangling_records` + packfile rewrite + SQLite `VACUUM`). |
| `src/decoder.rs` | Format router, thumbnail encoder/decoder (`WEBP`, `JXL`, `JPG`, `PNG`), image filters, generous-limit reader, magic-byte sniffer, and truncated GIF/PNG/JPEG recovery. |
| `src/cdr.rs`, `src/cpt.rs`, `src/dds.rs`, `src/psd.rs`, `src/font.rs` | Pure-Rust format parsers and decoders for CorelDRAW, Corel PHOTO-PAINT, DirectDraw Surface, Photoshop, and OpenType/TrueType font files. |
| `src/ghostscript.rs` | Ghostscript CLI auto-detection, page counting, DPI clamping, and EPS/PDF/PS rendering. |
| `src/gpu_accel.rs` | `wgpu` compute shader downscaler with fast multi-core CPU box-filter fallback. |
| `src/image_meta.rs` | Fast header-only technical metadata probe (JPEG DQT quality & chroma subsampling, PNG/TIFF/BMP/PSD/CPT/DDS bit depth & DPI). |
| `src/similarity.rs` | Perceptual `VisualSignature` (64-bit dHash + 8×8 luma + 4×4 RGB), similarity clustering/sorting, and pure-Rust RFC 1321 MD5. |
| `src/keyword_writer.rs` | Writes keywords back into supported media files for Windows Explorer compatibility. |
| `src/drag_drop.rs`, `src/shell_icon.rs`, `src/folder_watch.rs` | Windows OLE drag-and-drop (`CF_HDROP`), Shell file icon extraction (`SHGetFileInfoW`), and live filesystem change watching. |

### 2. Data Flow & Performance Pipeline
1. **Folder Navigation**: Opening a folder collects file paths and raw `(len, mtime)` metadata directly from OS `DirEntry` listings and submits supported media paths to `BackgroundWorker` (or loads cached entries only when **Auto-Scan** is OFF).
2. **Batch Cache Lookup vs. Streaming Decoding**: `BackgroundWorker` fetches an entire folder's cached metadata and packfile `BlobLoc` offsets in one indexed SQLite query (zero disk blob reads on open). Background scans use a streamed work-stealing pipeline (`DirEntry` walk -> batched SQLite skip -> parallel decode/resize -> single SQLite transaction commit).
3. **Virtualized Lazy-Blob UI Rendering**: `thumb_pane.rs` renders only visible rows (`show_rows`) and streams compressed thumbnail bytes on demand from `thumbcraft.tcdb.pack` through a lock-free `PackHandle` + `ThumbDecodePool`, keeping an LRU cap on live GPU textures so folders with tens of thousands of images open instantaneously.
4. **Global FTS5 Search & Persistence**: Press **Enter** in the toolbar search box to run an instant SQLite FTS5 trigram search across filenames, keywords, annotations, and paths (supporting substrings, multi-word AND, `"phrases"`, and `-exclusions`), or click **X** to clear the search. Settings are saved in `thumbcraft_settings.json`, and the catalog defaults to `thumbcraft.tcdb` + `thumbcraft.tcdb.pack`.

---

## Building From Source

### Prerequisites
- **Rust toolchain** (1.80+ recommended, edition 2021) — install via [rustup.rs](https://rustup.rs/).
- **Windows 10/11 (x86_64)** (primary target; includes native Win32 OLE drag-and-drop, Shell icons, and COFF `.rsrc` icon embedding in `build.rs` with no external `rc.exe` required).
- **Optional — GPL Ghostscript** (8.00+ / 10.x): Required only for rendering `.pdf`, `.ai`, `.eps`, `.ps`, and `.prn` files. Install from [ghostscript.com](https://www.ghostscript.com/) — ThumbCraft auto-detects `gswin64c.exe` / `gswin32c.exe` from standard install paths or `PATH`.
- **Optional — Inkscape or LibreOffice**: Can be configured in **Preferences → Ghostscript & CDR** for full vector CDR → PDF → Ghostscript rendering (native CDR embedded previews and keyword extraction work without any external tool).

### Build & Run

```powershell
# Run the full unit test suite
cargo test

# Build and run the debug build
cargo run

# Build an optimized release executable
cargo build --release
```

The release binary is created at:

```text
target\release\thumbcraft.exe
```

You can optionally pass a starting folder path on the command line:

```powershell
.\target\release\thumbcraft.exe "C:\Path\To\Your\Images"
```

---

## Keyboard Shortcuts

| Shortcut | Action |
| --- | --- |
| `Ctrl+C` / `Ctrl+X` / `Ctrl+V` | Copy / Cut / Paste selected file(s) (interoperable with Windows Explorer) |
| `Drag` / `Shift+Drag` / `Alt+Drag` | Marquee box multi-select (replace / add / remove) in empty space |
| `Ctrl+Enter` | Open selected item in full-screen Lightbox viewer |
| `Shift+Enter` / Double-Click | Open selected item in default external application |
| `Alt+Enter` | Show File Info & Keywords pane |
| `F2` | Rename selected file (auto-selects filename stem) |
| `F3` | Rebuild thumbnail(s) for selected file(s) |
| `Del` / `Ctrl+D` | Delete selected file(s) |
| `Shift+Alt+F3` | Scan current folder |
| `Ctrl+Shift+F3` | Scan current folder tree recursively |
| `Alt+0` – `Alt+9` | Open selected file(s) in user-configured external application (Preferences → **App Hotkeys**) |
| `Ctrl+Shift+S` | Find Visually Similar Images |
| `Alt+Y` | Open Preferences |
| Type letters in viewer | Type-ahead jump to matching filename prefix (1000ms timeout between keystrokes) |
| `←` / `→` / `Esc` | Navigate / close Lightbox viewer |
