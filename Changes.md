# Changelog

All notable changes to **ThumbCraft Studio** are documented in this file.

## [1.0.1] - 2026-12-08

### Added
- **Windows Explorer–Compatible Clipboard (`Ctrl+C`, `Ctrl+X`, `Ctrl+V`)**: Native Win32 `CF_HDROP` + `Preferred DropEffect` clipboard support so files and folders can be copied, cut, and pasted seamlessly within ThumbCraft and across Windows Explorer, with Explorer-style collision naming (`name - Copy.ext`) and automatic catalog DB path updates on move.
- **Empty-Space Right-Click Context Menu**: Right-clicking empty space in Thumbnails, Details, Filmstrip, or empty folders opens a drop-down menu with **Copy**, **Cut**, **Paste**, **Refresh**, **Remake** (Folder & Tree), **Add/Remove Favorites**, **Open Folder in Explorer**, and **Select All**.
- **Known File Types Settings Tab**: New **File Types** tab in Preferences listing all built-in supported extensions alongside an option to add custom file types and configure associated external programs (with optional CLI arguments / `{file}` placeholder) used on Double-Click / Open Externally.
- **Marquee Box Multi-Select**: Replaced left-click drag scrolling with a marquee selection box in empty space — `Left-Click & Drag` to select, `Shift+Drag` to add to selection, and `Alt+Drag` to remove from selection, with automatic edge scrolling. Empty space includes the area underneath each thumbnail's Star Rating in Thumbnails view and anything to the right of the File Name in Details view.
- **Resizable Thumbnails in Details View**: Resize Details view thumbnails smoothly (`20px–160px`) using either the toolbar size slider or by dragging the `Thumb` column divider.
- **Customizable External App Hotkeys (`Alt+0`–`Alt+9`)**: Configure up to 10 external applications in **Preferences → App Hotkeys** (and launch via hotkey in the viewer/lightbox or Right-Click → **Open With**).
- **1000ms Type-Ahead File Jump**: Typing letters in the file viewer jumps to matching filenames and refines with consecutive keystrokes within a 1000ms timeout, automatically scrolling the active view to the matched file.
- **OpenType & TrueType Font Support (`.otf`, `.ttf`)**: Native font specimen thumbnails, full typographic preview sheets, glyph-grid fallback for symbol/non-Latin fonts, and OpenType metadata/keyword indexing.
- **Search Clear Button (`X`)**: Replaced the `DB` button next to the Search bar with an `X` button to clear the search query (and exit DB search view back to the folder); pressing `Enter` in the Search bar continues to run full-database search.

### Improved
- **Word-by-Word & Quoted Phrase Search**: Unquoted search words now match independently as AND keywords across filename, type, keywords, annotations, and metadata; wrap words in `"quotes"` for exact verbatim phrase matching (with `-word` / `-"phrase"` exclusions).
- **Refined `Sort By: Similarity` Algorithm**: Upgraded perceptual comparison with alpha-over-white compositing, 2D (horizontal + vertical) gradient hashes, contrast-normalized shape correlation, opponent Lab spatial + palette quantiles, foreground dominant chromaticity, and OPTICS/Prim reachability clustering with 2-opt local polish (100% compatible with existing catalog signatures).
- **Keyboard Shortcuts**: Moved **Find Similar Images** to `Ctrl+Shift+S` so all ten `Alt+0`–`Alt+9` slots are available for custom applications.

### Fixed
- Fixed vertical smear and alpha edge fringing when CPU-downscaling portrait thumbnails.
- Fixed JPEG XL (`.jxl`) thumbnail encoding/decoding reliability for multi-group RGBA images.
- Fixed **Reveal in Windows Explorer** using native `SHOpenFolderAndSelectItems` so files with spaces, commas, or brackets highlight accurately instead of opening the Documents folder.
- Fixed Details view row layout so all visible files display cleanly at any resized thumbnail size.
- Fixed click+drag becoming unresponsive after external OLE drag-and-drop and `Alt+Tab` restore by caching ThumbCraft's native `HWND` for reliable post-drag `WM_LBUTTONUP` cleanup, querying real OS `Alt` state during drags/marquee, and resetting/self-healing stale pointer state on focus restore.
- Fixed slow `.cdr` opening and duplicate CorelDRAW instances by routing CorelDRAW files and `CorelDrw.exe` launches directly into any running CorelDRAW instance via COM Automation (`GetActiveObject` → `OpenDocument`, with `CORELDRW_MOS` DDE fallback) on a non-blocking background thread.

---

## [1.0.0] - 2026-11-23

### Initial Release
- **5-Pane Dockable Workspace** with 5 layout presets, 4 themes (*Classic Light*, *Studio Neutral*, *Darkroom*, *High Contrast*), and Thumbnail Grid / Details Table / Filmstrip views.
- **SQLite WAL + FTS5 Catalog & Blob Packfile (`.tcdb` + `.tcdb.pack`)** with lazy parallel packfile reads, streamed work-stealing folder/tree scanning, database compaction, orphan cleanup, and automatic v1 `.tcdb` migration.
- **Hybrid GPU (`wgpu`) + Multi-Core CPU (`rayon`) Indexing** with off-thread texture decoding and virtualized scrolling.
- **Pure-Rust + Ghostscript Format Support**: `.cdr`/`.cmx`/`.ccx`/`.pat`, `.cpt`, `.psd`/`.psb`, `.pdf`/`.ai`/`.eps`/`.ps`/`.prn`, `.avif`/`.webp`/`.jxl`, `.svg`/`.svgz`, `.dds`, `.png`/`.jpg`/`.gif`/`.bmp`/`.tif`/`.ico`/`.tga`/`.pnm`/`.qoi`/`.hdr`/`.exr`, plus native Windows Shell icons for other file types.
- **Visual Similarity Search & MD5 Exact Duplicate Detection** across Current Folder, Current Tree, or Entire Database.
- **Keyword & Metadata Management** (XMP / EXIF / Windows Explorer `XPKeywords` / CDR metadata sync, ratings, annotations, galleries, and technical header inspection).
- **Workflow Features**: Multi-file Windows OLE drag-and-drop (`CF_HDROP`), multi-file Copy/Move to Folder, safe Rename with extension-change warning, live folder watcher, and an **Auto-Scan ON/OFF** toggle.
