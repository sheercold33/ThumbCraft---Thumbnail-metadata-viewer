use std::path::{Path, PathBuf};

/// Returns `true` if `exe_path` points to CorelDRAW (`CorelDrw.exe` / `CorelDRW.exe`).
pub fn is_coreldraw_exe(exe_path: &str) -> bool {
    let cleaned = exe_path.trim().trim_matches('"');
    Path::new(cleaned)
        .file_stem()
        .and_then(|s| s.to_str())
        .is_some_and(|stem| stem.eq_ignore_ascii_case("coreldrw"))
}

/// Returns `true` if `path` has a native CorelDRAW document extension.
pub fn is_coreldraw_doc_path(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|ext| {
            matches!(
                ext.to_ascii_lowercase().as_str(),
                "cdr" | "cmx" | "ccx" | "pat" | "cdt"
            )
        })
}

/// Extracts a CorelDRAW major version number (e.g. `26` or `27`) from an executable path such as
/// `C:\Program Files\Corel\CorelDRAW Graphics Suite\26\Programs64\CorelDrw.exe` or `CorelDRAW Graphics Suite X8`.
pub fn extract_corel_version_hint(exe_path: &str) -> Option<u32> {
    let cleaned = exe_path.trim().trim_matches('"');
    for comp in Path::new(cleaned).components() {
        let s = comp.as_os_str().to_string_lossy();
        if let Ok(v) = s.trim().parse::<u32>() {
            if (11..=40).contains(&v) {
                return Some(v);
            }
        }
        // Handle legacy X4..X8 folder names (X4=14 .. X8=18)
        for token in s.split(|c: char| !c.is_ascii_alphanumeric()) {
            let up = token.to_ascii_uppercase();
            if let Some(rest) = up.strip_prefix('X') {
                if let Ok(x) = rest.parse::<u32>() {
                    if (4..=9).contains(&x) {
                        return Some(10 + x);
                    }
                }
            }
        }
    }
    None
}

/// Formats a normalized Windows path cleanly for CorelDRAW COM / DDE commands.
pub fn normalize_windows_doc_path(path: &Path) -> String {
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

/// Formats a CorelDRAW DDE `[O("<path>")]` open command string.
pub fn format_dde_open_cmd(path: &Path) -> String {
    let norm = normalize_windows_doc_path(path).replace('"', "\"\"");
    format!("[O(\"{norm}\")]")
}

/// Grants foreground activation permission on Windows so an existing CorelDRAW window can cleanly
/// surface when opened from a background worker thread.
pub fn allow_foreground_switch() {
    #[cfg(windows)]
    {
        win_corel::allow_foreground_switch();
    }
}

/// Attempts to open `paths` directly inside an **already running** CorelDRAW instance:
/// 1. Fast in-memory COM Running Object Table (`GetActiveObject`) lookup across installed
///    `CorelDRAW.Application` versions (preferring `exe_hint`'s version if provided), calling
///    `Application.OpenDocument(path)` and activating `AppWindow`. Zero desktop-wide DDE broadcast!
/// 2. Fallback to Win32 DDEML (`CORELDRW_MOS` / `System` -> `[O("<path>")]`) ONLY if a running
///    CorelDRAW top-level window is detected.
///
/// Returns `Ok(true)` if opened in an existing CorelDRAW instance, `Ok(false)` if no running
/// CorelDRAW instance was found (caller should launch a fresh instance).
pub fn try_open_in_running_coreldraw(
    paths: &[PathBuf],
    exe_hint: Option<&str>,
) -> Result<bool, String> {
    if paths.is_empty() {
        return Ok(false);
    }
    #[cfg(windows)]
    {
        win_corel::try_open_in_running_coreldraw(paths, exe_hint)
    }
    #[cfg(not(windows))]
    {
        let _ = exe_hint;
        Ok(false)
    }
}

#[cfg(windows)]
mod win_corel {
    use super::{extract_corel_version_hint, format_dde_open_cmd, normalize_windows_doc_path};
    use std::ffi::c_void;
    use std::path::PathBuf;

    const COINIT_APARTMENTTHREADED: u32 = 0x2;
    const S_OK: i32 = 0;
    const S_FALSE: i32 = 1;
    const LOCALE_USER_DEFAULT: u32 = 0x0400;
    const DISPATCH_METHOD: u16 = 0x0001;
    const DISPATCH_PROPERTYGET: u16 = 0x0002;
    const VT_I4: u16 = 3;
    const VT_BSTR: u16 = 8;
    const VT_DISPATCH: u16 = 9;
    const VT_I8: u16 = 20;
    const SW_RESTORE: i32 = 9;
    const ASFW_ANY: u32 = 0xFFFF_FFFF;

    // DDEML constants
    const APPCMD_CLIENTONLY: u32 = 0x0000_0010;
    const CBF_SKIP_ALLNOTIFICATIONS: u32 = 0x003C_0000;
    const CP_WINUNICODE: i32 = 1200;
    const XTYP_EXECUTE: u32 = 0x4050;

    #[repr(C)]
    #[derive(Clone, Copy, PartialEq, Eq)]
    struct Guid {
        data1: u32,
        data2: u16,
        data3: u16,
        data4: [u8; 8],
    }

    const GUID_NULL: Guid = Guid {
        data1: 0,
        data2: 0,
        data3: 0,
        data4: [0; 8],
    };

    // IID_IDispatch = {00020400-0000-0000-C000-000000000046}
    const IID_IDISPATCH: Guid = Guid {
        data1: 0x0002_0400,
        data2: 0x0000,
        data3: 0x0000,
        data4: [0xC0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x46],
    };

    #[repr(C)]
    struct Variant {
        vt: u16,
        reserved1: u16,
        reserved2: u16,
        reserved3: u16,
        data: [usize; 2],
    }

    impl Variant {
        fn empty() -> Self {
            Self {
                vt: 0,
                reserved1: 0,
                reserved2: 0,
                reserved3: 0,
                data: [0, 0],
            }
        }
    }

    #[repr(C)]
    struct DispParams {
        rgvarg: *mut Variant,
        rgdispid_named_args: *mut i32,
        c_args: u32,
        c_named_args: u32,
    }

    #[repr(C)]
    struct IUnknownVtbl {
        query_interface:
            unsafe extern "system" fn(*mut c_void, *const Guid, *mut *mut c_void) -> i32,
        add_ref: unsafe extern "system" fn(*mut c_void) -> u32,
        release: unsafe extern "system" fn(*mut c_void) -> u32,
    }

    #[repr(C)]
    struct IDispatchVtbl {
        unk: IUnknownVtbl,
        get_type_info_count: unsafe extern "system" fn(*mut c_void, *mut u32) -> i32,
        get_type_info: unsafe extern "system" fn(*mut c_void, u32, u32, *mut *mut c_void) -> i32,
        get_ids_of_names: unsafe extern "system" fn(
            *mut c_void,
            *const Guid,
            *const *const u16,
            u32,
            u32,
            *mut i32,
        ) -> i32,
        invoke: unsafe extern "system" fn(
            *mut c_void,
            i32,
            *const Guid,
            u32,
            u16,
            *mut DispParams,
            *mut Variant,
            *mut c_void,
            *mut u32,
        ) -> i32,
    }

    type FnDdeCallback = unsafe extern "system" fn(
        u32,
        u32,
        *mut c_void,
        *mut c_void,
        *mut c_void,
        *mut c_void,
        usize,
        usize,
    ) -> *mut c_void;

    #[link(name = "ole32")]
    extern "system" {
        fn CoInitializeEx(pv_reserved: *mut c_void, dw_co_init: u32) -> i32;
        fn CoUninitialize();
        fn CLSIDFromProgID(lpsz_prog_id: *const u16, lp_clsid: *mut Guid) -> i32;
    }

    #[link(name = "oleaut32")]
    extern "system" {
        fn GetActiveObject(
            rclsid: *const Guid,
            pv_reserved: *mut c_void,
            ppunk: *mut *mut c_void,
        ) -> i32;
        fn SysAllocString(psz: *const u16) -> *mut u16;
        fn VariantClear(pvarg: *mut Variant) -> i32;
    }

    #[link(name = "user32")]
    extern "system" {
        fn AllowSetForegroundWindow(dw_process_id: u32) -> i32;
        fn IsWindow(hwnd: *mut c_void) -> i32;
        fn IsIconic(hwnd: *mut c_void) -> i32;
        fn ShowWindow(hwnd: *mut c_void, n_cmd_show: i32) -> i32;
        fn SetForegroundWindow(hwnd: *mut c_void) -> i32;
        fn EnumWindows(
            lp_enum_func: unsafe extern "system" fn(*mut c_void, isize) -> i32,
            lparam: isize,
        ) -> i32;
        fn GetClassNameW(hwnd: *mut c_void, lp_class_name: *mut u16, n_max_count: i32) -> i32;
        fn IsWindowVisible(hwnd: *mut c_void) -> i32;

        fn DdeInitializeW(
            pid_inst: *mut u32,
            pfn_callback: FnDdeCallback,
            af_cmd: u32,
            ul_res: u32,
        ) -> u32;
        fn DdeUninitialize(id_inst: u32) -> i32;
        fn DdeCreateStringHandleW(id_inst: u32, psz: *const u16, i_code_page: i32) -> *mut c_void;
        fn DdeFreeStringHandle(id_inst: u32, hsz: *mut c_void) -> i32;
        fn DdeConnect(
            id_inst: u32,
            hsz_service: *mut c_void,
            hsz_topic: *mut c_void,
            p_cc: *mut c_void,
        ) -> *mut c_void;
        fn DdeDisconnect(h_conv: *mut c_void) -> i32;
        fn DdeClientTransaction(
            p_data: *const u8,
            cb_data: u32,
            h_conv: *mut c_void,
            hsz_item: *mut c_void,
            w_fmt: u32,
            w_type: u32,
            dw_timeout: u32,
            pdw_result: *mut u32,
        ) -> *mut c_void;
        fn DdeFreeDataHandle(h_data: *mut c_void) -> i32;
    }

    unsafe extern "system" fn dummy_dde_callback(
        _u_type: u32,
        _u_fmt: u32,
        _h_conv: *mut c_void,
        _hsz1: *mut c_void,
        _hsz2: *mut c_void,
        _h_data: *mut c_void,
        _dw_data1: usize,
        _dw_data2: usize,
    ) -> *mut c_void {
        std::ptr::null_mut()
    }

    pub fn allow_foreground_switch() {
        unsafe {
            AllowSetForegroundWindow(ASFW_ANY);
        }
    }

    fn to_wide_nul(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    unsafe fn release_com(ptr: *mut c_void) {
        if !ptr.is_null() {
            let vtbl = *(ptr as *const *const IUnknownVtbl);
            ((*vtbl).release)(ptr);
        }
    }

    unsafe fn query_idispatch(punk: *mut c_void) -> Option<*mut c_void> {
        let vtbl = *(punk as *const *const IUnknownVtbl);
        let mut disp: *mut c_void = std::ptr::null_mut();
        let hr = ((*vtbl).query_interface)(punk, &IID_IDISPATCH, &mut disp);
        if hr >= 0 && !disp.is_null() {
            Some(disp)
        } else {
            None
        }
    }

    unsafe fn get_dispid(disp: *mut c_void, name: &str) -> Option<i32> {
        let wide = to_wide_nul(name);
        let name_ptr = wide.as_ptr();
        let mut dispid: i32 = 0;
        let vtbl = *(disp as *const *const IDispatchVtbl);
        let hr = ((*vtbl).get_ids_of_names)(
            disp,
            &GUID_NULL,
            &name_ptr,
            1,
            LOCALE_USER_DEFAULT,
            &mut dispid,
        );
        (hr >= 0).then_some(dispid)
    }

    unsafe fn invoke_method_one_bstr(disp: *mut c_void, name: &str, arg: &str) -> bool {
        let Some(dispid) = get_dispid(disp, name) else {
            return false;
        };
        let wide = to_wide_nul(arg);
        let bstr = SysAllocString(wide.as_ptr());
        if bstr.is_null() {
            return false;
        }
        let mut v_arg = Variant::empty();
        v_arg.vt = VT_BSTR;
        v_arg.data[0] = bstr as usize;

        let mut params = DispParams {
            rgvarg: &mut v_arg,
            rgdispid_named_args: std::ptr::null_mut(),
            c_args: 1,
            c_named_args: 0,
        };
        let mut res = Variant::empty();
        let vtbl = *(disp as *const *const IDispatchVtbl);
        let hr = ((*vtbl).invoke)(
            disp,
            dispid,
            &GUID_NULL,
            LOCALE_USER_DEFAULT,
            DISPATCH_METHOD,
            &mut params,
            &mut res,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        );
        VariantClear(&mut v_arg);
        VariantClear(&mut res);
        hr >= 0
    }

    unsafe fn invoke_prop_get(disp: *mut c_void, name: &str) -> Option<Variant> {
        let dispid = get_dispid(disp, name)?;
        let mut params = DispParams {
            rgvarg: std::ptr::null_mut(),
            rgdispid_named_args: std::ptr::null_mut(),
            c_args: 0,
            c_named_args: 0,
        };
        let mut res = Variant::empty();
        let vtbl = *(disp as *const *const IDispatchVtbl);
        let hr = ((*vtbl).invoke)(
            disp,
            dispid,
            &GUID_NULL,
            LOCALE_USER_DEFAULT,
            DISPATCH_PROPERTYGET,
            &mut params,
            &mut res,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        );
        if hr >= 0 {
            Some(res)
        } else {
            VariantClear(&mut res);
            None
        }
    }

    unsafe fn invoke_method_no_args(disp: *mut c_void, name: &str) -> bool {
        let Some(dispid) = get_dispid(disp, name) else {
            return false;
        };
        let mut params = DispParams {
            rgvarg: std::ptr::null_mut(),
            rgdispid_named_args: std::ptr::null_mut(),
            c_args: 0,
            c_named_args: 0,
        };
        let mut res = Variant::empty();
        let vtbl = *(disp as *const *const IDispatchVtbl);
        let hr = ((*vtbl).invoke)(
            disp,
            dispid,
            &GUID_NULL,
            LOCALE_USER_DEFAULT,
            DISPATCH_METHOD,
            &mut params,
            &mut res,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        );
        VariantClear(&mut res);
        hr >= 0
    }

    unsafe fn bring_hwnd_to_front(hwnd: *mut c_void) {
        if !hwnd.is_null() && IsWindow(hwnd) != 0 {
            if IsIconic(hwnd) != 0 {
                ShowWindow(hwnd, SW_RESTORE);
            }
            SetForegroundWindow(hwnd);
        }
    }

    unsafe fn activate_corel_app_window(app_disp: *mut c_void) {
        if let Some(mut app_win_var) = invoke_prop_get(app_disp, "AppWindow") {
            if app_win_var.vt == VT_DISPATCH && app_win_var.data[0] != 0 {
                let win_disp = app_win_var.data[0] as *mut c_void;
                let _ = invoke_method_no_args(win_disp, "Activate");
                if let Some(mut handle_var) = invoke_prop_get(win_disp, "Handle") {
                    let hwnd = match handle_var.vt {
                        VT_I4 => (handle_var.data[0] as i32 as isize) as *mut c_void,
                        VT_I8 => (handle_var.data[0] as isize) as *mut c_void,
                        _ => std::ptr::null_mut(),
                    };
                    bring_hwnd_to_front(hwnd);
                    VariantClear(&mut handle_var);
                }
            }
            VariantClear(&mut app_win_var);
        }
    }

    /// Finds an active `IDispatch` for a running CorelDRAW instance via the Windows Running Object
    /// Table (`GetActiveObject`), checking the version hinted by `exe_hint` first, then the
    /// version-independent ProgID and versioned ProgIDs (32 down to 11).
    unsafe fn find_running_corel_dispatch(exe_hint: Option<&str>) -> Option<*mut c_void> {
        let mut candidates: Vec<String> = Vec::with_capacity(24);
        if let Some(ver) = exe_hint.and_then(extract_corel_version_hint) {
            candidates.push(format!("CorelDRAW.Application.{ver}"));
        }
        candidates.push("CorelDRAW.Application".to_string());
        for v in (11..=32u32).rev() {
            let p = format!("CorelDRAW.Application.{v}");
            if !candidates.contains(&p) {
                candidates.push(p);
            }
        }

        let mut seen_clsids: Vec<Guid> = Vec::new();
        for prog_id in &candidates {
            let wide = to_wide_nul(prog_id);
            let mut clsid = GUID_NULL;
            if CLSIDFromProgID(wide.as_ptr(), &mut clsid) < 0 {
                continue;
            }
            if seen_clsids.contains(&clsid) {
                continue;
            }
            seen_clsids.push(clsid);

            let mut punk: *mut c_void = std::ptr::null_mut();
            if GetActiveObject(&clsid, std::ptr::null_mut(), &mut punk) >= 0 && !punk.is_null() {
                let disp = query_idispatch(punk);
                release_com(punk);
                if disp.is_some() {
                    return disp;
                }
            }
        }
        None
    }

    /// Detects whether a CorelDRAW main window is currently open (fast `< 1ms` window-class scan)
    /// so we only attempt DDE fallback when a CorelDRAW instance is actually running.
    fn find_running_corel_hwnd() -> *mut c_void {
        unsafe extern "system" fn enum_cb(hwnd: *mut c_void, lparam: isize) -> i32 {
            let out = &mut *(lparam as *mut *mut c_void);
            let mut buf = [0u16; 64];
            let len = GetClassNameW(hwnd, buf.as_mut_ptr(), buf.len() as i32);
            if len > 0 {
                let cls = String::from_utf16_lossy(&buf[..len as usize]);
                if cls.starts_with("CorelDRW")
                    && (IsWindowVisible(hwnd) != 0 || IsIconic(hwnd) != 0)
                {
                    *out = hwnd;
                    return 0; // stop enumeration
                }
            }
            1
        }
        let mut found: *mut c_void = std::ptr::null_mut();
        unsafe {
            EnumWindows(enum_cb, (&mut found as *mut *mut c_void) as isize);
        }
        found
    }

    fn try_open_via_dde(paths: &[PathBuf], corel_hwnd: *mut c_void) -> bool {
        let mut inst: u32 = 0;
        let init_res = unsafe {
            DdeInitializeW(
                &mut inst,
                dummy_dde_callback,
                APPCMD_CLIENTONLY | CBF_SKIP_ALLNOTIFICATIONS,
                0,
            )
        };
        if init_res != 0 || inst == 0 {
            return false;
        }

        let svc_w = to_wide_nul("CORELDRW_MOS");
        let topic_w = to_wide_nul("System");
        let mut opened_any = false;
        unsafe {
            let hsz_svc = DdeCreateStringHandleW(inst, svc_w.as_ptr(), CP_WINUNICODE);
            let hsz_topic = DdeCreateStringHandleW(inst, topic_w.as_ptr(), CP_WINUNICODE);
            if !hsz_svc.is_null() && !hsz_topic.is_null() {
                let hconv = DdeConnect(inst, hsz_svc, hsz_topic, std::ptr::null_mut());
                if !hconv.is_null() {
                    for p in paths {
                        let cmd = format_dde_open_cmd(p);
                        let wide = to_wide_nul(&cmd);
                        let bytes = std::slice::from_raw_parts(
                            wide.as_ptr() as *const u8,
                            wide.len() * 2,
                        );
                        let hres = DdeClientTransaction(
                            bytes.as_ptr(),
                            bytes.len() as u32,
                            hconv,
                            std::ptr::null_mut(),
                            0,
                            XTYP_EXECUTE,
                            4000,
                            std::ptr::null_mut(),
                        );
                        if !hres.is_null() {
                            opened_any = true;
                            DdeFreeDataHandle(hres);
                        }
                    }
                    DdeDisconnect(hconv);
                }
            }
            if !hsz_svc.is_null() {
                DdeFreeStringHandle(inst, hsz_svc);
            }
            if !hsz_topic.is_null() {
                DdeFreeStringHandle(inst, hsz_topic);
            }
            DdeUninitialize(inst);

            if opened_any {
                bring_hwnd_to_front(corel_hwnd);
            }
        }
        opened_any
    }

    pub fn try_open_in_running_coreldraw(
        paths: &[PathBuf],
        exe_hint: Option<&str>,
    ) -> Result<bool, String> {
        unsafe {
            let hr_co = CoInitializeEx(std::ptr::null_mut(), COINIT_APARTMENTTHREADED);
            let should_uninit = hr_co == S_OK || hr_co == S_FALSE;

            // 1. Primary path: Direct COM Automation into the running CorelDRAW instance (instant, no DDE broadcast)
            if let Some(app_disp) = find_running_corel_dispatch(exe_hint) {
                let mut opened_any = false;
                for p in paths {
                    let norm = normalize_windows_doc_path(p);
                    if invoke_method_one_bstr(app_disp, "OpenDocument", &norm) {
                        opened_any = true;
                    }
                }
                if opened_any {
                    activate_corel_app_window(app_disp);
                }
                release_com(app_disp);
                if should_uninit {
                    CoUninitialize();
                }
                if opened_any {
                    return Ok(true);
                }
            }

            if should_uninit {
                CoUninitialize();
            }
        }

        // 2. Fallback: Direct DDEML (`CORELDRW_MOS` / `System`) ONLY if a CorelDRAW window is open
        let corel_hwnd = find_running_corel_hwnd();
        Ok(!corel_hwnd.is_null() && try_open_via_dde(paths, corel_hwnd))
    }

    #[cfg(test)]
    pub(crate) fn verify_com_abi_sizes() {
        assert_eq!(std::mem::size_of::<Guid>(), 16);
        assert_eq!(std::mem::size_of::<Variant>(), 24);
        assert_eq!(std::mem::size_of::<DispParams>(), 24);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_coreldraw_executables_versions_and_documents() {
        assert!(is_coreldraw_exe(
            r#""C:\Program Files\Corel\CorelDRAW Graphics Suite\26\Programs64\CorelDrw.exe""#
        ));
        assert!(is_coreldraw_exe(r"C:\Corel\CorelDRW.exe"));
        assert!(!is_coreldraw_exe(r"C:\Program Files\Inkscape\inkscape.exe"));

        assert_eq!(
            extract_corel_version_hint(
                r"C:\Program Files\Corel\CorelDRAW Graphics Suite\26\Programs64\CorelDrw.exe"
            ),
            Some(26)
        );
        assert_eq!(
            extract_corel_version_hint(
                r"C:\Program Files\Corel\CorelDRAW Graphics Suite X8\Programs64\CorelDRW.exe"
            ),
            Some(18)
        );
        assert_eq!(extract_corel_version_hint(r"C:\Tools\CorelDrw.exe"), None);

        assert!(is_coreldraw_doc_path(Path::new("logo.cdr")));
        assert!(is_coreldraw_doc_path(Path::new("badge.CMX")));
        assert!(!is_coreldraw_doc_path(Path::new("photo.png")));

        assert_eq!(
            format_dde_open_cmd(Path::new(r"C:\My Art\Logo 1.cdr")),
            r#"[O("C:\My Art\Logo 1.cdr")]"#
        );

        #[cfg(windows)]
        win_corel::verify_com_abi_sizes();
    }
}
