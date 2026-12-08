use std::ffi::OsStr;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClipboardOp {
    Copy,
    Cut,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClipboardFiles {
    pub paths: Vec<PathBuf>,
    pub op: ClipboardOp,
}

/// Copies or cuts `paths` onto the OS file clipboard (`CF_HDROP` + `Preferred DropEffect` on Windows)
/// so files can be pasted both inside ThumbCraft and directly in Windows Explorer.
pub fn set_clipboard_files(paths: &[PathBuf], op: ClipboardOp) -> Result<(), String> {
    let valid: Vec<PathBuf> = paths.iter().filter(|p| p.exists()).cloned().collect();
    if valid.is_empty() {
        return Err("No valid files to place on clipboard".to_string());
    }

    #[cfg(windows)]
    {
        win_clipboard::set_files(&valid, op)
    }
    #[cfg(not(windows))]
    {
        fallback_clipboard::set_files(valid, op);
        Ok(())
    }
}

/// Returns `true` if the OS file clipboard currently holds file paths (`CF_HDROP` on Windows).
pub fn has_clipboard_files() -> bool {
    #[cfg(windows)]
    {
        win_clipboard::has_files()
    }
    #[cfg(not(windows))]
    {
        fallback_clipboard::has_files()
    }
}

/// Reads file paths and the intended Copy/Cut drop effect from the OS clipboard.
pub fn get_clipboard_files() -> Option<ClipboardFiles> {
    #[cfg(windows)]
    {
        win_clipboard::get_files()
    }
    #[cfg(not(windows))]
    {
        fallback_clipboard::get_files()
    }
}

/// Clears the OS file clipboard (used after completing a Cut/Move paste, matching Windows Explorer).
pub fn clear_clipboard() {
    #[cfg(windows)]
    {
        win_clipboard::clear();
    }
    #[cfg(not(windows))]
    {
        fallback_clipboard::clear();
    }
}

/// Generates an Explorer-style non-colliding destination path when pasting a copied file/folder
/// into a directory that already contains `original_name` (e.g. `photo - Copy.png`, `photo - Copy (2).png`).
pub fn unique_copy_path(dest_dir: &Path, original_name: &OsStr, is_dir: bool) -> PathBuf {
    let direct = dest_dir.join(original_name);
    if !direct.exists() {
        return direct;
    }

    let name_str = original_name.to_string_lossy();
    let (stem, ext_suffix) = if is_dir {
        (name_str.as_ref(), String::new())
    } else if let Some(dot) = name_str.rfind('.') {
        if dot > 0 {
            (&name_str[..dot], name_str[dot..].to_string())
        } else {
            (name_str.as_ref(), String::new())
        }
    } else {
        (name_str.as_ref(), String::new())
    };

    let first_copy = dest_dir.join(format!("{stem} - Copy{ext_suffix}"));
    if !first_copy.exists() {
        return first_copy;
    }

    for n in 2..10_000u32 {
        let candidate = dest_dir.join(format!("{stem} - Copy ({n}){ext_suffix}"));
        if !candidate.exists() {
            return candidate;
        }
    }
    dest_dir.join(format!(
        "{stem} - Copy ({}){ext_suffix}",
        chrono::Local::now().timestamp_millis()
    ))
}

/// Encodes normalized Windows file paths into a Win32 `DROPFILES` UTF-16LE buffer ready for `CF_HDROP`.
pub fn build_dropfiles_buffer(paths: &[PathBuf]) -> Vec<u8> {
    #[repr(C)]
    struct DropFilesHeader {
        p_files: u32,
        pt_x: i32,
        pt_y: i32,
        f_nc: i32,
        f_wide: i32,
    }

    let header_size = std::mem::size_of::<DropFilesHeader>();
    let mut wide_chars: Vec<u16> = Vec::new();
    for p in paths {
        let norm = normalize_clipboard_path(p);
        wide_chars.extend(norm.encode_utf16());
        wide_chars.push(0);
    }
    // Double-null terminator
    wide_chars.push(0);

    let mut buf = Vec::with_capacity(header_size + wide_chars.len() * 2);
    let hdr = DropFilesHeader {
        p_files: header_size as u32,
        pt_x: 0,
        pt_y: 0,
        f_nc: 0,
        f_wide: 1,
    };
    buf.extend_from_slice(&hdr.p_files.to_le_bytes());
    buf.extend_from_slice(&hdr.pt_x.to_le_bytes());
    buf.extend_from_slice(&hdr.pt_y.to_le_bytes());
    buf.extend_from_slice(&hdr.f_nc.to_le_bytes());
    buf.extend_from_slice(&hdr.f_wide.to_le_bytes());
    for unit in wide_chars {
        buf.extend_from_slice(&unit.to_le_bytes());
    }
    buf
}

fn normalize_clipboard_path(path: &Path) -> String {
    let abs = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let s = abs.to_string_lossy().replace('/', "\\");
    if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{rest}")
    } else if let Some(rest) = s.strip_prefix(r"\\?\") {
        rest.to_string()
    } else {
        s
    }
}

#[cfg(windows)]
mod win_clipboard {
    use super::{build_dropfiles_buffer, ClipboardFiles, ClipboardOp};
    use std::ffi::c_void;
    use std::path::PathBuf;
    use std::time::Duration;

    const CF_HDROP: u32 = 15;
    const GMEM_MOVEABLE: u32 = 0x0002;
    const GMEM_ZEROINIT: u32 = 0x0040;
    const DROPEFFECT_COPY: u32 = 1;
    const DROPEFFECT_MOVE: u32 = 2;

    #[link(name = "user32")]
    extern "system" {
        fn OpenClipboard(hwnd_new_owner: *mut c_void) -> i32;
        fn CloseClipboard() -> i32;
        fn EmptyClipboard() -> i32;
        fn SetClipboardData(u_format: u32, h_mem: *mut c_void) -> *mut c_void;
        fn GetClipboardData(u_format: u32) -> *mut c_void;
        fn IsClipboardFormatAvailable(format: u32) -> i32;
        fn RegisterClipboardFormatW(lpsz_format: *const u16) -> u32;
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn GlobalAlloc(u_flags: u32, dw_bytes: usize) -> *mut c_void;
        fn GlobalLock(h_mem: *mut c_void) -> *mut c_void;
        fn GlobalUnlock(h_mem: *mut c_void) -> i32;
        fn GlobalFree(h_mem: *mut c_void) -> *mut c_void;
        fn GlobalSize(h_mem: *mut c_void) -> usize;
    }

    #[link(name = "shell32")]
    extern "system" {
        fn DragQueryFileW(
            h_drop: *mut c_void,
            i_file: u32,
            lpsz_file: *mut u16,
            cch: u32,
        ) -> u32;
    }

    fn preferred_drop_effect_format() -> u32 {
        let name: Vec<u16> = "Preferred DropEffect\0".encode_utf16().collect();
        unsafe { RegisterClipboardFormatW(name.as_ptr()) }
    }

    fn open_clipboard_retry() -> bool {
        for _ in 0..8 {
            if unsafe { OpenClipboard(std::ptr::null_mut()) } != 0 {
                return true;
            }
            std::thread::sleep(Duration::from_millis(4));
        }
        false
    }

    unsafe fn alloc_hglobal_from_bytes(bytes: &[u8]) -> Option<*mut c_void> {
        let hmem = GlobalAlloc(GMEM_MOVEABLE | GMEM_ZEROINIT, bytes.len());
        if hmem.is_null() {
            return None;
        }
        let ptr = GlobalLock(hmem) as *mut u8;
        if ptr.is_null() {
            GlobalFree(hmem);
            return None;
        }
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), ptr, bytes.len());
        GlobalUnlock(hmem);
        Some(hmem)
    }

    pub fn has_files() -> bool {
        unsafe { IsClipboardFormatAvailable(CF_HDROP) != 0 }
    }

    pub fn set_files(paths: &[PathBuf], op: ClipboardOp) -> Result<(), String> {
        let drop_buf = build_dropfiles_buffer(paths);
        let effect: u32 = match op {
            ClipboardOp::Copy => DROPEFFECT_COPY,
            ClipboardOp::Cut => DROPEFFECT_MOVE,
        };
        let eff_bytes = effect.to_le_bytes();
        let eff_fmt = preferred_drop_effect_format();

        if !open_clipboard_retry() {
            return Err("Could not open Windows clipboard (busy in another application)".to_string());
        }

        unsafe {
            EmptyClipboard();
            let Some(h_drop) = alloc_hglobal_from_bytes(&drop_buf) else {
                CloseClipboard();
                return Err("Failed to allocate clipboard memory for CF_HDROP".to_string());
            };
            if SetClipboardData(CF_HDROP, h_drop).is_null() {
                GlobalFree(h_drop);
                CloseClipboard();
                return Err("SetClipboardData(CF_HDROP) failed".to_string());
            }

            if eff_fmt != 0 {
                if let Some(h_eff) = alloc_hglobal_from_bytes(&eff_bytes) {
                    if SetClipboardData(eff_fmt, h_eff).is_null() {
                        GlobalFree(h_eff);
                    }
                }
            }
            CloseClipboard();
            Ok(())
        }
    }

    pub fn get_files() -> Option<ClipboardFiles> {
        if !has_files() {
            return None;
        }
        if !open_clipboard_retry() {
            return None;
        }

        let eff_fmt = preferred_drop_effect_format();
        unsafe {
            let h_drop = GetClipboardData(CF_HDROP);
            if h_drop.is_null() {
                CloseClipboard();
                return None;
            }
            let count = DragQueryFileW(h_drop, u32::MAX, std::ptr::null_mut(), 0);
            let mut paths = Vec::with_capacity(count as usize);
            for i in 0..count {
                let len = DragQueryFileW(h_drop, i, std::ptr::null_mut(), 0);
                if len == 0 {
                    continue;
                }
                let mut wide = vec![0u16; (len + 1) as usize];
                let got = DragQueryFileW(h_drop, i, wide.as_mut_ptr(), len + 1);
                if got > 0 {
                    wide.truncate(got as usize);
                    let s = String::from_utf16_lossy(&wide);
                    if !s.is_empty() {
                        paths.push(PathBuf::from(s));
                    }
                }
            }

            let mut op = ClipboardOp::Copy;
            if eff_fmt != 0 {
                let h_eff = GetClipboardData(eff_fmt);
                if !h_eff.is_null() && GlobalSize(h_eff) >= 4 {
                    let ptr = GlobalLock(h_eff) as *const u8;
                    if !ptr.is_null() {
                        let raw = [
                            *ptr,
                            *ptr.add(1),
                            *ptr.add(2),
                            *ptr.add(3),
                        ];
                        let flags = u32::from_le_bytes(raw);
                        if (flags & DROPEFFECT_MOVE) != 0 && (flags & DROPEFFECT_COPY) == 0 {
                            op = ClipboardOp::Cut;
                        }
                        GlobalUnlock(h_eff);
                    }
                }
            }

            CloseClipboard();
            if paths.is_empty() {
                None
            } else {
                Some(ClipboardFiles { paths, op })
            }
        }
    }

    pub fn clear() {
        if open_clipboard_retry() {
            unsafe {
                EmptyClipboard();
                CloseClipboard();
            }
        }
    }
}

#[cfg(not(windows))]
mod fallback_clipboard {
    use super::{ClipboardFiles, ClipboardOp};
    use std::path::PathBuf;
    use std::sync::{Mutex, OnceLock};

    static MEM: OnceLock<Mutex<Option<ClipboardFiles>>> = OnceLock::new();

    fn store() -> &'static Mutex<Option<ClipboardFiles>> {
        MEM.get_or_init(|| Mutex::new(None))
    }

    pub fn set_files(paths: Vec<PathBuf>, op: ClipboardOp) {
        if let Ok(mut guard) = store().lock() {
            *guard = Some(ClipboardFiles { paths, op });
        }
    }

    pub fn has_files() -> bool {
        store()
            .lock()
            .ok()
            .and_then(|g| g.as_ref().map(|c| !c.paths.is_empty()))
            .unwrap_or(false)
    }

    pub fn get_files() -> Option<ClipboardFiles> {
        store().lock().ok().and_then(|g| g.clone())
    }

    pub fn clear() {
        if let Ok(mut guard) = store().lock() {
            *guard = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dropfiles_buffer_encodes_utf16_header_and_double_null() {
        let paths = vec![
            PathBuf::from(r"C:\Images\alpha.png"),
            PathBuf::from(r"C:\Images\beta test.jpg"),
        ];
        let buf = build_dropfiles_buffer(&paths);
        // Header is 20 bytes: pFiles=20, fWide=1
        assert_eq!(u32::from_le_bytes(buf[0..4].try_into().unwrap()), 20);
        assert_eq!(i32::from_le_bytes(buf[16..20].try_into().unwrap()), 1);

        let wide: Vec<u16> = buf[20..]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&c| u16::from_le_bytes(c))
            .collect();
        // Must end with double null terminator (0, 0)
        assert!(wide.len() >= 2);
        assert_eq!(&wide[wide.len() - 2..], &[0u16, 0u16]);

        let decoded: Vec<String> = wide[..wide.len() - 1]
            .split(|&u| u == 0)
            .filter(|s| !s.is_empty())
            .map(String::from_utf16_lossy)
            .collect();
        assert_eq!(
            decoded,
            vec![
                r"C:\Images\alpha.png".to_string(),
                r"C:\Images\beta test.jpg".to_string()
            ]
        );
    }

    #[test]
    fn unique_copy_path_avoids_collisions_like_explorer() {
        let dir = std::env::temp_dir().join(format!("tc_clip_copy_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let p1 = unique_copy_path(&dir, OsStr::new("art.png"), false);
        assert_eq!(p1, dir.join("art.png"));
        std::fs::write(&p1, b"1").unwrap();

        let p2 = unique_copy_path(&dir, OsStr::new("art.png"), false);
        assert_eq!(p2, dir.join("art - Copy.png"));
        std::fs::write(&p2, b"2").unwrap();

        let p3 = unique_copy_path(&dir, OsStr::new("art.png"), false);
        assert_eq!(p3, dir.join("art - Copy (2).png"));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
