//! Native OpenType (`.otf`) and TrueType (`.ttf`) font parser and vector specimen renderer.
//!
//! Uses `ttf-parser` to parse TrueType (`glyf`) and OpenType CFF/CFF2 outlines, metrics, kerning,
//! and `name` / `OS/2` metadata tables, and `tiny-skia` to render anti-aliased vector thumbnails
//! and high-resolution typographic specimen sheets (with automatic glyph-grid fallback for symbol,
//! dingbat, icon, and non-Latin fonts).

use image::{DynamicImage, ImageBuffer, Rgba};
use std::collections::BTreeMap;
use tiny_skia::{Color, FillRule, Paint, PathBuilder, Pixmap, Rect, Transform};
use ttf_parser::{Face, GlyphId, OutlineBuilder};

/// Magic-byte check for TrueType (`\0\x01\0\0`, `true`) and OpenType CFF (`OTTO`).
pub fn is_font_magic(bytes: &[u8]) -> bool {
    bytes.len() >= 12
        && (bytes.starts_with(b"OTTO")
            || bytes.starts_with(&[0x00, 0x01, 0x00, 0x00])
            || bytes.starts_with(b"true"))
}

pub struct FontParsed {
    pub image: DynamicImage,
    pub width: u32,
    pub height: u32,
    pub metadata: BTreeMap<String, String>,
    pub keywords: Vec<String>,
    pub source_note: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FontRenderSize {
    Thumbnail,
    Preview,
    FullView,
}

impl FontRenderSize {
    fn dims(self) -> (u32, u32) {
        match self {
            Self::Thumbnail => (320, 240),
            Self::Preview => (1024, 768),
            Self::FullView => (1600, 1200),
        }
    }
}

struct SkiaOutlineBuilder {
    pb: PathBuilder,
    has_ops: bool,
}

impl SkiaOutlineBuilder {
    fn new() -> Self {
        Self {
            pb: PathBuilder::new(),
            has_ops: false,
        }
    }

    fn finish(self) -> Option<tiny_skia::Path> {
        if !self.has_ops {
            return None;
        }
        self.pb.finish()
    }
}

impl OutlineBuilder for SkiaOutlineBuilder {
    fn move_to(&mut self, x: f32, y: f32) {
        self.pb.move_to(x, y);
        self.has_ops = true;
    }

    fn line_to(&mut self, x: f32, y: f32) {
        self.pb.line_to(x, y);
        self.has_ops = true;
    }

    fn quad_to(&mut self, x1: f32, y1: f32, x: f32, y: f32) {
        self.pb.quad_to(x1, y1, x, y);
        self.has_ops = true;
    }

    fn curve_to(&mut self, x1: f32, y1: f32, x2: f32, y2: f32, x: f32, y: f32) {
        self.pb.cubic_to(x1, y1, x2, y2, x, y);
        self.has_ops = true;
    }

    fn close(&mut self) {
        self.pb.close();
    }
}

/// Parses an `.otf` or `.ttf` font buffer, extracts OpenType metadata & keywords, and renders a
/// crisp anti-aliased specimen image sized for thumbnails, preview, or full-screen lightbox.
pub fn render_font_bytes(
    bytes: &[u8],
    ext_upper: &str,
    size: FontRenderSize,
) -> Result<FontParsed, String> {
    let face = Face::parse(bytes, 0).map_err(|e| format!("Invalid font file: {e}"))?;
    let (w, h) = size.dims();

    let mut metadata = BTreeMap::new();
    let mut keywords = Vec::new();
    extract_font_metadata(&face, ext_upper, &mut metadata, &mut keywords);

    let mut pixmap = Pixmap::new(w, h).ok_or_else(|| "Failed to allocate font canvas".to_string())?;
    pixmap.fill(Color::from_rgba8(252, 252, 253, 255));

    // Decide between Latin typographic specimen vs. symbol/dingbat/non-Latin glyph grid
    let latin_caps = count_outlined_chars(&face, "ABCDEFGHKMNOPRSTUVWXYZ");
    let latin_lower = count_outlined_chars(&face, "abcdefghkmnoprstuvwxyz");
    let has_latin = latin_caps >= 6 || latin_lower >= 6;
    let has_distinct_lower = latin_lower >= 6 && has_distinct_lowercase(&face);

    let drawn_any = if has_latin {
        match size {
            FontRenderSize::Thumbnail => {
                render_latin_thumbnail(&face, &mut pixmap, has_distinct_lower)
            }
            FontRenderSize::Preview | FontRenderSize::FullView => {
                render_latin_specimen_sheet(&face, &mut pixmap, has_distinct_lower)
            }
        }
    } else {
        let (cols, rows) = match size {
            FontRenderSize::Thumbnail => (4, 3),
            FontRenderSize::Preview => (8, 6),
            FontRenderSize::FullView => (10, 7),
        };
        render_glyph_grid(&face, &mut pixmap, cols, rows)
    };

    // If Latin layout somehow produced zero strokes (e.g. broken metrics/cmap), fall back to glyph grid
    if !drawn_any {
        let (cols, rows) = match size {
            FontRenderSize::Thumbnail => (4, 3),
            FontRenderSize::Preview => (8, 6),
            FontRenderSize::FullView => (10, 7),
        };
        let _ = render_glyph_grid(&face, &mut pixmap, cols, rows);
    }

    let img = pixmap_to_dynamic_image(&pixmap)?;
    let kind_label = if bytes.starts_with(b"OTTO") {
        "OpenType CFF"
    } else {
        "TrueType"
    };
    let family = metadata
        .get("Font Family")
        .cloned()
        .unwrap_or_else(|| ext_upper.to_string());
    let style = metadata.get("Font Style").cloned().unwrap_or_default();
    let source_note = if style.is_empty() {
        format!("{kind_label} ({family})")
    } else {
        format!("{kind_label} ({family} {style})")
    };

    Ok(FontParsed {
        image: img,
        width: w,
        height: h,
        metadata,
        keywords,
        source_note,
    })
}

fn read_name_entry(face: &Face<'_>, target_id: u16) -> Option<String> {
    // Prefer English Unicode/Windows records (language_id 0x0409), then any decodable Unicode record
    let mut fallback: Option<String> = None;
    for name in face.names() {
        if name.name_id != target_id {
            continue;
        }
        let Some(s) = name.to_string() else {
            continue;
        };
        let clean = s.trim().replace('\0', "");
        if clean.is_empty() {
            continue;
        }
        if name.language_id == 0x0409 {
            return Some(clean);
        }
        if fallback.is_none() {
            fallback = Some(clean);
        }
    }
    fallback
}

fn extract_font_metadata(
    face: &Face<'_>,
    ext_upper: &str,
    metadata: &mut BTreeMap<String, String>,
    keywords: &mut Vec<String>,
) {
    let family = read_name_entry(face, ttf_parser::name_id::TYPOGRAPHIC_FAMILY)
        .or_else(|| read_name_entry(face, ttf_parser::name_id::FAMILY));
    let style = read_name_entry(face, ttf_parser::name_id::TYPOGRAPHIC_SUBFAMILY)
        .or_else(|| read_name_entry(face, ttf_parser::name_id::SUBFAMILY));
    let full_name = read_name_entry(face, ttf_parser::name_id::FULL_NAME);
    let ps_name = read_name_entry(face, ttf_parser::name_id::POST_SCRIPT_NAME);
    let version = read_name_entry(face, ttf_parser::name_id::VERSION);
    let designer = read_name_entry(face, ttf_parser::name_id::DESIGNER);
    let manufacturer = read_name_entry(face, ttf_parser::name_id::MANUFACTURER);
    let copyright = read_name_entry(face, ttf_parser::name_id::COPYRIGHT_NOTICE);

    let outline_kind = if face.tables().cff.is_some() || face.tables().cff2.is_some() {
        "OpenType (CFF / PostScript)"
    } else if face.tables().glyf.is_some() {
        "TrueType (Quadratic)"
    } else {
        "OpenType / TrueType"
    };

    metadata.insert("Render Engine".into(), format!("Native Font ({outline_kind})"));
    metadata.insert("Glyphs".into(), face.number_of_glyphs().to_string());
    metadata.insert("Units Per EM".into(), face.units_per_em().to_string());

    let weight_num = face.weight().to_number();
    let weight_label = match weight_num {
        0..=150 => "Thin",
        151..=250 => "ExtraLight",
        251..=350 => "Light",
        351..=450 => "Regular",
        451..=550 => "Medium",
        551..=650 => "SemiBold",
        651..=750 => "Bold",
        751..=850 => "ExtraBold",
        _ => "Black",
    };
    metadata.insert("Weight".into(), format!("{weight_num} ({weight_label})"));

    let mut flags = Vec::new();
    if face.is_bold() {
        flags.push("Bold");
    }
    if face.is_italic() {
        flags.push("Italic");
    } else if face.is_oblique() {
        flags.push("Oblique");
    }
    if face.is_monospaced() {
        flags.push("Monospace");
    }
    if face.is_variable() {
        flags.push("Variable");
    }
    if !flags.is_empty() {
        metadata.insert("Font Flags".into(), flags.join(", "));
    }

    if let Some(ref f) = family {
        metadata.insert("Font Family".into(), f.clone());
    }
    if let Some(ref s) = style {
        metadata.insert("Font Style".into(), s.clone());
    }
    if let Some(fnm) = full_name {
        metadata.insert("Full Name".into(), fnm);
    }
    if let Some(ps) = ps_name {
        metadata.insert("PostScript Name".into(), ps);
    }
    if let Some(v) = version {
        metadata.insert("Version".into(), v.chars().take(120).collect());
    }
    if let Some(d) = designer {
        metadata.insert("Designer".into(), d.chars().take(120).collect());
    }
    if let Some(m) = manufacturer {
        metadata.insert("Manufacturer".into(), m.chars().take(120).collect());
    }
    if let Some(c) = copyright {
        metadata.insert("Copyright".into(), c.chars().take(180).collect());
    }

    // Automatic catalog keywords for instant FTS5 search & keyword browsing
    keywords.push("font".to_string());
    if ext_upper.eq_ignore_ascii_case("OTF") {
        keywords.push("otf".to_string());
    } else if ext_upper.eq_ignore_ascii_case("TTF") {
        keywords.push("ttf".to_string());
    }
    if let Some(ref f) = family {
        if f.len() <= 64 {
            keywords.push(f.clone());
        }
    }
    for flag in flags {
        keywords.push(flag.to_ascii_lowercase());
    }
    if let Some(ref s) = style {
        for word in s.split(|c: char| !c.is_alphanumeric()) {
            let low = word.trim().to_ascii_lowercase();
            if matches!(
                low.as_str(),
                "bold"
                    | "italic"
                    | "light"
                    | "thin"
                    | "medium"
                    | "semibold"
                    | "extrabold"
                    | "black"
                    | "condensed"
                    | "narrow"
                    | "expanded"
                    | "mono"
                    | "monospace"
                    | "serif"
                    | "sans"
                    | "script"
                    | "display"
                    | "handwriting"
            ) {
                keywords.push(low);
            }
        }
    }
    crate::cdr::dedup_keywords(keywords);
}

fn glyph_has_outline(face: &Face<'_>, gid: GlyphId) -> bool {
    if gid.0 == 0 {
        return false;
    }
    let mut b = SkiaOutlineBuilder::new();
    face.outline_glyph(gid, &mut b).is_some() && b.has_ops
}

fn count_outlined_chars(face: &Face<'_>, sample: &str) -> usize {
    sample
        .chars()
        .filter(|&c| {
            face.glyph_index(c)
                .map(|gid| glyph_has_outline(face, gid))
                .unwrap_or(false)
        })
        .count()
}

fn has_distinct_lowercase(face: &Face<'_>) -> bool {
    let mut distinct = 0usize;
    for (u, l) in [('A', 'a'), ('B', 'b'), ('E', 'e'), ('G', 'g'), ('R', 'r')] {
        if let (Some(gu), Some(gl)) = (face.glyph_index(u), face.glyph_index(l)) {
            if gu != gl && glyph_has_outline(face, gl) {
                distinct += 1;
            }
        }
    }
    distinct >= 2
}

struct FontMetrics {
    ascender: f32,
    descender: f32,
    line_span: f32,
}

fn safe_font_metrics(face: &Face<'_>) -> FontMetrics {
    let upem = (face.units_per_em() as f32).max(100.0);
    let mut asc = face.ascender() as f32;
    let mut desc = face.descender() as f32;

    if asc <= 0.0 || (asc - desc) < upem * 0.4 {
        let bbox = face.global_bounding_box();
        if bbox.y_max > bbox.y_min {
            asc = (bbox.y_max as f32).max(upem * 0.75);
            desc = (bbox.y_min as f32).min(-upem * 0.2);
        } else {
            asc = upem * 0.8;
            desc = -upem * 0.2;
        }
    }
    let span = (asc - desc).max(upem * 0.6);
    FontMetrics {
        ascender: asc,
        descender: desc,
        line_span: span,
    }
}

struct LineLayout {
    glyphs: Vec<(GlyphId, f32)>,
    min_x: f32,
    max_x: f32,
    min_y: f32,
    max_y: f32,
}

fn layout_text_line(face: &Face<'_>, text: &str) -> LineLayout {
    let upem = (face.units_per_em() as f32).max(100.0);
    let space_adv = face
        .glyph_index(' ')
        .and_then(|g| face.glyph_hor_advance(g))
        .map(|a| a as f32)
        .filter(|&a| a > 0.0)
        .unwrap_or(upem * 0.30);

    let mut glyphs = Vec::with_capacity(text.len());
    let mut pen_x = 0.0f32;
    let mut prev_gid: Option<GlyphId> = None;
    let mut min_x = f32::INFINITY;
    let mut max_x = f32::NEG_INFINITY;
    let mut min_y = f32::INFINITY;
    let mut max_y = f32::NEG_INFINITY;

    for ch in text.chars() {
        if ch == ' ' {
            pen_x += space_adv;
            prev_gid = None;
            continue;
        }
        let gid = face
            .glyph_index(ch)
            .or_else(|| {
                if ch.is_ascii_lowercase() {
                    face.glyph_index(ch.to_ascii_uppercase())
                } else if ch.is_ascii_uppercase() {
                    face.glyph_index(ch.to_ascii_lowercase())
                } else {
                    None
                }
            })
            .filter(|&g| g.0 != 0);

        let Some(gid) = gid else {
            continue;
        };

        // Apply legacy kern table pair adjustment when available
        if let Some(prev) = prev_gid {
            if let Some(kern) = face.tables().kern {
                for sub in kern.subtables {
                    if sub.horizontal && !sub.variable {
                        if let Some(k) = sub.glyphs_kerning(prev, gid) {
                            pen_x += k as f32;
                            break;
                        }
                    }
                }
            }
        }

        let adv = face
            .glyph_hor_advance(gid)
            .map(|a| a as f32)
            .filter(|&a| a > 0.0)
            .unwrap_or_else(|| {
                face.glyph_bounding_box(gid)
                    .map(|bb| (bb.width() as f32).max(upem * 0.35) + upem * 0.08)
                    .unwrap_or(upem * 0.5)
            });

        if let Some(bb) = face.glyph_bounding_box(gid) {
            min_x = min_x.min(pen_x + bb.x_min as f32);
            max_x = max_x.max(pen_x + bb.x_max as f32);
            min_y = min_y.min(bb.y_min as f32);
            max_y = max_y.max(bb.y_max as f32);
        } else {
            min_x = min_x.min(pen_x);
            max_x = max_x.max(pen_x + adv);
        }

        glyphs.push((gid, pen_x));
        pen_x += adv;
        prev_gid = Some(gid);
    }

    if !min_x.is_finite() {
        min_x = 0.0;
        max_x = pen_x.max(1.0);
    }
    if !min_y.is_finite() {
        let m = safe_font_metrics(face);
        min_y = m.descender;
        max_y = m.ascender;
    }

    LineLayout {
        glyphs,
        min_x,
        max_x,
        min_y,
        max_y,
    }
}

/// Renders a laid-out text line inside `[x, y, w, h]`, scaling to fit cleanly within width and height.
fn draw_text_line_in_rect(
    face: &Face<'_>,
    pixmap: &mut Pixmap,
    text: &str,
    bounds: [f32; 4],
    center_h: bool,
    color: Color,
) -> bool {
    let [box_x, box_y, box_w, box_h] = bounds;
    let layout = layout_text_line(face, text);
    if layout.glyphs.is_empty() {
        return false;
    }

    let metrics = safe_font_metrics(face);
    let content_w = (layout.max_x - layout.min_x).max(1.0);
    let content_top = layout.max_y.max(metrics.ascender * 0.85);
    let content_bot = layout.min_y.min(metrics.descender * 0.85);
    let content_h = (content_top - content_bot).max(metrics.line_span * 0.75);

    let scale = (box_h / content_h).min(box_w / content_w);
    if !scale.is_finite() || scale <= 0.0 {
        return false;
    }

    let rendered_w = content_w * scale;
    let rendered_h = content_h * scale;
    let offset_x = if center_h {
        box_x + (box_w - rendered_w) * 0.5 - layout.min_x * scale
    } else {
        box_x - layout.min_x * scale
    };
    // Font Y grows upward; canvas Y grows downward -> baseline = top + content_top * scale
    let baseline_y = box_y + (box_h - rendered_h) * 0.5 + content_top * scale;

    let mut paint = Paint::default();
    paint.set_color(color);
    paint.anti_alias = true;

    let mut drew_any = false;
    for (gid, gx) in layout.glyphs {
        let mut builder = SkiaOutlineBuilder::new();
        if face.outline_glyph(gid, &mut builder).is_some() {
            if let Some(path) = builder.finish() {
                let xform = Transform::from_row(
                    scale,
                    0.0,
                    0.0,
                    -scale,
                    offset_x + gx * scale,
                    baseline_y,
                );
                pixmap.fill_path(&path, &paint, FillRule::Winding, xform, None);
                drew_any = true;
            }
        }
    }
    drew_any
}

fn fill_divider(pixmap: &mut Pixmap, x: f32, y: f32, w: f32, h: f32, color: Color) {
    let mut paint = Paint::default();
    paint.set_color(color);
    if let Some(rect) = Rect::from_xywh(x, y, w, h) {
        pixmap.fill_rect(rect, &paint, Transform::identity(), None);
    }
}

fn render_latin_thumbnail(
    face: &Face<'_>,
    pixmap: &mut Pixmap,
    has_distinct_lower: bool,
) -> bool {
    let w = pixmap.width() as f32;
    let h = pixmap.height() as f32;
    let pad_x = w * 0.06;
    let inner_w = w - pad_x * 2.0;

    let ink = Color::from_rgba8(20, 24, 34, 255);
    let ink_sub = Color::from_rgba8(58, 66, 82, 255);
    let ink_num = Color::from_rgba8(86, 98, 118, 255);
    let rule = Color::from_rgba8(226, 230, 238, 255);

    let hero = if has_distinct_lower { "AaBb" } else { "ABC" };
    let line2 = if has_distinct_lower {
        "Quick brown fox"
    } else {
        "ABCDEFGH"
    };
    let line3 = "0123456789";

    let mut ok = false;
    ok |= draw_text_line_in_rect(
        face,
        pixmap,
        hero,
        [pad_x, h * 0.07, inner_w, h * 0.48],
        true,
        ink,
    );
    fill_divider(pixmap, pad_x, h * 0.59, inner_w, 1.5, rule);
    ok |= draw_text_line_in_rect(
        face,
        pixmap,
        line2,
        [pad_x, h * 0.63, inner_w, h * 0.16],
        true,
        ink_sub,
    );
    ok |= draw_text_line_in_rect(
        face,
        pixmap,
        line3,
        [pad_x, h * 0.81, inner_w, h * 0.13],
        true,
        ink_num,
    );
    ok
}

fn render_latin_specimen_sheet(
    face: &Face<'_>,
    pixmap: &mut Pixmap,
    has_distinct_lower: bool,
) -> bool {
    let w = pixmap.width() as f32;
    let h = pixmap.height() as f32;
    let pad_x = w * 0.05;
    let inner_w = w - pad_x * 2.0;

    let ink = Color::from_rgba8(18, 22, 32, 255);
    let ink_mid = Color::from_rgba8(42, 48, 62, 255);
    let ink_muted = Color::from_rgba8(72, 82, 100, 255);
    let rule = Color::from_rgba8(218, 224, 234, 255);

    let hero = if has_distinct_lower {
        "AaBbCcGg 123"
    } else {
        "ABCDEFG 123"
    };

    let mut ok = false;
    // Top hero sample
    ok |= draw_text_line_in_rect(
        face,
        pixmap,
        hero,
        [pad_x, h * 0.04, inner_w, h * 0.21],
        true,
        ink,
    );
    fill_divider(pixmap, pad_x, h * 0.275, inner_w, 2.0, rule);

    // Character set rows
    ok |= draw_text_line_in_rect(
        face,
        pixmap,
        "ABCDEFGHIJKLMNOPQRSTUVWXYZ",
        [pad_x, h * 0.30, inner_w, h * 0.075],
        false,
        ink,
    );
    if has_distinct_lower {
        ok |= draw_text_line_in_rect(
            face,
            pixmap,
            "abcdefghijklmnopqrstuvwxyz",
            [pad_x, h * 0.39, inner_w, h * 0.075],
            false,
            ink,
        );
    } else {
        ok |= draw_text_line_in_rect(
            face,
            pixmap,
            "0123456789  !@#$%&*()_+-=?",
            [pad_x, h * 0.39, inner_w, h * 0.075],
            false,
            ink_mid,
        );
    }
    ok |= draw_text_line_in_rect(
        face,
        pixmap,
        "0123456789  !@#$%&*()_+-=[]{};:',.<>?/",
        [pad_x, h * 0.48, inner_w, h * 0.065],
        false,
        ink_mid,
    );
    fill_divider(pixmap, pad_x, h * 0.57, inner_w, 2.0, rule);

    // Multi-size pangram waterfall
    ok |= draw_text_line_in_rect(
        face,
        pixmap,
        "The quick brown fox jumps over the lazy dog.",
        [pad_x, h * 0.60, inner_w, h * 0.105],
        false,
        ink,
    );
    ok |= draw_text_line_in_rect(
        face,
        pixmap,
        "Sphinx of black quartz, judge my vow. 0123456789",
        [pad_x, h * 0.73, inner_w, h * 0.075],
        false,
        ink_mid,
    );
    ok |= draw_text_line_in_rect(
        face,
        pixmap,
        "Pack my box with five dozen liquor jugs — Jackdaws love my big sphinx of quartz.",
        [pad_x, h * 0.83, inner_w, h * 0.055],
        false,
        ink_muted,
    );
    ok
}

/// Renders a clean grid of outlined glyphs from the font — ideal for symbol, dingbat, ornament,
/// icon, and non-Latin fonts that don't define standard ASCII letters.
fn render_glyph_grid(face: &Face<'_>, pixmap: &mut Pixmap, cols: usize, rows: usize) -> bool {
    let want = cols * rows;
    let total_glyphs = face.number_of_glyphs();
    let mut picked: Vec<GlyphId> = Vec::with_capacity(want);

    for raw_id in 1..total_glyphs {
        let gid = GlyphId(raw_id);
        let mut b = SkiaOutlineBuilder::new();
        if let Some(bb) = face.outline_glyph(gid, &mut b) {
            if b.has_ops && bb.width() > 0 && bb.height() > 0 {
                picked.push(gid);
                if picked.len() >= want {
                    break;
                }
            }
        }
    }
    if picked.is_empty() {
        return false;
    }

    let w = pixmap.width() as f32;
    let h = pixmap.height() as f32;
    let pad = (w.min(h) * 0.05).max(8.0);
    let cell_w = (w - pad * 2.0) / cols as f32;
    let cell_h = (h - pad * 2.0) / rows as f32;
    let cell_pad = (cell_w.min(cell_h) * 0.14).max(4.0);

    let mut paint = Paint::default();
    paint.set_color(Color::from_rgba8(22, 26, 36, 255));
    paint.anti_alias = true;

    let mut drew_any = false;
    for (idx, gid) in picked.into_iter().enumerate() {
        let r = idx / cols;
        let c = idx % cols;
        let mut b = SkiaOutlineBuilder::new();
        let Some(bb) = face.outline_glyph(gid, &mut b) else {
            continue;
        };
        let Some(path) = b.finish() else {
            continue;
        };
        let gw = (bb.width() as f32).max(1.0);
        let gh = (bb.height() as f32).max(1.0);
        let avail_w = (cell_w - cell_pad * 2.0).max(4.0);
        let avail_h = (cell_h - cell_pad * 2.0).max(4.0);
        let scale = (avail_w / gw).min(avail_h / gh);

        let cx = pad + c as f32 * cell_w + (cell_w - gw * scale) * 0.5 - bb.x_min as f32 * scale;
        let cy = pad + r as f32 * cell_h + (cell_h - gh * scale) * 0.5 + bb.y_max as f32 * scale;

        let xform = Transform::from_row(scale, 0.0, 0.0, -scale, cx, cy);
        pixmap.fill_path(&path, &paint, FillRule::Winding, xform, None);
        drew_any = true;
    }
    drew_any
}

fn pixmap_to_dynamic_image(pixmap: &Pixmap) -> Result<DynamicImage, String> {
    let w = pixmap.width();
    let h = pixmap.height();
    let mut straight = pixmap.data().to_vec();
    for px in straight.as_chunks_mut::<4>().0 {
        let a = px[3];
        if a > 0 && a < 255 {
            let af = a as f32 / 255.0;
            px[0] = ((px[0] as f32 / af).min(255.0)) as u8;
            px[1] = ((px[1] as f32 / af).min(255.0)) as u8;
            px[2] = ((px[2] as f32 / af).min(255.0)) as u8;
        }
    }
    let buf = ImageBuffer::<Rgba<u8>, Vec<u8>>::from_raw(w, h, straight)
        .ok_or_else(|| "Failed to convert font pixmap to RGBA image".to_string())?;
    Ok(DynamicImage::ImageRgba8(buf))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    #[test]
    fn renders_system_ttf_and_otf_fonts_with_metadata_and_visible_ink() {
        let candidates = [
            Path::new(r"C:\Windows\Fonts\arial.ttf"),
            Path::new(r"C:\Windows\Fonts\segoeui.ttf"),
            Path::new(r"C:\Windows\Fonts\consola.ttf"),
            Path::new(r"C:\Windows\Fonts\wingding.ttf"),
        ];
        let mut tested = 0usize;
        for path in candidates {
            if !path.is_file() {
                continue;
            }
            let bytes = std::fs::read(path).unwrap();
            assert!(is_font_magic(&bytes), "expected font magic for {}", path.display());
            let ext = path
                .extension()
                .and_then(|e| e.to_str())
                .unwrap_or("TTF")
                .to_ascii_uppercase();

            for size in [FontRenderSize::Thumbnail, FontRenderSize::Preview] {
                let parsed = render_font_bytes(&bytes, &ext, size)
                    .unwrap_or_else(|e| panic!("failed rendering {}: {e}", path.display()));
                assert_eq!(parsed.image.width(), parsed.width);
                assert_eq!(parsed.image.height(), parsed.height);
                assert!(parsed.metadata.contains_key("Glyphs"));
                assert!(parsed.keywords.contains(&"font".to_string()));

                // Ensure actual dark ink pixels were rasterized onto the light card
                let rgba = parsed.image.to_rgba8();
                let dark_px = rgba
                    .pixels()
                    .filter(|p| p[0] < 120 && p[1] < 120 && p[2] < 120)
                    .count();
                assert!(
                    dark_px > 50,
                    "expected visible rendered glyphs for {} ({size:?}), got only {dark_px} dark pixels",
                    path.display()
                );
            }
            tested += 1;
        }

        // Also test any `.otf` file present in C:\Windows\Fonts if available
        if let Ok(rd) = std::fs::read_dir(r"C:\Windows\Fonts") {
            if let Some(otf_path) = rd
                .flatten()
                .map(|e| e.path())
                .find(|p| {
                    p.extension()
                        .and_then(|e| e.to_str())
                        .map(|e| e.eq_ignore_ascii_case("otf"))
                        .unwrap_or(false)
                })
            {
                let bytes = std::fs::read(&otf_path).unwrap();
                assert!(is_font_magic(&bytes));
                let parsed = render_font_bytes(&bytes, "OTF", FontRenderSize::Thumbnail)
                    .unwrap_or_else(|e| panic!("failed rendering OTF {}: {e}", otf_path.display()));
                let dark_px = parsed
                    .image
                    .to_rgba8()
                    .pixels()
                    .filter(|p| p[0] < 120 && p[1] < 120 && p[2] < 120)
                    .count();
                assert!(dark_px > 50, "expected visible rendered OTF glyphs");
                assert!(parsed.keywords.contains(&"otf".to_string()));
                tested += 1;
            }
        }

        assert!(tested > 0, "expected at least one system font to be tested");
    }
}
