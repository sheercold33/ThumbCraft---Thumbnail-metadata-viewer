use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[allow(dead_code)]
pub const DEFAULT_THUMB_WIDTH: u32 = 100;
#[allow(dead_code)]
pub const DEFAULT_THUMB_HEIGHT: u32 = 100;
#[allow(dead_code)]
pub const DEFAULT_THUMB_JPEG_QUALITY: u8 = 65;
pub const DEFAULT_THUMB_QUALITY: u8 = 80;
pub const DEFAULT_THUMB_CACHE_DIM: u32 = 120;

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ThumbFormat {
    #[default]
    Webp,
    Jxl,
    Jpg,
    Png,
}

impl ThumbFormat {
    pub fn label(&self) -> &'static str {
        match self {
            Self::Webp => "WEBP (Recommended)",
            Self::Jxl => "JXL (JPEG XL)",
            Self::Jpg => "JPG (JPEG)",
            Self::Png => "PNG (Lossless)",
        }
    }

    pub fn short_name(&self) -> &'static str {
        match self {
            Self::Webp => "WEBP",
            Self::Jxl => "JXL",
            Self::Jpg => "JPG",
            Self::Png => "PNG",
        }
    }

    pub fn ext_tag(&self) -> &'static str {
        match self {
            Self::Webp => "webp",
            Self::Jxl => "jxl",
            Self::Jpg => "jpg",
            Self::Png => "png",
        }
    }

    pub fn supports_quality(&self) -> bool {
        !matches!(self, Self::Png)
    }

    pub fn all() -> &'static [Self] {
        &[Self::Webp, Self::Jxl, Self::Jpg, Self::Png]
    }
}

fn default_thumb_quality() -> u8 {
    DEFAULT_THUMB_QUALITY
}

fn default_thumb_cache_dim() -> u32 {
    DEFAULT_THUMB_CACHE_DIM
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SearchScope {
    #[default]
    EntireDatabase,
    CurrentTree,
    CurrentFolder,
}

impl SearchScope {
    pub fn label(&self) -> &'static str {
        match self {
            Self::EntireDatabase => "Entire Database",
            Self::CurrentTree => "Current Tree",
            Self::CurrentFolder => "Current Folder",
        }
    }

    pub fn all() -> &'static [Self] {
        &[Self::EntireDatabase, Self::CurrentTree, Self::CurrentFolder]
    }
}
#[allow(dead_code)]
pub const DEFAULT_TREE_PANE_WIDTH: f32 = 220.0;
#[allow(dead_code)]
pub const DEFAULT_PREVIEW_PANE_HEIGHT: f32 = 210.0;
#[allow(dead_code)]
pub const DEFAULT_INFO_PANE_WIDTH: f32 = 275.0;
#[allow(dead_code)]
pub const DEFAULT_TASKS_PANE_HEIGHT: f32 = 155.0;

pub const GS_MIN_DPI: u32 = 50;
pub const GS_MAX_DPI: u32 = 1440;
pub const GS_DPI_PRESETS: &[u32] = &[50, 72, 100, 150, 200, 300, 600];
pub const GS_MIN_REVISION: u32 = 800;
pub const GS_HEADER_PEEK_BYTES: usize = 200;
pub const GS_DPI_TO_PPM_FACTOR: f64 = 39.37;
pub const GS_DEFAULT_THUMB_DPI: u32 = 100;
pub const GS_DEFAULT_PREVIEW_DPI: u32 = 150;
pub const GS_DEFAULT_FULL_DPI: u32 = 300;
pub const GS_DEFAULT_AA_BITS: u8 = 4;
pub const GS_DEFAULT_COLOR_DEPTH: u8 = 24;
pub const MAX_MD5_FILE_KB: u64 = 16384; // 16 MB cap for automatic MD5 hashing

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum AppTheme {
    ClassicLight,
    StudioNeutral,
    Darkroom,
    HighContrast,
}

impl AppTheme {
    pub fn label(&self) -> &'static str {
        match self {
            Self::ClassicLight => "Classic Light",
            Self::StudioNeutral => "Studio Neutral",
            Self::Darkroom => "Darkroom",
            Self::HighContrast => "High Contrast",
        }
    }

    pub fn all() -> &'static [Self] {
        &[
            Self::ClassicLight,
            Self::StudioNeutral,
            Self::Darkroom,
            Self::HighContrast,
        ]
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum LayoutPreset {
    ClassicFivePane,
    ExplorerCompact,
    LightTable,
    Filmstrip,
    MetadataFocus,
}

impl LayoutPreset {
    pub fn label(&self) -> &'static str {
        match self {
            Self::ClassicFivePane => "Classic 5-Pane",
            Self::ExplorerCompact => "Explorer Compact",
            Self::LightTable => "Light Table",
            Self::Filmstrip => "Filmstrip Studio",
            Self::MetadataFocus => "Metadata & Keywords",
        }
    }

    pub fn all() -> &'static [Self] {
        &[
            Self::ClassicFivePane,
            Self::ExplorerCompact,
            Self::LightTable,
            Self::Filmstrip,
            Self::MetadataFocus,
        ]
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ViewMode {
    Thumbnails,
    Details,
    Filmstrip,
}

impl ViewMode {
    pub fn label(&self) -> &'static str {
        match self {
            Self::Thumbnails => "Thumbnails",
            Self::Details => "Details",
            Self::Filmstrip => "Filmstrip",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SortField {
    Name,
    FileType,
    Size,
    Modified,
    Dimensions,
    Rating,
    KeywordCount,
    Similarity,
}

impl SortField {
    pub fn label(&self) -> &'static str {
        match self {
            Self::Name => "Name",
            Self::FileType => "Format",
            Self::Size => "File Size",
            Self::Modified => "Modified",
            Self::Dimensions => "Dimensions",
            Self::Rating => "Rating",
            Self::KeywordCount => "Keywords",
            Self::Similarity => "Similarity",
        }
    }

    pub fn all() -> &'static [Self] {
        &[
            Self::Name,
            Self::FileType,
            Self::Size,
            Self::Modified,
            Self::Dimensions,
            Self::Rating,
            Self::KeywordCount,
            Self::Similarity,
        ]
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CaptionOptions {
    pub show_name: bool,
    pub show_size: bool,
    pub show_dimensions: bool,
    pub show_format_badge: bool,
    pub show_rating: bool,
    pub show_keywords: bool,
}

impl Default for CaptionOptions {
    fn default() -> Self {
        Self {
            show_name: true,
            show_size: true,
            show_dimensions: true,
            show_format_badge: true,
            show_rating: true,
            show_keywords: true,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GhostscriptConfig {
    pub gs_path: String,
    pub cdr_converter_path: String,
    pub thumbnail_dpi: u32,
    pub preview_dpi: u32,
    pub full_view_dpi: u32,
    pub antialias_bits: u8,
    pub color_depth: u8,
    pub eps_crop: bool,
    pub safer_mode: bool,
}

impl Default for GhostscriptConfig {
    fn default() -> Self {
        Self {
            gs_path: crate::ghostscript::detect_ghostscript().unwrap_or_default(),
            cdr_converter_path: crate::ghostscript::detect_cdr_converter().unwrap_or_default(),
            thumbnail_dpi: GS_DEFAULT_THUMB_DPI,
            preview_dpi: GS_DEFAULT_PREVIEW_DPI,
            full_view_dpi: GS_DEFAULT_FULL_DPI,
            antialias_bits: GS_DEFAULT_AA_BITS,
            color_depth: GS_DEFAULT_COLOR_DEPTH,
            eps_crop: true,
            safer_mode: true,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UiLayoutConfig {
    pub show_tree_pane: bool,
    pub show_preview_pane: bool,
    pub show_info_pane: bool,
    pub show_tasks_pane: bool,
    pub show_toolbar: bool,
    pub show_status_bar: bool,
    pub preview_on_right: bool,
    pub tree_width: f32,
    pub preview_height: f32,
    pub info_width: f32,
    pub tasks_height: f32,
    pub card_spacing: f32,
    pub card_rounding: f32,
    pub checkerboard_alpha: bool,
}

impl Default for UiLayoutConfig {
    fn default() -> Self {
        Self {
            show_tree_pane: true,
            show_preview_pane: true,
            show_info_pane: true,
            show_tasks_pane: true,
            show_toolbar: true,
            show_status_bar: true,
            preview_on_right: false,
            tree_width: 250.0,
            preview_height: 225.0,
            info_width: 265.0,
            tasks_height: 195.0,
            card_spacing: 8.0,
            card_rounding: 4.0,
            checkerboard_alpha: false,
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct AppHotkeyEntry {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub exe_path: String,
    /// Optional CLI arguments (use `{file}` placeholder, or leave blank to append selected file path(s))
    #[serde(default)]
    pub args: String,
}

impl AppHotkeyEntry {
    pub fn is_configured(&self) -> bool {
        !self.exe_path.trim().is_empty()
    }

    pub fn display_name(&self) -> String {
        let trimmed = self.name.trim();
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
        std::path::Path::new(self.exe_path.trim())
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("Application")
            .to_string()
    }
}

fn default_app_hotkeys() -> [AppHotkeyEntry; 10] {
    std::array::from_fn(|_| AppHotkeyEntry::default())
}

pub fn default_details_thumb_size() -> f32 {
    32.0
}

/// Normalizes a file extension input (e.g. `".PSD"`, `"*.blend"`, `" cdr "`) to clean lowercase (`"psd"`).
pub fn normalize_ext(raw: &str) -> String {
    raw.trim()
        .trim_start_matches('*')
        .trim_start_matches('.')
        .trim()
        .to_ascii_lowercase()
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct FileTypeAssociation {
    /// Lowercase file extension without leading dot (e.g. `"cdr"`, `"psd"`, `"blend"`)
    pub extension: String,
    /// Optional human-readable description (e.g. `"Blender 3D Project"`)
    #[serde(default)]
    pub description: String,
    /// Associated external program path (empty = Windows default shell association)
    #[serde(default)]
    pub program_path: String,
    /// Optional CLI arguments (supports `{file}` placeholder, or blank to append file path(s))
    #[serde(default)]
    pub args: String,
    /// `true` if added by the user; `false` for built-in known file types
    #[serde(default)]
    pub is_custom: bool,
}

impl FileTypeAssociation {
    pub fn has_program(&self) -> bool {
        !self.program_path.trim().is_empty()
    }

    pub fn program_display_name(&self) -> String {
        std::path::Path::new(self.program_path.trim().trim_matches('"'))
            .file_stem()
            .and_then(|s| s.to_str())
            .filter(|s| !s.is_empty())
            .unwrap_or("Application")
            .to_string()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppSettings {
    pub theme: AppTheme,
    pub layout: UiLayoutConfig,
    pub view_mode: ViewMode,
    pub thumb_size: f32,
    #[serde(default = "default_details_thumb_size")]
    pub details_thumb_size: f32,
    pub sort_field: SortField,
    pub sort_descending: bool,
    pub captions: CaptionOptions,
    pub ghostscript: GhostscriptConfig,
    pub include_subfolders: bool,
    pub auto_extract_cdr_keywords: bool,
    pub last_folder: Option<String>,
    #[serde(default)]
    pub thumb_format: ThumbFormat,
    #[serde(default = "default_thumb_quality")]
    pub thumb_quality: u8,
    #[serde(default = "default_thumb_cache_dim")]
    pub thumb_cache_dim: u32,
    #[serde(default)]
    pub favorite_folders: Vec<String>,
    #[serde(default)]
    pub custom_db_path: Option<String>,
    #[serde(default)]
    pub search_scope: SearchScope,
    #[serde(default)]
    pub auto_clear_completed_tasks: bool,
    #[serde(default = "default_true")]
    pub write_keywords_to_files: bool,
    #[serde(default = "default_true")]
    pub use_gpu_acceleration: bool,
    #[serde(default)]
    pub cpu_worker_threads: usize,
    #[serde(default = "default_true")]
    pub auto_scan: bool,
    #[serde(default = "default_app_hotkeys")]
    pub app_hotkeys: [AppHotkeyEntry; 10],
    #[serde(default)]
    pub file_type_associations: Vec<FileTypeAssociation>,
}

impl Default for AppSettings {
    fn default() -> Self {
        Self {
            theme: AppTheme::ClassicLight,
            layout: UiLayoutConfig::default(),
            view_mode: ViewMode::Thumbnails,
            thumb_size: 120.0,
            details_thumb_size: default_details_thumb_size(),
            sort_field: SortField::Name,
            sort_descending: false,
            captions: CaptionOptions::default(),
            ghostscript: GhostscriptConfig::default(),
            include_subfolders: false,
            auto_extract_cdr_keywords: true,
            last_folder: None,
            thumb_format: ThumbFormat::Webp,
            thumb_quality: DEFAULT_THUMB_QUALITY,
            thumb_cache_dim: DEFAULT_THUMB_CACHE_DIM,
            favorite_folders: Vec::new(),
            custom_db_path: None,
            search_scope: SearchScope::EntireDatabase,
            auto_clear_completed_tasks: false,
            write_keywords_to_files: true,
            use_gpu_acceleration: true,
            cpu_worker_threads: 0,
            auto_scan: true,
            app_hotkeys: default_app_hotkeys(),
            file_type_associations: Vec::new(),
        }
    }
}

impl AppSettings {
    pub fn apply_preset(&mut self, preset: LayoutPreset) {
        match preset {
            LayoutPreset::ClassicFivePane => {
                self.layout.show_tree_pane = true;
                self.layout.show_preview_pane = true;
                self.layout.show_info_pane = true;
                self.layout.show_tasks_pane = true;
                self.layout.preview_on_right = false;
                self.view_mode = ViewMode::Thumbnails;
            }
            LayoutPreset::ExplorerCompact => {
                self.layout.show_tree_pane = true;
                self.layout.show_preview_pane = false;
                self.layout.show_info_pane = false;
                self.layout.show_tasks_pane = false;
                self.view_mode = ViewMode::Thumbnails;
            }
            LayoutPreset::LightTable => {
                self.layout.show_tree_pane = false;
                self.layout.show_preview_pane = false;
                self.layout.show_info_pane = false;
                self.layout.show_tasks_pane = false;
                self.view_mode = ViewMode::Thumbnails;
                self.thumb_size = 180.0;
            }
            LayoutPreset::Filmstrip => {
                self.layout.show_tree_pane = true;
                self.layout.show_preview_pane = false;
                self.layout.show_info_pane = true;
                self.layout.show_tasks_pane = false;
                self.view_mode = ViewMode::Filmstrip;
            }
            LayoutPreset::MetadataFocus => {
                self.layout.show_tree_pane = true;
                self.layout.show_preview_pane = true;
                self.layout.show_info_pane = true;
                self.layout.show_tasks_pane = true;
                self.layout.preview_on_right = true;
                self.layout.info_width = 330.0;
                self.view_mode = ViewMode::Details;
            }
        }
    }

    pub fn settings_path() -> PathBuf {
        let mut dir = std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(|d| d.to_path_buf()))
            .unwrap_or_else(|| PathBuf::from("."));
        dir.push("thumbcraft_settings.json");
        dir
    }

    pub fn load() -> Self {
        let path = Self::settings_path();
        if let Ok(raw) = std::fs::read_to_string(&path) {
            if let Ok(mut settings) = serde_json::from_str::<Self>(&raw) {
                if settings.ghostscript.gs_path.is_empty() {
                    settings.ghostscript.gs_path =
                        crate::ghostscript::detect_ghostscript().unwrap_or_default();
                }
                settings.ghostscript.thumbnail_dpi =
                    crate::ghostscript::clamp_dpi(settings.ghostscript.thumbnail_dpi);
                settings.ghostscript.preview_dpi =
                    crate::ghostscript::clamp_dpi(settings.ghostscript.preview_dpi);
                settings.ghostscript.full_view_dpi =
                    crate::ghostscript::clamp_dpi(settings.ghostscript.full_view_dpi);
                return settings;
            }
        }
        Self::default()
    }

    pub fn save(&self) {
        let path = Self::settings_path();
        if let Ok(json) = serde_json::to_string_pretty(self) {
            let _ = std::fs::write(path, json);
        }
    }

    /// Returns the configured external program association for `ext` (case-insensitive), if any.
    pub fn find_file_type_program(&self, ext: &str) -> Option<&FileTypeAssociation> {
        let norm = normalize_ext(ext);
        if norm.is_empty() {
            return None;
        }
        self.file_type_associations
            .iter()
            .find(|a| a.extension.eq_ignore_ascii_case(&norm) && a.has_program())
    }

    /// Inserts or updates a file type association entry (normalized lowercase extension).
    pub fn upsert_file_type(&mut self, mut entry: FileTypeAssociation) {
        entry.extension = normalize_ext(&entry.extension);
        if entry.extension.is_empty() {
            return;
        }
        if let Some(existing) = self
            .file_type_associations
            .iter_mut()
            .find(|a| a.extension.eq_ignore_ascii_case(&entry.extension))
        {
            if !entry.description.trim().is_empty() {
                existing.description = entry.description;
            }
            existing.program_path = entry.program_path;
            existing.args = entry.args;
            if entry.is_custom {
                existing.is_custom = true;
            }
        } else {
            self.file_type_associations.push(entry);
            self.file_type_associations
                .sort_by(|a, b| a.extension.cmp(&b.extension));
        }
    }

    /// Removes a custom file type entry (or clears the program override for a built-in extension).
    pub fn remove_file_type_entry(&mut self, ext: &str) {
        let norm = normalize_ext(ext);
        self.file_type_associations
            .retain(|a| !a.extension.eq_ignore_ascii_case(&norm));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn app_hotkeys_roundtrip_and_default_fallback() {
        let mut settings = AppSettings::default();
        assert_eq!(settings.app_hotkeys.len(), 10);
        assert!(!settings.app_hotkeys[1].is_configured());

        settings.app_hotkeys[1] = AppHotkeyEntry {
            name: "Photoshop".to_string(),
            exe_path: r"C:\Program Files\Adobe\Photoshop.exe".to_string(),
            args: String::new(),
        };
        settings.app_hotkeys[2] = AppHotkeyEntry {
            name: String::new(),
            exe_path: r"C:\Tools\IrfanView\i_view64.exe".to_string(),
            args: "{file}".to_string(),
        };

        assert!(settings.app_hotkeys[1].is_configured());
        assert_eq!(settings.app_hotkeys[1].display_name(), "Photoshop");
        assert_eq!(settings.app_hotkeys[2].display_name(), "i_view64");

        let json = serde_json::to_string(&settings).unwrap();
        let decoded: AppSettings = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded.app_hotkeys[1], settings.app_hotkeys[1]);
        assert_eq!(decoded.app_hotkeys[2], settings.app_hotkeys[2]);

        // Verify legacy settings JSON without `app_hotkeys` loads cleanly with 10 empty slots
        let mut val: serde_json::Value = serde_json::from_str(&json).unwrap();
        val.as_object_mut().unwrap().remove("app_hotkeys");
        let legacy_decoded: AppSettings = serde_json::from_value(val).unwrap();
        assert_eq!(legacy_decoded.app_hotkeys.len(), 10);
        assert!(legacy_decoded.app_hotkeys.iter().all(|e| !e.is_configured()));
        assert!((legacy_decoded.details_thumb_size - 32.0).abs() < 0.01);
        assert!(legacy_decoded.file_type_associations.is_empty());
    }

    #[test]
    fn file_type_associations_normalize_lookup_and_roundtrip() {
        assert_eq!(normalize_ext("  *.BLEND "), "blend");
        assert_eq!(normalize_ext(".CDR"), "cdr");

        let mut settings = AppSettings::default();
        settings.upsert_file_type(FileTypeAssociation {
            extension: ".CDR".to_string(),
            description: "CorelDRAW".to_string(),
            program_path: r"C:\Corel\CorelDRW.exe".to_string(),
            args: String::new(),
            is_custom: false,
        });
        settings.upsert_file_type(FileTypeAssociation {
            extension: "*.afdesign".to_string(),
            description: "Affinity Designer".to_string(),
            program_path: r"C:\Affinity\Designer.exe".to_string(),
            args: "--open {file}".to_string(),
            is_custom: true,
        });

        let cdr = settings.find_file_type_program("cdr").expect("cdr assoc");
        assert_eq!(cdr.program_display_name(), "CorelDRW");
        let afd = settings
            .find_file_type_program(".AFDESIGN")
            .expect("afdesign assoc");
        assert_eq!(afd.args, "--open {file}");
        assert!(settings.find_file_type_program("png").is_none());

        settings.remove_file_type_entry("afdesign");
        assert!(settings.find_file_type_program("afdesign").is_none());
    }
}
