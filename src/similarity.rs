use image::DynamicImage;
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use std::borrow::Cow;
use std::io::Read;
use std::path::Path;

/// Default color weight contribution to visual similarity (40%)
pub const DEFAULT_COLOR_SIMILARITY_WEIGHT: f32 = 0.40;

/// Perceptual thumbnail fingerprint combining structural (dHash + luma) and color metrics
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct VisualSignature {
    /// 64-bit difference hash (horizontal gradient structure)
    pub dhash: u64,
    /// 8x8 grayscale luminance samples (64 bytes, 0..=255)
    pub luma_8x8: Vec<u8>,
    /// 4x4 RGB color grid (48 bytes: 16 cells * 3 channels)
    pub color_4x4: Vec<u8>,
}

/// Fast integer area-averaging sampler into a tiny `W x H` RGB grid with zero heap allocations.
/// Composites transparent pixels onto neutral white `(255, 255, 255)` so transparent PNG cutouts
/// match white-background CDR/JPG versions of the exact same artwork instead of being polluted by
/// hidden RGB garbage under zero-alpha pixels.
fn sample_rgb_grid<const W: usize, const H: usize>(
    pixels: &[[u8; 4]],
    src_w: usize,
    src_h: usize,
) -> [[[u8; 3]; W]; H] {
    let mut grid = [[[255u8; 3]; W]; H];
    if src_w == 0 || src_h == 0 || pixels.len() < src_w * src_h {
        return grid;
    }
    for (gy, row_out) in grid.iter_mut().enumerate() {
        let y0 = (gy * src_h) / H;
        let y1 = (((gy + 1) * src_h).div_ceil(H)).max(y0 + 1).min(src_h);
        for (gx, cell_out) in row_out.iter_mut().enumerate() {
            let x0 = (gx * src_w) / W;
            let x1 = (((gx + 1) * src_w).div_ceil(W)).max(x0 + 1).min(src_w);
            let mut r_sum = 0u32;
            let mut g_sum = 0u32;
            let mut b_sum = 0u32;
            let mut cnt = 0u32;
            for sy in y0..y1 {
                let row = &pixels[sy * src_w..(sy + 1) * src_w];
                for p in &row[x0..x1] {
                    let a = p[3] as u32;
                    let inv = 255 - a;
                    r_sum += (p[0] as u32 * a + 255 * inv + 127) / 255;
                    g_sum += (p[1] as u32 * a + 255 * inv + 127) / 255;
                    b_sum += (p[2] as u32 * a + 255 * inv + 127) / 255;
                    cnt += 1;
                }
            }
            let d = cnt.max(1);
            let half = d / 2;
            *cell_out = [
                ((r_sum + half) / d) as u8,
                ((g_sum + half) / d) as u8,
                ((b_sum + half) / d) as u8,
            ];
        }
    }
    grid
}

impl VisualSignature {
    pub fn from_image(img: &DynamicImage) -> Self {
        let rgba: Cow<'_, image::RgbaImage> = match img.as_rgba8() {
            Some(r) => Cow::Borrowed(r),
            None => Cow::Owned(img.to_rgba8()),
        };
        let (src_w, src_h) = (rgba.width() as usize, rgba.height() as usize);
        let px = rgba.as_raw().as_chunks::<4>().0;

        // 1. 9x8 grid -> Rec.601 integer luminance for 64-bit dHash + 8x8 structural luma
        let grid9x8 = sample_rgb_grid::<9, 8>(px, src_w, src_h);
        let to_luma = |rgb: [u8; 3]| -> u8 {
            ((77u32 * rgb[0] as u32 + 150u32 * rgb[1] as u32 + 29u32 * rgb[2] as u32 + 128) >> 8)
                as u8
        };

        let mut dhash: u64 = 0;
        let mut luma_8x8 = Vec::with_capacity(64);
        for (y, row) in grid9x8.iter().enumerate() {
            for x in 0..8usize {
                let left = to_luma(row[x]);
                let right = to_luma(row[x + 1]);
                if left > right {
                    dhash |= 1u64 << (y * 8 + x);
                }
                luma_8x8.push(left);
            }
        }

        // 2. 4x4 RGB color layout (48 bytes)
        let grid4x4 = sample_rgb_grid::<4, 4>(px, src_w, src_h);
        let mut color_4x4 = Vec::with_capacity(48);
        for row in &grid4x4 {
            for cell in row {
                color_4x4.extend_from_slice(cell);
            }
        }

        Self {
            dhash,
            luma_8x8,
            color_4x4,
        }
    }

    pub fn is_valid(&self) -> bool {
        self.luma_8x8.len() == 64 && self.color_4x4.len() == 48
    }
}

/// Rich perceptual descriptor derived on the fly from any 120-byte `VisualSignature`
/// (100% backwards-compatible with existing catalog databases — no rescan required!).
///
/// Combines:
/// 1. 64-bit horizontal gradient hash (`h_dhash`) + 56-bit vertical gradient hash (`v_dhash`)
/// 2. Zero-mean unit-variance normalized 8x8 luma (`norm_luma`) for contrast-invariant shape matching
/// 3. Raw 8x8 luminance (`luma`) + global mean brightness
/// 4. 4x4 perceptual opponent color layout (`lab_l`, `lab_a`, `lab_b`)
/// 5. Foreground saturation-weighted dominant chromaticity (`fg_a`, `fg_b`, `mean_sat`) so colorful
///    artwork on white/black backgrounds matches by its actual subject palette rather than background
/// 6. Spatial-invariant sorted opponent Lab quantiles & saturation profile for shift/crop/mirror tolerance
#[derive(Clone, Copy)]
struct RichSig {
    item_idx: usize,
    h_dhash: u64,
    v_dhash: u64,
    luma: [u8; 64],
    norm_luma: [f32; 64],
    has_contrast: bool,
    lab_l: [f32; 16],
    lab_a: [f32; 16],
    lab_b: [f32; 16],
    sorted_l: [f32; 16],
    sorted_a: [f32; 16],
    sorted_b: [f32; 16],
    fg_a: f32,
    fg_b: f32,
    mean_sat: f32,
    sorted_sat: [f32; 16],
}

impl RichSig {
    fn from_sig(item_idx: usize, sig: &VisualSignature) -> Option<Self> {
        if !sig.is_valid() {
            return None;
        }
        let mut luma = [0u8; 64];
        luma.copy_from_slice(&sig.luma_8x8[..64]);

        // 56-bit vertical gradient hash derived from 8x8 luma
        let mut v_dhash = 0u64;
        for y in 0..7usize {
            for x in 0..8usize {
                if luma[y * 8 + x] > luma[(y + 1) * 8 + x] {
                    v_dhash |= 1u64 << (y * 8 + x);
                }
            }
        }

        // Zero-mean unit-variance normalized 8x8 luma for shape/silhouette Pearson correlation
        let mean_luma = luma.iter().map(|&v| v as f32).sum::<f32>() / 64.0;
        let mut norm_luma = [0.0f32; 64];
        let mut sq_sum = 0.0f32;
        for (dst, &v) in norm_luma.iter_mut().zip(luma.iter()) {
            let d = v as f32 - mean_luma;
            *dst = d;
            sq_sum += d * d;
        }
        let std_norm = sq_sum.sqrt();
        let has_contrast = std_norm > 16.0;
        if has_contrast {
            let inv = 1.0 / std_norm;
            for v in &mut norm_luma {
                *v *= inv;
            }
        } else {
            norm_luma.fill(0.0);
        }

        // Perceptual opponent color transform over 4x4 RGB grid + saturation-weighted foreground chroma
        let mut lab_l = [0.0f32; 16];
        let mut lab_a = [0.0f32; 16];
        let mut lab_b = [0.0f32; 16];
        let mut sorted_sat = [0.0f32; 16];
        let mut fg_a_num = 0.0f32;
        let mut fg_b_num = 0.0f32;
        let mut fg_w_sum = 0.0f32;
        let mut sat_sum = 0.0f32;

        for (i, rgb) in sig.color_4x4.as_chunks::<3>().0.iter().enumerate() {
            let r = rgb[0] as f32 / 255.0;
            let g = rgb[1] as f32 / 255.0;
            let b = rgb[2] as f32 / 255.0;
            // Perceptual opponent coordinates (L in [0,1], a in [-1,1] red-green, b in [-1,1] yellow-blue)
            let l = 0.299 * r + 0.587 * g + 0.114 * b;
            let a = (r - g) * 0.866;
            let b_ch = 0.5 * (r + g) - b;
            let sat = (a * a + b_ch * b_ch).sqrt();

            lab_l[i] = l;
            lab_a[i] = a;
            lab_b[i] = b_ch;
            sorted_sat[i] = sat;
            sat_sum += sat;

            // Weight foreground chromaticity quadratically by saturation so white/gray/black
            // backgrounds contribute ~0 and vibrant subject colors dominate the palette signature.
            let w = sat * sat;
            fg_a_num += a * w;
            fg_b_num += b_ch * w;
            fg_w_sum += w;
        }
        sorted_sat.sort_by(|a, b| a.total_cmp(b));
        let mut sorted_l = lab_l;
        let mut sorted_a = lab_a;
        let mut sorted_b = lab_b;
        sorted_l.sort_by(|a, b| a.total_cmp(b));
        sorted_a.sort_by(|a, b| a.total_cmp(b));
        sorted_b.sort_by(|a, b| a.total_cmp(b));

        let (fg_a, fg_b) = if fg_w_sum > 1e-5 {
            (fg_a_num / fg_w_sum, fg_b_num / fg_w_sum)
        } else {
            (0.0, 0.0)
        };

        Some(Self {
            item_idx,
            h_dhash: sig.dhash,
            v_dhash,
            luma,
            norm_luma,
            has_contrast,
            lab_l,
            lab_a,
            lab_b,
            sorted_l,
            sorted_a,
            sorted_b,
            fg_a,
            fg_b,
            mean_sat: sat_sum / 16.0,
            sorted_sat,
        })
    }
}

/// Computes perceptual distance in `[0.0, 1.0]` between two `RichSig` descriptors (`0.0` = identical).
#[inline]
fn rich_distance(a: &RichSig, b: &RichSig, color_weight: f32) -> f32 {
    // 1. Structural distance: 2D gradients (H+V dHash) + contrast-normalized shape correlation + luma L1
    let h_dist = (a.h_dhash ^ b.h_dhash).count_ones() as f32 / 64.0;
    let v_dist = (a.v_dhash ^ b.v_dhash).count_ones() as f32 / 56.0;

    let mut luma_l1 = 0u32;
    for i in 0..64 {
        luma_l1 += (a.luma[i] as i32 - b.luma[i] as i32).unsigned_abs();
    }
    let luma_dist = luma_l1 as f32 / (64.0 * 255.0);

    let shape_dist = if a.has_contrast && b.has_contrast {
        let mut dot = 0.0f32;
        for i in 0..64 {
            dot += a.norm_luma[i] * b.norm_luma[i];
        }
        // Pearson correlation in [-1, 1] -> distance in [0, 1]
        (1.0 - dot.clamp(-1.0, 1.0)) * 0.5
    } else if !a.has_contrast && !b.has_contrast {
        luma_dist
    } else {
        // One is flat/solid and the other has strong visual contrast -> structurally distant
        0.55 + 0.45 * luma_dist
    };

    let struct_dist = 0.38 * shape_dist + 0.24 * luma_dist + 0.19 * h_dist + 0.19 * v_dist;

    // 2. Perceptual color distance: spatial opponent Lab + spatial-invariant Lab palette EMD
    //    + foreground dominant chroma + saturation profile
    let mut lab_sum = 0.0f32;
    let mut pal_l_l1 = 0.0f32;
    let mut pal_a_l1 = 0.0f32;
    let mut pal_b_l1 = 0.0f32;
    let mut sat_prof_l1 = 0.0f32;
    for i in 0..16 {
        let dl = a.lab_l[i] - b.lab_l[i];
        let da = a.lab_a[i] - b.lab_a[i];
        let db = a.lab_b[i] - b.lab_b[i];
        // Opponent chroma weighted slightly higher than L to complement structural luma
        lab_sum += (0.55 * dl * dl + 1.45 * da * da + 1.45 * db * db).sqrt();
        pal_l_l1 += (a.sorted_l[i] - b.sorted_l[i]).abs();
        pal_a_l1 += (a.sorted_a[i] - b.sorted_a[i]).abs();
        pal_b_l1 += (a.sorted_b[i] - b.sorted_b[i]).abs();
        sat_prof_l1 += (a.sorted_sat[i] - b.sorted_sat[i]).abs();
    }
    let spatial_color_dist = (lab_sum / 16.0).min(1.0);
    let palette_dist =
        ((0.25 * pal_l_l1 + 0.45 * pal_a_l1 + 0.45 * pal_b_l1) / 16.0 * 1.35).min(1.0);

    let fg_da = a.fg_a - b.fg_a;
    let fg_db = a.fg_b - b.fg_b;
    let sat_gate = (a.mean_sat.max(b.mean_sat) * 4.5).clamp(0.0, 1.0);
    let fg_chroma_dist = ((fg_da * fg_da + fg_db * fg_db).sqrt() * 1.15).min(1.0) * sat_gate;

    let sat_prof_dist = (sat_prof_l1 / 16.0 * 1.5).min(1.0);

    let color_dist = 0.42 * spatial_color_dist
        + 0.26 * palette_dist
        + 0.24 * fg_chroma_dist
        + 0.08 * sat_prof_dist;

    let cw = color_weight.clamp(0.0, 1.0);
    ((1.0 - cw) * struct_dist + cw * color_dist).clamp(0.0, 1.0)
}

/// Computes visual similarity in `[0.0, 1.0]` combining 2D structural shape/gradient similarity
/// and perceptual foreground/spatial color similarity according to `color_weight` (default 0.40).
pub fn similarity_score(a: &VisualSignature, b: &VisualSignature, color_weight: f32) -> f32 {
    let (Some(ra), Some(rb)) = (RichSig::from_sig(0, a), RichSig::from_sig(1, b)) else {
        return 0.0;
    };
    (1.0 - rich_distance(&ra, &rb, color_weight)).clamp(0.0, 1.0)
}

/// Produces a cluster-coherent linear order over `sigs` rooted at `root_pos` using Prim's
/// reachability ordering (OPTICS-style: always exhausts all tight local neighbors in the current
/// visual cluster before crossing a heavier bridge edge to the next cluster), followed by windowed
/// 2-opt local polish to smooth transitions while keeping index 0 pinned at `root_pos`.
fn prim_optics_2opt_order(sigs: &[RichSig], root_pos: usize, color_weight: f32) -> Vec<usize> {
    let n = sigs.len();
    if n <= 1 {
        return (0..n).collect();
    }

    let cw = color_weight.clamp(0.0, 1.0);
    let mut in_tree = vec![false; n];
    let mut min_dist = vec![f32::INFINITY; n];
    let mut order = Vec::with_capacity(n);

    in_tree[root_pos] = true;
    min_dist[root_pos] = 0.0;
    order.push(root_pos);
    let mut last_added = root_pos;

    // Prim's reachability order: parallelized via rayon when N >= 512
    for _ in 1..n {
        let cur = &sigs[last_added];
        let next_node = if n >= 512 {
            min_dist
                .par_chunks_mut(256)
                .zip(in_tree.par_chunks(256))
                .zip(sigs.par_chunks(256))
                .enumerate()
                .map(|(chunk_i, ((d_chunk, vis_chunk), s_chunk))| {
                    let base = chunk_i * 256;
                    let mut best_d = f32::INFINITY;
                    let mut best_i = usize::MAX;
                    for i in 0..d_chunk.len() {
                        if vis_chunk[i] {
                            continue;
                        }
                        let d = rich_distance(cur, &s_chunk[i], cw);
                        if d < d_chunk[i] {
                            d_chunk[i] = d;
                        }
                        if d_chunk[i] < best_d {
                            best_d = d_chunk[i];
                            best_i = base + i;
                        }
                    }
                    (best_d, best_i)
                })
                .reduce(
                    || (f32::INFINITY, usize::MAX),
                    |a, b| if a.0 <= b.0 { a } else { b },
                )
                .1
        } else {
            let mut best_d = f32::INFINITY;
            let mut best_i = usize::MAX;
            for i in 0..n {
                if in_tree[i] {
                    continue;
                }
                let d = rich_distance(cur, &sigs[i], cw);
                if d < min_dist[i] {
                    min_dist[i] = d;
                }
                if min_dist[i] < best_d {
                    best_d = min_dist[i];
                    best_i = i;
                }
            }
            best_i
        };

        if next_node == usize::MAX {
            break;
        }
        in_tree[next_node] = true;
        order.push(next_node);
        last_added = next_node;
    }

    // Defensive fallback if any non-finite distance skipped an element
    if order.len() < n {
        for (i, &visited) in in_tree.iter().enumerate() {
            if !visited {
                order.push(i);
            }
        }
    }

    // Windowed 2-opt local polish: eliminates micro zig-zags inside clusters and orients adjacent
    // cluster boundaries smoothly while keeping index 0 pinned at `root_pos`.
    if order.len() >= 4 {
        let window = 24usize;
        for _pass in 0..2 {
            let mut improved = false;
            let len = order.len();
            for i in 0..(len - 2) {
                let max_j = (i + window).min(len - 1);
                let u_a = &sigs[order[i]];
                let u_b = &sigs[order[i + 1]];
                let cur_ab = rich_distance(u_a, u_b, cw);

                let mut best_j = 0usize;
                let mut best_gain = 1e-5f32;
                for j in (i + 2)..=max_j {
                    let v_c = &sigs[order[j]];
                    let new_ac = rich_distance(u_a, v_c, cw);
                    let (old_cd, new_bd) = if j + 1 < len {
                        let v_d = &sigs[order[j + 1]];
                        (rich_distance(v_c, v_d, cw), rich_distance(u_b, v_d, cw))
                    } else {
                        (0.0, 0.0)
                    };
                    let gain = (cur_ab + old_cd) - (new_ac + new_bd);
                    if gain > best_gain {
                        best_gain = gain;
                        best_j = j;
                    }
                }
                if best_j > 0 {
                    order[(i + 1)..=best_j].reverse();
                    improved = true;
                }
            }
            if !improved {
                break;
            }
        }
    }

    order
}

/// Orders `(item_idx, Option<VisualSignature>)` entries by visual similarity so visually related
/// thumbnails, artwork variants, and color families cluster cleanly next to one another.
///
/// Uses Prim's reachability ordering (OPTICS-style cluster exhaustion) + windowed 2-opt refinement
/// over rich perceptual descriptors (2D gradients, contrast-normalized shape correlation, opponent
/// Lab spatial + palette quantiles, and foreground dominant chromaticity). For very large folders
/// (> 2,500 items), uses coarse-to-fine medoid bucketing followed by per-bucket ordering so sorting
/// remains fast and responsive.
pub fn order_by_visual_similarity(
    entries: &[(usize, Option<VisualSignature>)],
    anchor_item_idx: Option<usize>,
    color_weight: f32,
    reverse_chain: bool,
) -> Vec<usize> {
    let mut active: Vec<RichSig> = Vec::with_capacity(entries.len());
    let mut without_sig: Vec<usize> = Vec::new();

    for &(idx, ref sig_opt) in entries {
        if let Some(rs) = sig_opt.as_ref().and_then(|s| RichSig::from_sig(idx, s)) {
            active.push(rs);
        } else {
            without_sig.push(idx);
        }
    }

    if active.len() <= 1 {
        let mut out: Vec<usize> = active.into_iter().map(|c| c.item_idx).collect();
        out.extend(without_sig);
        return out;
    }

    let cw = color_weight.clamp(0.0, 1.0);
    let root_pos = anchor_item_idx
        .and_then(|a| active.iter().position(|c| c.item_idx == a))
        .unwrap_or(0);

    let mut ordered: Vec<usize> = if active.len() <= 2_500 {
        let local_order = prim_optics_2opt_order(&active, root_pos, cw);
        local_order.into_iter().map(|p| active[p].item_idx).collect()
    } else {
        // Coarse-to-fine clustering for very large folders (> 2,500 items):
        // 1. Pick K well-spread visual medoids starting from `root_pos`
        let k = ((active.len() as f32).sqrt().round() as usize)
            .clamp(48, 160)
            .min(active.len());
        let mut medoid_indices = Vec::with_capacity(k);
        medoid_indices.push(root_pos);
        let mut min_to_medoid = vec![f32::INFINITY; active.len()];
        for _ in 1..k {
            let last = &active[*medoid_indices.last().unwrap()];
            let farthest = min_to_medoid
                .par_chunks_mut(256)
                .zip(active.par_chunks(256))
                .enumerate()
                .map(|(ci, (d_chunk, s_chunk))| {
                    let base = ci * 256;
                    let mut best_d = -1.0f32;
                    let mut best_i = base;
                    for i in 0..d_chunk.len() {
                        let d = rich_distance(last, &s_chunk[i], cw);
                        if d < d_chunk[i] {
                            d_chunk[i] = d;
                        }
                        if d_chunk[i] > best_d {
                            best_d = d_chunk[i];
                            best_i = base + i;
                        }
                    }
                    (best_d, best_i)
                })
                .reduce(|| (-1.0f32, 0usize), |a, b| if a.0 >= b.0 { a } else { b })
                .1;
            medoid_indices.push(farthest);
        }

        let medoid_sigs: Vec<RichSig> = medoid_indices.iter().map(|&i| active[i]).collect();
        // 2. Assign every item to its nearest visual medoid in parallel
        let assignments: Vec<usize> = active
            .par_iter()
            .map(|sig| {
                let mut best_m = 0usize;
                let mut best_d = f32::INFINITY;
                for (mi, ms) in medoid_sigs.iter().enumerate() {
                    let d = rich_distance(sig, ms, cw);
                    if d < best_d {
                        best_d = d;
                        best_m = mi;
                    }
                }
                best_m
            })
            .collect();

        let mut buckets: Vec<Vec<usize>> = vec![Vec::new(); k];
        for (i, m) in assignments.into_iter().enumerate() {
            buckets[m].push(i);
        }

        // 3. Order the medoid clusters globally, then order inside each bucket seamlessly
        let bucket_order = prim_optics_2opt_order(&medoid_sigs, 0, cw);
        let mut out = Vec::with_capacity(entries.len());
        let mut prev_tail: Option<RichSig> = None;
        for b_idx in bucket_order {
            let members = &buckets[b_idx];
            if members.is_empty() {
                continue;
            }
            let sub_sigs: Vec<RichSig> = members.iter().map(|&i| active[i]).collect();
            let sub_root = if b_idx == 0 {
                members.iter().position(|&i| i == root_pos).unwrap_or(0)
            } else if let Some(ref prev) = prev_tail {
                sub_sigs
                    .iter()
                    .enumerate()
                    .min_by(|(_, a), (_, b)| {
                        rich_distance(prev, a, cw).total_cmp(&rich_distance(prev, b, cw))
                    })
                    .map(|(i, _)| i)
                    .unwrap_or(0)
            } else {
                0
            };
            let sub_order = prim_optics_2opt_order(&sub_sigs, sub_root, cw);
            if let Some(&last_pos) = sub_order.last() {
                prev_tail = Some(sub_sigs[last_pos]);
            }
            for p in sub_order {
                out.push(sub_sigs[p].item_idx);
            }
        }
        out
    };

    if reverse_chain {
        ordered.reverse();
    }
    ordered.extend(without_sig);
    ordered
}

/// Computes standard RFC 1321 MD5 hex digest for an in-memory byte slice.
pub fn md5_bytes(data: &[u8]) -> String {
    let mut hasher = Md5State::new();
    hasher.update(data);
    hasher.finalize_hex()
}

/// Computes MD5 from an in-memory byte slice only if `data.len() <= max_bytes`.
pub fn md5_bytes_capped(data: &[u8], max_bytes: u64) -> Option<String> {
    if (data.len() as u64) > max_bytes {
        return None;
    }
    Some(md5_bytes(data))
}

/// Computes standard RFC 1321 MD5 hex digest for a file (streaming in 64 KB chunks)
pub fn md5_file(path: &Path) -> Result<String, String> {
    let mut f = std::fs::File::open(path).map_err(|e| e.to_string())?;
    let mut hasher = Md5State::new();
    let mut buf = [0u8; 65536];
    loop {
        let n = f.read(&mut buf).map_err(|e| e.to_string())?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hasher.finalize_hex())
}

/// Computes MD5 only if the file size does not exceed `max_bytes`.
pub fn md5_file_capped(path: &Path, max_bytes: u64) -> Result<Option<String>, String> {
    let meta = std::fs::metadata(path).map_err(|e| e.to_string())?;
    if meta.len() > max_bytes {
        return Ok(None);
    }
    md5_file(path).map(Some)
}

// Pure-Rust RFC 1321 MD5 implementation (zero external C/crate dependencies)
struct Md5State {
    a: u32,
    b: u32,
    c: u32,
    d: u32,
    buf: [u8; 64],
    buf_len: usize,
    total_len: u64,
}

impl Md5State {
    fn new() -> Self {
        Self {
            a: 0x6745_2301,
            b: 0xefcd_ab89,
            c: 0x98ba_dcfe,
            d: 0x1032_5476,
            buf: [0; 64],
            buf_len: 0,
            total_len: 0,
        }
    }

    fn update(&mut self, mut input: &[u8]) {
        self.total_len = self.total_len.wrapping_add(input.len() as u64);
        if self.buf_len > 0 {
            let take = (64 - self.buf_len).min(input.len());
            self.buf[self.buf_len..self.buf_len + take].copy_from_slice(&input[..take]);
            self.buf_len += take;
            input = &input[take..];
            if self.buf_len == 64 {
                let block = self.buf;
                self.process_block(&block);
                self.buf_len = 0;
            }
        }
        while input.len() >= 64 {
            let mut block = [0u8; 64];
            block.copy_from_slice(&input[..64]);
            self.process_block(&block);
            input = &input[64..];
        }
        if !input.is_empty() {
            self.buf[..input.len()].copy_from_slice(input);
            self.buf_len = input.len();
        }
    }

    fn finalize_hex(mut self) -> String {
        let bit_len = self.total_len.wrapping_mul(8);
        self.update(&[0x80]);
        let pad_len = if self.buf_len <= 56 {
            56 - self.buf_len
        } else {
            120 - self.buf_len
        };
        let zeros = [0u8; 64];
        if pad_len > 64 {
            self.update(&zeros);
            self.update(&zeros[..pad_len - 64]);
        } else {
            self.update(&zeros[..pad_len]);
        }
        self.update(&bit_len.to_le_bytes());

        let mut out = [0u8; 16];
        out[0..4].copy_from_slice(&self.a.to_le_bytes());
        out[4..8].copy_from_slice(&self.b.to_le_bytes());
        out[8..12].copy_from_slice(&self.c.to_le_bytes());
        out[12..16].copy_from_slice(&self.d.to_le_bytes());

        let mut hex = String::with_capacity(32);
        for b in out {
            use std::fmt::Write;
            let _ = write!(&mut hex, "{b:02x}");
        }
        hex
    }

    fn process_block(&mut self, block: &[u8; 64]) {
        const S: [u32; 64] = [
            7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 5, 9, 14, 20, 5, 9, 14, 20,
            5, 9, 14, 20, 5, 9, 14, 20, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23,
            6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21,
        ];
        const K: [u32; 64] = [
            0xd76aa478, 0xe8c7b756, 0x242070db, 0xc1bdceee, 0xf57c0faf, 0x4787c62a, 0xa8304613,
            0xfd469501, 0x698098d8, 0x8b44f7af, 0xffff5bb1, 0x895cd7be, 0x6b901122, 0xfd987193,
            0xa679438e, 0x49b40821, 0xf61e2562, 0xc040b340, 0x265e5a51, 0xe9b6c7aa, 0xd62f105d,
            0x02441453, 0xd8a1e681, 0xe7d3fbc8, 0x21e1cde6, 0xc33707d6, 0xf4d50d87, 0x455a14ed,
            0xa9e3e905, 0xfcefa3f8, 0x676f02d9, 0x8d2a4c8a, 0xfffa3942, 0x8771f681, 0x6d9d6122,
            0xfde5380c, 0xa4beea44, 0x4bdecfa9, 0xf6bb4b60, 0xbebfbc70, 0x289b7ec6, 0xeaa127fa,
            0xd4ef3085, 0x04881d05, 0xd9d4d039, 0xe6db99e5, 0x1fa27cf8, 0xc4ac5665, 0xf4292244,
            0x432aff97, 0xab9423a7, 0xfc93a039, 0x655b59c3, 0x8f0ccc92, 0xffeff47d, 0x85845dd1,
            0x6fa87e4f, 0xfe2ce6e0, 0xa3014314, 0x4e0811a1, 0xf7537e82, 0xbd3af235, 0x2ad7d2bb,
            0xeb86d391,
        ];

        let mut m = [0u32; 16];
        for (dst, &chunk) in m.iter_mut().zip(block.as_chunks::<4>().0.iter()) {
            *dst = u32::from_le_bytes(chunk);
        }

        let (mut a, mut b, mut c, mut d) = (self.a, self.b, self.c, self.d);
        for i in 0..64 {
            let (f, g) = match i {
                0..=15 => ((b & c) | ((!b) & d), i),
                16..=31 => ((d & b) | ((!d) & c), (5 * i + 1) % 16),
                32..=47 => (b ^ c ^ d, (3 * i + 5) % 16),
                _ => (c ^ (b | (!d)), (7 * i) % 16),
            };
            let temp = d;
            d = c;
            c = b;
            let sum = a
                .wrapping_add(f)
                .wrapping_add(K[i])
                .wrapping_add(m[g]);
            b = b.wrapping_add(sum.rotate_left(S[i]));
            a = temp;
        }

        self.a = self.a.wrapping_add(a);
        self.b = self.b.wrapping_add(b);
        self.c = self.c.wrapping_add(c);
        self.d = self.d.wrapping_add(d);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{ImageBuffer, Rgba};

    #[test]
    fn md5_rfc1321_vectors() {
        let mut h = Md5State::new();
        h.update(b"");
        assert_eq!(h.finalize_hex(), "d41d8cd98f00b204e9800998ecf8427e");

        let mut h2 = Md5State::new();
        h2.update(b"abc");
        assert_eq!(h2.finalize_hex(), "900150983cd24fb0d6963f7d28e17f72");
    }

    #[test]
    fn visual_similarity_ranks_closer_images_higher() {
        let img_a = DynamicImage::ImageRgba8(ImageBuffer::from_fn(64, 64, |x, y| {
            Rgba([(x * 4) as u8, (y * 4) as u8, 80, 255])
        }));
        let img_similar = DynamicImage::ImageRgba8(ImageBuffer::from_fn(64, 64, |x, y| {
            Rgba([((x * 4).saturating_add(10)) as u8, (y * 4) as u8, 85, 255])
        }));
        let img_diff = DynamicImage::ImageRgba8(ImageBuffer::from_fn(64, 64, |x, y| {
            Rgba([255 - (x * 4) as u8, 255 - (y * 4) as u8, 220, 255])
        }));

        let sa = VisualSignature::from_image(&img_a);
        let ss = VisualSignature::from_image(&img_similar);
        let sd = VisualSignature::from_image(&img_diff);

        let sim_close = similarity_score(&sa, &ss, DEFAULT_COLOR_SIMILARITY_WEIGHT);
        let sim_far = similarity_score(&sa, &sd, DEFAULT_COLOR_SIMILARITY_WEIGHT);
        assert!(sim_close > 0.90, "expected close match > 0.90, got {sim_close}");
        assert!(sim_close > sim_far + 0.30, "expected close {sim_close} >> far {sim_far}");
    }

    #[test]
    fn visual_similarity_sort_clusters_similar_images_together() {
        let make_solid = |r: u8, g: u8, b: u8| {
            let img = DynamicImage::ImageRgba8(ImageBuffer::from_fn(32, 32, |x, y| {
                Rgba([
                    r.saturating_add((x / 8) as u8),
                    g.saturating_add((y / 8) as u8),
                    b,
                    255,
                ])
            }));
            VisualSignature::from_image(&img)
        };

        // Interleaved red & blue variants plus one non-media item (None)
        let entries = vec![
            (0, Some(make_solid(220, 20, 20))),  // red 1
            (1, Some(make_solid(20, 30, 230))),  // blue 1
            (2, None),                           // non-media file
            (3, Some(make_solid(215, 25, 25))),  // red 2
            (4, Some(make_solid(25, 35, 225))),  // blue 2
            (5, Some(make_solid(225, 18, 18))),  // red 3
        ];

        let order = order_by_visual_similarity(&entries, Some(0), DEFAULT_COLOR_SIMILARITY_WEIGHT, false);
        // Anchor (0) first, followed immediately by the other two reds (3, 5), then the blues (1, 4), then non-media (2) at the end
        assert_eq!(order[0], 0);
        assert!(order[1..3].contains(&3) && order[1..3].contains(&5), "reds not clustered: {order:?}");
        assert!(order[3..5].contains(&1) && order[3..5].contains(&4), "blues not clustered: {order:?}");
        assert_eq!(order[5], 2);
    }

    #[test]
    fn transparent_cutout_matches_white_background_variant() {
        // Red circle on transparent background with hidden black RGB garbage under alpha=0
        let cutout = DynamicImage::ImageRgba8(ImageBuffer::from_fn(64, 64, |x, y| {
            let dx = x as i32 - 32;
            let dy = y as i32 - 32;
            if dx * dx + dy * dy <= 18 * 18 {
                Rgba([220, 40, 40, 255])
            } else {
                Rgba([0, 0, 0, 0])
            }
        }));
        // Same red circle on opaque white background
        let on_white = DynamicImage::ImageRgba8(ImageBuffer::from_fn(64, 64, |x, y| {
            let dx = x as i32 - 32;
            let dy = y as i32 - 32;
            if dx * dx + dy * dy <= 18 * 18 {
                Rgba([220, 40, 40, 255])
            } else {
                Rgba([255, 255, 255, 255])
            }
        }));
        let sim = similarity_score(
            &VisualSignature::from_image(&cutout),
            &VisualSignature::from_image(&on_white),
            DEFAULT_COLOR_SIMILARITY_WEIGHT,
        );
        assert!(sim > 0.99, "expected cutout & white-bg version to match (~1.0), got {sim}");
    }

    #[test]
    fn clusters_distinct_shapes_and_colors_on_white_background_without_splitting() {
        let make_badge = |shape: u8, r: u8, g: u8, b: u8, jitter: i32| {
            let img = DynamicImage::ImageRgba8(ImageBuffer::from_fn(64, 64, |x, y| {
                let inside = match shape {
                    // Horizontal stripe across top half
                    0 => y >= (8 + jitter).max(0) as u32 && y <= (28 + jitter).max(0) as u32,
                    // Vertical bar on left half
                    1 => x >= (8 + jitter).max(0) as u32 && x <= (28 + jitter).max(0) as u32,
                    // Centered circle
                    _ => {
                        let dx = x as i32 - (32 + jitter);
                        let dy = y as i32 - 32;
                        dx * dx + dy * dy <= 16 * 16
                    }
                };
                if inside {
                    Rgba([r, g, b, 255])
                } else {
                    Rgba([255, 255, 255, 255])
                }
            }));
            VisualSignature::from_image(&img)
        };

        // 3 visually distinct clusters of 3 items each, heavily interleaved:
        // Cluster A (ids 0, 3, 6): Red top bars
        // Cluster B (ids 1, 4, 7): Blue left bars
        // Cluster C (ids 2, 5, 8): Green center circles
        let entries = vec![
            (0, Some(make_badge(0, 220, 30, 30, 0))),
            (1, Some(make_badge(1, 30, 60, 225, 0))),
            (2, Some(make_badge(2, 30, 185, 60, 0))),
            (3, Some(make_badge(0, 210, 40, 35, 1))),
            (4, Some(make_badge(1, 35, 70, 215, 1))),
            (5, Some(make_badge(2, 40, 175, 55, 1))),
            (6, Some(make_badge(0, 230, 25, 25, -1))),
            (7, Some(make_badge(1, 25, 55, 235, -1))),
            (8, Some(make_badge(2, 25, 195, 65, -1))),
        ];

        let order = order_by_visual_similarity(&entries, Some(0), DEFAULT_COLOR_SIMILARITY_WEIGHT, false);
        assert_eq!(order[0], 0);
        // Verify all 3 clusters are completely contiguous (zero interleaving)
        let cluster_of = |id: usize| id % 3;
        let mut transitions = 0usize;
        for w in order.windows(2) {
            if cluster_of(w[0]) != cluster_of(w[1]) {
                transitions += 1;
            }
        }
        assert_eq!(
            transitions, 2,
            "expected exactly 2 cluster boundaries (3 contiguous clusters), got {transitions} in {order:?}"
        );
    }
}
