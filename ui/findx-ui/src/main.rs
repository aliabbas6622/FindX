#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

#[cfg(windows)]
mod engine;
#[cfg(windows)]
mod preview;

#[cfg(windows)]
mod app {
    use crate::engine::{FileResultItem, FilterTab, SearchEngine};
    use std::cell::RefCell;
    use std::mem::zeroed;
    use std::path::PathBuf;
    use std::sync::Arc;
    use windows::{
        core::{w, PCWSTR, PWSTR},
        Win32::{
            Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM},
            Graphics::{
                Dwm::{
                    DwmExtendFrameIntoClientArea, DwmSetWindowAttribute, DWMSBT_TRANSIENTWINDOW,
                    DWMWA_SYSTEMBACKDROP_TYPE, DWMWA_USE_IMMERSIVE_DARK_MODE,
                    DWMWA_WINDOW_CORNER_PREFERENCE,
                },
                Gdi::{
                    BeginPaint, BitBlt, CreateCompatibleDC, CreateDIBSection, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS, CreateFontW,
                    CreateRectRgn, SetWindowRgn, CreateSolidBrush, DeleteDC, GetStockObject, NULL_BRUSH, DeleteObject, DrawTextW, EndPaint,
                    InvalidateRect, SelectObject, SetBkColor, SetBkMode, SetTextColor,
                    CLEARTYPE_QUALITY, DEFAULT_CHARSET, DEFAULT_PITCH, DT_END_ELLIPSIS, DT_LEFT,
                    DT_NOPREFIX, DT_RIGHT, DT_SINGLELINE, DT_VCENTER, FF_SWISS, FW_BOLD, FW_MEDIUM,
                    FW_NORMAL, FW_SEMIBOLD, HDC, HFONT, PAINTSTRUCT, SRCCOPY, TRANSPARENT,
                },
                GdiPlus::{
                    FillModeWinding, GdipAddPathArcI, GdipClosePathFigure, GdipCreateBitmapFromScan0,
                    GdipCreateFontFromDC,
                    GdipCreatePath, GdipCreatePen1, GdipCreateSolidFill, GdipCloneStringFormat,
                    GdipStringFormatGetGenericTypographic,
                    GdipDeleteBrush, GdipDeleteFont, GdipDeleteGraphics, GdipDeletePath,
                    GdipDeletePen, GdipDeleteStringFormat, GdipDisposeImage, GdipDrawEllipseI,
                    GdipDrawImageRectI, GdipDrawLineI, GdipDrawPath, GdipDrawRectangleI, GdipDrawString,
                    GdipFillEllipseI, GdipFillPath, GdipFillRectangleI,
                    GdipGetImageGraphicsContext, GdipSetSmoothingMode, GdipSetStringFormatAlign, GdipSetClipRectI, GdipTranslateWorldTransform, GdipScaleWorldTransform, GdipResetWorldTransform, MatrixOrderPrepend, StringAlignmentFar, GdipResetClip, CombineModeReplace,
                    GdipSetStringFormatFlags, GdipSetStringFormatLineAlign,
                    GdipSetStringFormatTrimming, GdipSetTextRenderingHint, GdiplusShutdown,
                    GdiplusStartup, GdiplusStartupInput, GpBitmap, GpBrush, GpFont, GpGraphics,
                    GpImage, GpPath, GpPen, GpStringFormat, RectF, SmoothingModeAntiAlias,
                    StringAlignmentCenter, StringAlignmentNear, StringTrimmingEllipsisCharacter,
                    TextRenderingHintAntiAliasGridFit, UnitPixel,
                },
            },
            System::{
                Com::{
                    CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize,
                    CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED,
                },
                DataExchange::{CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData},
                LibraryLoader::GetModuleHandleW,
                Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE},
            },
            UI::{
                Controls::{MARGINS, DRAWITEMSTRUCT, MEASUREITEMSTRUCT, ODS_SELECTED, ODT_MENU},
                HiDpi::{
                    GetDpiForSystem, GetDpiForWindow, SetProcessDpiAwarenessContext,
                    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
                },
                Input::KeyboardAndMouse::{
                    GetFocus, GetKeyState, ReleaseCapture, SetCapture, VK_BACK, RegisterHotKey, SetFocus, UnregisterHotKey, MOD_CONTROL,
                    VK_CONTROL, VK_DOWN, VK_ESCAPE, VK_P, VK_RETURN, VK_SPACE, VK_UP,
                },
                Shell::{
                    FileOpenDialog, IFileOpenDialog, IShellItem, ShellExecuteW, FOS_PICKFOLDERS,
                    SIGDN_FILESYSPATH,
                },
                WindowsAndMessaging::*,
            },
        },
    };

    const LOGICAL_W: i32 = 760;
    const LOGICAL_H: i32 = 480;
    const TOP_H: i32 = 58;
    const TABS_Y: i32 = 62; // 'Results' section header band
    const TABS_H: i32 = 22;
    const LIST_TOP: i32 = 86;
    const BOT_Y: i32 = 442;
    const ROW_H: i32 = 44;

    const ICON_BYTES: &[u8] = include_bytes!("../assets/findx.ico");

    const ID_QUERY: usize = 101;
    const TIMER_DEBOUNCE: usize = 1;
    const TIMER_HOVER_ANIMATION: usize = 2;
    const HOTKEY_TOGGLE: i32 = 1;
    const WM_APP_INDEX_PROGRESS: u32 = WM_APP + 1;
    const WM_APP_INDEX_DONE: u32 = WM_APP + 2;
    const WM_APP_PREVIEW: u32 = WM_APP + 3;
    const TIMER_PREVIEW: usize = 3;
    const TIMER_SEL: usize = 4;

    const CMD_OPEN: usize = 1001;
    const CMD_REVEAL: usize = 1002;
    const CMD_COPY_PATH: usize = 1003;
    const CMD_INDEX_FOLDER: usize = 1004;
    const CMD_REINDEX_PC: usize = 1005;
    const CMD_EXIT: usize = 1006;
    const CMD_COPY_NAME: usize = 1007;
    const CMD_OPEN_WITH: usize = 1008;
    const CMD_RUN_ADMIN: usize = 1009;
    const CMD_PREVIEW: usize = 1010;
    const CMD_FILTER: usize = 2000; // + index into TABS

    const fn rgb(r: u8, g: u8, b: u8) -> COLORREF {
        COLORREF(((b as u32) << 16) | ((g as u32) << 8) | (r as u32))
    }

    const fn argb(a: u8, r: u8, g: u8, b: u8) -> u32 {
        ((a as u32) << 24) | ((r as u32) << 16) | ((g as u32) << 8) | (b as u32)
    }

    thread_local! {
        static WHEEL: std::cell::Cell<i32> = const { std::cell::Cell::new(0) };
        static POPUP: RefCell<Option<Popup>> = const { RefCell::new(None) };
        static GLASS: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
        static CUR_GP: std::cell::Cell<*mut GpGraphics> = const { std::cell::Cell::new(std::ptr::null_mut()) };
    }

    /// Light palette -> translucent dark-glass ARGB (only when the acrylic backdrop is active).
    fn glass_map(c: COLORREF) -> Option<u32> {
        let m = |a, r, g, b| Some(argb(a, r, g, b));
        if c == BG_MAIN { m(0xB0, 16, 22, 18) }
        else if c == BG_BOTTOM { m(0xC8, 10, 14, 12) }
        else if c == BG_KEYCAP { m(0x28, 255, 255, 255) }
        else if c == BG_ROW_SEL { m(0x5A, 165, 214, 167) }
        else if c == BG_ROW_HOVER { m(0x1E, 255, 255, 255) }
        else if c == BG_PREVIEW { m(0x18, 255, 255, 255) }
        else if c == BORDER_SUBTLE { m(0x30, 255, 255, 255) }
        else if c == BORDER_SEL { m(0xB0, 165, 214, 167) }
        else if c == CARET { m(255, 165, 214, 167) }
        else if c == EDGE_LIGHT { m(0x40, 255, 255, 255) }
        else if c == ACCENT_GREEN { m(0xC8, 70, 120, 74) }
        else if c == TEXT_PRIMARY { m(255, 240, 245, 240) }
        else if c == TEXT_MUTED { m(255, 198, 208, 199) }
        else if c == TEXT_DIM { m(255, 158, 170, 159) }
        else { None }
    }

    fn to_argb(c: COLORREF) -> u32 {
        if GLASS.get() {
            if let Some(v) = glass_map(c) {
                return v;
            }
        }
        let r = (c.0 & 0xFF) as u8;
        let g = ((c.0 >> 8) & 0xFF) as u8;
        let b = ((c.0 >> 16) & 0xFF) as u8;
        argb(255, r, g, b)
    }

    fn blend_color(from: COLORREF, to: COLORREF, amount: f32) -> COLORREF {
        let mix = |shift: u32| {
            let a = ((from.0 >> shift) & 0xff) as f32;
            let b = ((to.0 >> shift) & 0xff) as f32;
            (a + (b - a) * amount.clamp(0.0, 1.0)).round() as u32
        };
        COLORREF(mix(0) | (mix(8) << 8) | (mix(16) << 16))
    }

    /// Opaque field behind the EDIT control in glass mode (EDIT cannot render on alpha).
    const EDIT_FIELD: COLORREF = rgb(40, 40, 43);
    const EDIT_TEXT: COLORREF = rgb(245, 245, 246);

    // FindX light palette: warm white surfaces with the supplied sage accent.
    const BG_MAIN: COLORREF = rgb(249, 251, 249);
    const BG_ROW_SEL: COLORREF = rgb(220, 238, 221);
    const BG_ROW_HOVER: COLORREF = rgb(239, 246, 239);
    const BG_KEYCAP: COLORREF = rgb(233, 237, 233);
    const BG_PREVIEW: COLORREF = rgb(255, 255, 255);
    const BG_BOTTOM: COLORREF = rgb(235, 244, 235);
    const BORDER_SUBTLE: COLORREF = rgb(215, 225, 216);
    const BORDER_SEL: COLORREF = rgb(165, 214, 168);
    const EDGE_LIGHT: COLORREF = rgb(250, 250, 251);
    const CARET: COLORREF = rgb(165, 214, 169);
    const ACCENT_GREEN: COLORREF = rgb(165, 214, 167);
    const TEXT_PRIMARY: COLORREF = rgb(27, 34, 28);
    const TEXT_MUTED: COLORREF = rgb(78, 91, 79);
    const TEXT_DIM: COLORREF = rgb(112, 124, 113);

    #[derive(Clone, Copy)]
    struct TabRect {
        tab: Option<FilterTab>,
        label: &'static str,
    }

    const TABS: [TabRect; 5] = [
        TabRect {
            tab: Some(FilterTab::All),
            label: "All",
        },
        TabRect {
            tab: Some(FilterTab::Files),
            label: "Files",
        },
        TabRect {
            tab: Some(FilterTab::Folders),
            label: "Folders",
        },
        TabRect {
            tab: Some(FilterTab::Apps),
            label: "Apps",
        },
        TabRect {
            tab: Some(FilterTab::Web),
            label: "Web",
        },
    ];

    struct IndexProgressMsg {
        stage: String,
        total: usize,
    }

    struct AppState {
        hwnd: HWND,
        query_hwnd: HWND,
        orig_edit_proc: isize,
        dpi: u32,
        engine: Arc<SearchEngine>,
        active_tab: FilterTab,
        results: Vec<FileResultItem>,
        selected: usize,
        hover_row: Option<usize>,
        hover_mix: f32,
        hover_goal: f32,
        sel_pos: f32, // animated highlight row (relative to scroll_offset)
        hover_btn: Option<u8>, // 1 = min, 2 = close
        scroll_offset: usize,
        /// None = auto (open when the selection is previewable); Some = Ctrl+P override.
        preview_pref: Option<bool>,
        preview_tx: std::sync::mpsc::Sender<crate::preview::Request>,
        preview_gen: u64,
        preview: Option<Arc<crate::preview::Preview>>,
        font_mono: HFONT,
        is_indexing: bool,
        glass_enabled: bool,
        status_text: String,
        font_query: HFONT,
        font_title: HFONT,
        font_sub: HFONT,
        font_small: HFONT,
        font_badge: HFONT,
    }

    thread_local! {
        static STATE: RefCell<Option<AppState>> = const { RefCell::new(None) };
    }

    use s as s_;
    #[inline]
    fn s(px: i32, dpi: u32) -> i32 {
        (px * dpi as i32 + 48) / 96
    }

    #[inline]
    fn uns(px: i32, dpi: u32) -> i32 {
        (px * 96 + (dpi as i32 / 2)) / dpi as i32
    }

    pub fn run() -> windows::core::Result<()> {
        unsafe {
            let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        }

        let engine = match SearchEngine::new() {
            Ok(e) => e,
            Err(err) => {
                eprintln!("FindX engine init failed: {err}");
                return Ok(());
            }
        };

        unsafe {
            let mut gp_token = 0usize;
            let gp_input = GdiplusStartupInput {
                GdiplusVersion: 1,
                ..zeroed()
            };
            let _ = GdiplusStartup(&mut gp_token, &gp_input, std::ptr::null_mut());

            // Own taskbar identity so Windows takes the icon from our window, not a cached exe-path entry.
            let _ = windows::Win32::UI::Shell::SetCurrentProcessExplicitAppUserModelID(w!("FindX.Search"));

            let sys_dpi = GetDpiForSystem().max(96);
            let win_w = s(LOGICAL_W, sys_dpi);
            let win_h = s(LOGICAL_H, sys_dpi);

            let instance = GetModuleHandleW(None)?.into();
            let wc = WNDCLASSW {
                hCursor: LoadCursorW(None, IDC_ARROW)?,
                hIcon: LoadIconW(instance, PCWSTR(1 as *const u16)).unwrap_or_default(), // exe icon resource (build.rs)
                hInstance: instance,
                lpszClassName: w!("FindXSpotlightWindow"),
                lpfnWndProc: Some(window_proc),
                hbrBackground: CreateSolidBrush(BG_MAIN),
                style: CS_DBLCLKS,
                ..zeroed()
            };
            RegisterClassW(&wc);
            RegisterClassW(&WNDCLASSW {
                hCursor: LoadCursorW(None, IDC_ARROW)?,
                hInstance: instance,
                lpszClassName: w!("FindXPopup"),
                lpfnWndProc: Some(popup_proc),
                ..zeroed()
            });

            let screen_w = GetSystemMetrics(SM_CXSCREEN);
            let screen_h = GetSystemMetrics(SM_CYSCREEN);
            let x = (screen_w - win_w) / 2;
            let y = (screen_h - win_h) / 3;

            let hwnd = CreateWindowExW(
                WS_EX_APPWINDOW | WS_EX_LAYERED,
                w!("FindXSpotlightWindow"),
                w!("FindX"),
                WS_POPUP | WS_MINIMIZEBOX, // no CLIPCHILDREN: parent DIB must cover the edit rect
                x,
                y,
                win_w,
                win_h,
                None,
                None,
                instance,
                None,
            )?;

            let actual_dpi = GetDpiForWindow(hwnd).max(96);
            if actual_dpi != sys_dpi {
                let _ = SetWindowPos(
                    hwnd,
                    None,
                    0,
                    0,
                    s(LOGICAL_W, actual_dpi),
                    s(LOGICAL_H, actual_dpi),
                    SWP_NOMOVE | SWP_NOZORDER,
                );
            }

            let dark = 0i32;
            let corners = 2i32; // DWMWCP_ROUND
            let _ = DwmSetWindowAttribute(
                hwnd,
                DWMWA_USE_IMMERSIVE_DARK_MODE,
                &dark as *const _ as _,
                4,
            );
            let _ = DwmSetWindowAttribute(
                hwnd,
                DWMWA_WINDOW_CORNER_PREFERENCE,
                &corners as *const _ as _,
                4,
            );
            let backdrop = DWMSBT_TRANSIENTWINDOW.0;
            let _ = DwmSetWindowAttribute(
                hwnd,
                DWMWA_SYSTEMBACKDROP_TYPE,
                &backdrop as *const _ as _,
                4,
            );
            // Acrylic backdrop; everything is painted with GDI+ into a 32-bit ARGB DIB so
            // text/fills carry real alpha. If the backdrop is unsupported (Win10) paint opaque.
            let glass_enabled = DwmSetWindowAttribute(
                hwnd,
                DWMWA_SYSTEMBACKDROP_TYPE,
                &backdrop as *const _ as _,
                4,
            )
            .is_ok()
                && DwmExtendFrameIntoClientArea(
                    hwnd,
                    &MARGINS {
                        cxLeftWidth: -1,
                        cxRightWidth: -1,
                        cyTopHeight: -1,
                        cyBottomHeight: -1,
                    },
                )
                .is_ok();
            GLASS.set(glass_enabled);

            let _ = RegisterHotKey(hwnd, HOTKEY_TOGGLE, MOD_CONTROL, VK_SPACE.0 as u32);

            let icon_path = engine.data_dir().join("findx.ico");
            let _ = std::fs::write(&icon_path, ICON_BYTES);
            let wicon = wide(&icon_path.to_string_lossy());
            if let Ok(hicon) = LoadImageW(
                None,
                PCWSTR(wicon.as_ptr()),
                IMAGE_ICON,
                0,
                0,
                LR_LOADFROMFILE | LR_DEFAULTSIZE,
            ) {
                let _ = SendMessageW(
                    hwnd,
                    WM_SETICON,
                    WPARAM(ICON_BIG as usize),
                    LPARAM(hicon.0 as isize),
                );
                let _ = SendMessageW(
                    hwnd,
                    WM_SETICON,
                    WPARAM(ICON_SMALL as usize),
                    LPARAM(hicon.0 as isize),
                );
            }

            init_state(hwnd, actual_dpi, engine, glass_enabled);
            fade(hwnd, true);
            let _ = SetForegroundWindow(hwnd);
            SetFocus(STATE.with(|s| s.borrow().as_ref().unwrap().query_hwnd)).ok();

            let mut msg = MSG::default();
            while GetMessageW(&mut msg, None, 0, 0).as_bool() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            let _ = UnregisterHotKey(hwnd, HOTKEY_TOGGLE);
            GdiplusShutdown(gp_token);
        }
        Ok(())
    }

    /// macOS-style short ease-out fade; blocks ~120 ms at most.
    unsafe fn fade(hwnd: HWND, show: bool) {
        const STEPS: u32 = 8;
        if show {
            let _ = SetLayeredWindowAttributes(hwnd, COLORREF(0), 0, LWA_ALPHA);
            let _ = ShowWindow(hwnd, SW_SHOW);
        }
        for i in 1..=STEPS {
            let t = i as f32 / STEPS as f32;
            let e = 1.0 - (1.0 - t).powi(3);
            let a = if show { e } else { 1.0 - e };
            let _ = SetLayeredWindowAttributes(hwnd, COLORREF(0), (a * 255.0) as u8, LWA_ALPHA);
            std::thread::sleep(std::time::Duration::from_millis(14));
        }
        if !show {
            close_popup();
            let _ = ShowWindow(hwnd, SW_HIDE);
            let _ = SetLayeredWindowAttributes(hwnd, COLORREF(0), 255, LWA_ALPHA);
        }
    }

    unsafe fn make_font(height: i32, weight: i32, dpi: u32) -> HFONT {
        CreateFontW(
            s(height, dpi),
            0,
            0,
            0,
            weight,
            0,
            0,
            0,
            DEFAULT_CHARSET.0 as u32,
            0,
            0,
            CLEARTYPE_QUALITY.0 as u32,
            (DEFAULT_PITCH.0 | FF_SWISS.0) as u32,
            w!("Segoe UI"),
        )
    }

    unsafe fn make_mono(dpi: u32) -> HFONT {
        let hdc = windows::Win32::Graphics::Gdi::GetDC(None);
        let mut font = HFONT::default();
        for (face, name) in [(w!("Cascadia Mono"), "Cascadia Mono"), (w!("Consolas"), "Consolas")] {
            let f = CreateFontW(
                s(-12, dpi), 0, 0, 0, FW_NORMAL.0 as i32, 0, 0, 0, DEFAULT_CHARSET.0 as u32, 0, 0,
                CLEARTYPE_QUALITY.0 as u32, 49, face,
            );
            let old = SelectObject(hdc, f);
            let mut buf = [0u16; 64];
            let n = windows::Win32::Graphics::Gdi::GetTextFaceW(hdc, Some(&mut buf)) as usize;
            SelectObject(hdc, old);
            let got = String::from_utf16_lossy(&buf[..n.saturating_sub(1)]);
            if got.eq_ignore_ascii_case(name) || name == "Consolas" {
                font = f;
                break;
            }
            let _ = DeleteObject(f);
        }
        windows::Win32::Graphics::Gdi::ReleaseDC(None, hdc);
        font
    }

    fn preview_kind(item: &FileResultItem) -> crate::preview::Kind {
        if item.is_dir || item.is_app || item.is_web {
            crate::preview::Kind::None
        } else {
            crate::preview::kind_of(&item.name)
        }
    }

    fn preview_open(st: &AppState) -> bool {
        st.preview_pref.unwrap_or_else(|| {
            st.results
                .get(st.selected)
                .is_some_and(|i| preview_kind(i) != crate::preview::Kind::None)
        })
    }

    unsafe fn schedule_preview() {
        if let Some(h) = STATE.with(|s| s.borrow().as_ref().map(|st| st.hwnd)) {
            let _ = SetTimer(h, TIMER_PREVIEW, 80, None);
        }
    }

    /// Pane body area in logical px: x 478..732, y LIST_TOP+50..+290.
    const PV_X: i32 = 478;
    const PV_W: i32 = LOGICAL_W - 28 - 478;
    const PV_Y: i32 = LIST_TOP + 50;
    const PV_H: i32 = 240;
    const PV_LINE: i32 = 14;

    unsafe fn send_preview() {
        STATE.with(|s| {
            let mut b = s.borrow_mut();
            let Some(st) = b.as_mut() else { return };
            let Some(item) = st.results.get(st.selected).cloned() else { return };
            if !preview_open(st) || preview_kind(&item) == crate::preview::Kind::None {
                return;
            }
            st.preview_gen += 1;
            let _ = st.preview_tx.send(crate::preview::Request {
                gen: st.preview_gen,
                path: item.full_path,
                w: s_(PV_W, st.dpi),
                h: s_(PV_H - 22, st.dpi),
                lines: (PV_H / PV_LINE) as usize,
                hwnd: st.hwnd.0 as isize,
                msg: WM_APP_PREVIEW,
            });
        });
    }

    unsafe fn init_state(hwnd: HWND, dpi: u32, engine: Arc<SearchEngine>, glass_enabled: bool) {
        let font_query = make_font(-20, FW_NORMAL.0 as i32, dpi);
        let font_title = make_font(-15, FW_SEMIBOLD.0 as i32, dpi);
        let font_sub = make_font(-12, FW_NORMAL.0 as i32, dpi);
        let font_small = make_font(-12, FW_MEDIUM.0 as i32, dpi);
        let font_badge = make_font(-10, FW_BOLD.0 as i32, dpi);

        let query_hwnd = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            w!("EDIT"),
            w!(""),
            WS_CHILD | WS_VISIBLE | WINDOW_STYLE(ES_AUTOHSCROLL as u32),
            s(56, dpi),
            s(16, dpi),
            s(498, dpi),
            s(28, dpi),
            hwnd,
            HMENU(ID_QUERY as *mut _),
            None,
            None,
        )
        .unwrap_or_default();

        // Invisible but focused: empty region = no painting/hit-testing; typing, IME, paste, undo
        // still work. The parent draws text/caret/selection itself (see paint).
        let _ = SetWindowRgn(query_hwnd, CreateRectRgn(0, 0, 0, 0), false);
        // Themed EDIT paints its own (white) background and ignores WM_CTLCOLOREDIT; go classic.
        let _ = windows::Win32::UI::Controls::SetWindowTheme(query_hwnd, w!(""), w!(""));
        SendMessageW(
            query_hwnd,
            WM_SETFONT,
            WPARAM(font_query.0 as usize),
            LPARAM(1),
        );
        

        let orig_edit_proc =
            SetWindowLongPtrW(query_hwnd, GWLP_WNDPROC, edit_proc as *const () as isize);

        let initial_count = engine.indexed_count();
        let needs_index = initial_count < 100 || engine.has_unindexed_targets();
        let status_text = if needs_index {
            "Indexing computer...".to_string()
        } else {
            format!("{} indexed", thousands(initial_count))
        };

        let state = AppState {
            hwnd,
            query_hwnd,
            orig_edit_proc,
            dpi,
            engine: Arc::clone(&engine),
            active_tab: FilterTab::All,
            results: Vec::new(),
            selected: 0,
            hover_row: None,
            hover_mix: 0.0,
            hover_goal: 0.0,
            sel_pos: 0.0,
            hover_btn: None,
            scroll_offset: 0,
            preview_pref: None,
            preview_tx: crate::preview::spawn(),
            preview_gen: 0,
            preview: None,
            font_mono: make_mono(dpi),
            is_indexing: needs_index,
            glass_enabled,
            status_text,
            font_query,
            font_title,
            font_sub,
            font_small,
            font_badge,
        };

        STATE.with(|s| *s.borrow_mut() = Some(state));

        // Always run: skips fresh targets, rescans stale ones, then starts live watchers.
        spawn_whole_pc_index(engine, hwnd.0 as isize);
        run_search_now();
    }

    fn spawn_whole_pc_index(engine: Arc<SearchEngine>, hwnd_raw: isize) {
        std::thread::spawn(move || {
            let mut last_update = std::time::Instant::now();
            let res = engine.index_whole_computer(|stage, _seen, total| {
                if last_update.elapsed() < std::time::Duration::from_millis(200) {
                    return;
                }
                last_update = std::time::Instant::now();
                let msg = Box::new(IndexProgressMsg {
                    stage: stage.to_string(),
                    total,
                });
                unsafe {
                    let _ = PostMessageW(
                        HWND(hwnd_raw as *mut _),
                        WM_APP_INDEX_PROGRESS,
                        WPARAM(0),
                        LPARAM(Box::into_raw(msg) as isize),
                    );
                }
            });
            engine.start_watchers();
            let boxed = Box::new(res);
            unsafe {
                let _ = PostMessageW(
                    HWND(hwnd_raw as *mut _),
                    WM_APP_INDEX_DONE,
                    WPARAM(0),
                    LPARAM(Box::into_raw(boxed) as isize),
                );
            }
        });
    }

    fn spawn_folder_index(engine: Arc<SearchEngine>, dir: PathBuf, hwnd_raw: isize) {
        std::thread::spawn(move || {
            let mut last_update = std::time::Instant::now();
            let label = dir
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("folder")
                .to_string();
            let res = engine
                .index_single_folder(&dir, |_seen, total| {
                    if last_update.elapsed() < std::time::Duration::from_millis(200) {
                        return;
                    }
                    last_update = std::time::Instant::now();
                    let msg = Box::new(IndexProgressMsg {
                        stage: label.clone(),
                        total,
                    });
                    unsafe {
                        let _ = PostMessageW(
                            HWND(hwnd_raw as *mut _),
                            WM_APP_INDEX_PROGRESS,
                            WPARAM(0),
                            LPARAM(Box::into_raw(msg) as isize),
                        );
                    }
                })
                .map(|(_, total)| total);
            let boxed = Box::new(res);
            unsafe {
                let _ = PostMessageW(
                    HWND(hwnd_raw as *mut _),
                    WM_APP_INDEX_DONE,
                    WPARAM(0),
                    LPARAM(Box::into_raw(boxed) as isize),
                );
            }
        });
    }

    unsafe extern "system" fn edit_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        let orig = STATE.with(|s| s.borrow().as_ref().map(|st| st.orig_edit_proc).unwrap_or(0));
        if matches!(msg, WM_KEYDOWN | WM_KEYUP | WM_CHAR) && popup_key(msg, wparam) {
            return LRESULT(0);
        }
        if msg == WM_KEYDOWN {
            let vk = wparam.0 as u16;
            let ctrl = (GetKeyState(VK_CONTROL.0 as i32) as u16 & 0x8000) != 0;
            if vk == VK_DOWN.0 {
                move_selection(1);
                return LRESULT(0);
            } else if vk == VK_UP.0 {
                move_selection(-1);
                return LRESULT(0);
            } else if vk == VK_RETURN.0 {
                open_selected();
                return LRESULT(0);
            } else if vk == VK_ESCAPE.0 {
                let mut buf = [0u16; 8];
                let len = GetWindowTextW(hwnd, &mut buf);
                if len > 0 {
                    let _ = SetWindowTextW(hwnd, w!(""));
                } else {
                    let parent = STATE.with(|s| s.borrow().as_ref().map(|st| st.hwnd));
                    if let Some(p) = parent {
                        fade(p, false);
                    }
                }
                return LRESULT(0);
            } else if ctrl && vk == 0x4B {
                open_popup(PopupKind::Actions, None);
                return LRESULT(0);
            } else if vk == 0x09 {
                cycle_tab();
                return LRESULT(0);
            } else if ctrl && vk == VK_P.0 {
                toggle_preview();
                return LRESULT(0);
            }
        }
        let r = CallWindowProcW(std::mem::transmute(orig), hwnd, msg, wparam, lparam);
        // caret/selection/focus moved: redraw the search field
        if matches!(msg, WM_KEYDOWN | WM_KEYUP | WM_CHAR | WM_SETFOCUS | WM_KILLFOCUS | WM_IME_COMPOSITION | WM_PASTE | WM_CUT | WM_UNDO) {
            let parent = STATE.with(|s| s.borrow().as_ref().map(|st| st.hwnd));
            if let Some(p) = parent {
                invalidate_query(p);
            }
        }
        r
    }

    fn thousands(n: usize) -> String {
        let d = n.to_string();
        let mut out = String::new();
        for (i, c) in d.chars().enumerate() {
            if i > 0 && (d.len() - i) % 3 == 0 {
                out.push(',');
            }
            out.push(c);
        }
        out
    }

    /// "C:\Users\me\Documents\Reports" -> "…\Documents\Reports"
    fn short_path(item: &FileResultItem) -> String {
        if item.is_app || item.is_web {
            return item.subtitle.clone();
        }
        let parent = std::path::Path::new(&item.full_path).parent().map(|p| p.to_string_lossy().into_owned()).unwrap_or_default();
        let parts: Vec<&str> = parent.split('\\').filter(|p| !p.is_empty()).collect();
        if parts.len() > 2 { format!("\u{2026}\\{}\\{}", parts[parts.len() - 2], parts[parts.len() - 1]) } else { parent }
    }

    fn type_label(item: &FileResultItem) -> String {
        if item.is_dir { "Folder".into() } else if item.is_app { "App".into() } else if item.is_web { "Web".into() }
        else { item.extension.as_deref().filter(|e| !e.is_empty()).map(|e| e.to_uppercase()).unwrap_or_else(|| "File".into()) }
    }

    /// Next filter in All/Files/Folders/Apps/Web (Tab key / dropdown chip until the Phase 4 popup).
    unsafe fn cycle_tab() {
        let ok = STATE.with(|s| {
            let mut b = s.borrow_mut();
            let Some(st) = b.as_mut() else { return false };
            let i = TABS.iter().position(|t| t.tab == Some(st.active_tab)).unwrap_or(0);
            if let Some(t) = TABS[(i + 1) % TABS.len()].tab {
                st.active_tab = t;
            }
            true
        });
        if ok {
            run_search_now();
        }
    }

    unsafe fn invalidate_query(hwnd: HWND) {
        let dpi = GetDpiForWindow(hwnd);
        let rc = RECT { left: s(48, dpi), top: s(8, dpi), right: s(560, dpi), bottom: s(52, dpi) };
        let _ = InvalidateRect(hwnd, Some(&rc), false);
    }

    unsafe extern "system" fn window_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        match msg {
            WM_HOTKEY => {
                if wparam.0 as i32 == HOTKEY_TOGGLE {
                    if IsWindowVisible(hwnd).as_bool() && !IsIconic(hwnd).as_bool() {
                        fade(hwnd, false);
                    } else {
                        if IsIconic(hwnd).as_bool() {
                            let _ = ShowWindow(hwnd, SW_RESTORE);
                        } else {
                            fade(hwnd, true);
                        }
                        let _ = SetForegroundWindow(hwnd);
                        let qh = STATE.with(|s| s.borrow().as_ref().map(|st| st.query_hwnd));
                        if let Some(qh) = qh {
                            let _ = SetFocus(qh);
                        }
                    }
                }
                LRESULT(0)
            }
            WM_DPICHANGED => {
                let new_dpi = (wparam.0 & 0xFFFF) as u32;
                let rc = &*(lparam.0 as *const RECT);
                let _ = SetWindowPos(
                    hwnd,
                    None,
                    rc.left,
                    rc.top,
                    rc.right - rc.left,
                    rc.bottom - rc.top,
                    SWP_NOZORDER | SWP_NOACTIVATE,
                );
                update_dpi_fonts(new_dpi);
                let _ = InvalidateRect(hwnd, None, false);
                LRESULT(0)
            }
            WM_COMMAND => {
                let id = (wparam.0 & 0xFFFF) as usize;
                let code = ((wparam.0 >> 16) & 0xFFFF) as u16;
                if id == ID_QUERY && code == EN_CHANGE as u16 {
                    let _ = SetTimer(hwnd, TIMER_DEBOUNCE, 20, None);
                    invalidate_query(hwnd);
                } else {
                    handle_menu_command(id);
                }
                LRESULT(0)
            }
            WM_MEASUREITEM => {
                let mi = &mut *(lparam.0 as *mut MEASUREITEMSTRUCT);
                if mi.CtlType == ODT_MENU {
                    let dpi = STATE.with(|s| s.borrow().as_ref().map(|st| st.dpi).unwrap_or(96));
                    mi.itemWidth = s(228, dpi) as u32;
                    mi.itemHeight = s(if mi.itemID == 0 { 12 } else { 34 }, dpi) as u32;
                    return LRESULT(1);
                }
                DefWindowProcW(hwnd, msg, wparam, lparam)
            }
            WM_DRAWITEM => {
                let di = &*(lparam.0 as *const DRAWITEMSTRUCT);
                if di.CtlType == ODT_MENU {
                    let dpi = STATE.with(|s| s.borrow().as_ref().map(|st| st.dpi).unwrap_or(96));
                    let font = STATE.with(|s| s.borrow().as_ref().map(|st| st.font_small));
                    let selected = (di.itemState.0 & ODS_SELECTED.0) != 0;
                    fill_rect(
                        di.hDC,
                        di.rcItem.left,
                        di.rcItem.top,
                        di.rcItem.right,
                        di.rcItem.bottom,
                        if selected { BG_ROW_SEL } else { BG_MAIN },
                    );
                    if di.itemData == 0 {
                        fill_rect(
                            di.hDC,
                            di.rcItem.left + s(12, dpi),
                            di.rcItem.top + di.rcItem.bottom.saturating_sub(di.rcItem.top) / 2,
                            di.rcItem.right - s(12, dpi),
                            di.rcItem.top
                                + di.rcItem.bottom.saturating_sub(di.rcItem.top) / 2
                                + s(1, dpi),
                            BORDER_SUBTLE,
                        );
                    } else {
                        let old = font.map(|f| SelectObject(di.hDC, f));
                        let _ = SetBkMode(di.hDC, TRANSPARENT);
                        let _ = SetTextColor(di.hDC, TEXT_PRIMARY);
                        let mut rect = di.rcItem;
                        rect.left += s(14, dpi);
                        let text_ptr = di.itemData as *const u16;
                        let mut text_len = 0usize;
                        while *text_ptr.add(text_len) != 0 {
                            text_len += 1;
                        }
                        let label = std::slice::from_raw_parts(text_ptr, text_len).to_vec();
                        if let Some(tab) = label.iter().position(|&unit| unit == b'\t' as u16) {
                            let mut command = label[..tab].to_vec();
                            let mut shortcut = label[tab + 1..].to_vec();
                            let mut shortcut_rect = rect;
                            shortcut_rect.left = shortcut_rect.right - s(56, dpi);
                            rect.right = shortcut_rect.left - s(8, dpi);
                            let _ = DrawTextW(
                                di.hDC,
                                &mut command,
                                &mut rect,
                                DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
                            );
                            let _ = DrawTextW(
                                di.hDC,
                                &mut shortcut,
                                &mut shortcut_rect,
                                DT_RIGHT | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
                            );
                        } else {
                            let mut label = label;
                            let _ = DrawTextW(
                                di.hDC,
                                &mut label,
                                &mut rect,
                                DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
                            );
                        }
                        if let Some(old) = old {
                            let _ = SelectObject(di.hDC, old);
                        }
                    }
                    return LRESULT(1);
                }
                DefWindowProcW(hwnd, msg, wparam, lparam)
            }
            WM_TIMER => {
                if wparam.0 == TIMER_PREVIEW {
                    let _ = KillTimer(hwnd, TIMER_PREVIEW);
                    send_preview();
                } else if wparam.0 == TIMER_DEBOUNCE {
                    let _ = KillTimer(hwnd, TIMER_DEBOUNCE);
                    run_search_now();
                } else if wparam.0 == TIMER_SEL {
                    // runs only while the highlight is moving
                    let done = STATE.with(|s| {
                        let mut b = s.borrow_mut();
                        let st = b.as_mut()?;
                        let target = st.selected.saturating_sub(st.scroll_offset) as f32;
                        st.sel_pos += (target - st.sel_pos) * 0.35;
                        let done = (target - st.sel_pos).abs() < 0.01;
                        if done {
                            st.sel_pos = target;
                        }
                        Some(done)
                    });
                    if done != Some(false) {
                        let _ = KillTimer(hwnd, TIMER_SEL);
                    }
                    let _ = InvalidateRect(hwnd, None, false);
                } else if wparam.0 == TIMER_HOVER_ANIMATION {
                    let finished = STATE.with(|s| {
                        let mut state = s.borrow_mut();
                        let st = state.as_mut()?;
                        let delta = (st.hover_goal - st.hover_mix) * 0.35; // ease-out
                        st.hover_mix += delta;
                        let done = (st.hover_goal - st.hover_mix).abs() < 0.01;
                        if done {
                            st.hover_mix = st.hover_goal;
                            if st.hover_goal == 0.0 {
                                st.hover_row = None;
                            }
                        }
                        Some(done)
                    });
                    if finished == Some(true) {
                        let _ = KillTimer(hwnd, TIMER_HOVER_ANIMATION);
                    }
                    let _ = InvalidateRect(hwnd, None, false);
                }
                LRESULT(0)
            }
            WM_APP_INDEX_PROGRESS => {
                let msg = Box::from_raw(lparam.0 as *mut IndexProgressMsg);
                STATE.with(|s| {
                    if let Some(st) = s.borrow_mut().as_mut() {
                        st.is_indexing = true;
                        st.status_text = format!("Indexing {} ({} files)...", msg.stage, msg.total);
                    }
                });
                run_search_now();
                LRESULT(0)
            }
            WM_APP_PREVIEW => {
                let msg = Box::from_raw(lparam.0 as *mut (u64, Arc<crate::preview::Preview>));
                STATE.with(|s| {
                    if let Some(st) = s.borrow_mut().as_mut() {
                        if msg.0 == st.preview_gen {
                            st.preview = Some(Arc::clone(&msg.1));
                        }
                    }
                });
                let _ = InvalidateRect(hwnd, None, false);
                LRESULT(0)
            }
            WM_APP_INDEX_DONE => {
                let res = Box::from_raw(lparam.0 as *mut Result<usize, String>);
                STATE.with(|s| {
                    if let Some(st) = s.borrow_mut().as_mut() {
                        st.is_indexing = false;
                        match *res {
                            Ok(total) => st.status_text = format!("{} indexed", thousands(total as usize)),
                            Err(err) => st.status_text = format!("Index error: {err}"),
                        }
                    }
                });
                run_search_now();
                LRESULT(0)
            }
            WM_CTLCOLOREDIT | WM_CTLCOLORSTATIC => {
                let hdc = HDC(wparam.0 as *mut _);
                let _ = SetTextColor(hdc, EDIT_TEXT);
                // GDI writes alpha 0 on the glass surface (DWM then adds the color to the
                // backdrop, washing any opaque brush out to pink/white). So the edit draws only
                // transparent glyphs over the dark field the parent paints into the DIB.
                let _ = SetBkMode(hdc, TRANSPARENT);
                let _ = SetBkColor(hdc, EDIT_FIELD);
                LRESULT(GetStockObject(NULL_BRUSH).0 as isize)
            }
            WM_SETFOCUS => {
                // The search EDIT is invisible and click-through, so always hand focus to it.
                let q = STATE.with(|s| s.borrow().as_ref().map(|st| st.query_hwnd));
                if let Some(q) = q {
                    let _ = SetFocus(q);
                }
                LRESULT(0)
            }
            WM_ERASEBKGND => LRESULT(1),
            WM_NCHITTEST => {
                let mut pt = POINT {
                    x: (lparam.0 & 0xFFFF) as i16 as i32,
                    y: ((lparam.0 >> 16) & 0xFFFF) as i16 as i32,
                };
                let _ = windows::Win32::Graphics::Gdi::ScreenToClient(hwnd, &mut pt);
                let dpi = STATE.with(|s| s.borrow().as_ref().map(|st| st.dpi).unwrap_or(96));
                let lx = uns(pt.x, dpi);
                let ly = uns(pt.y, dpi);
                if (ly >= 0 && ly < TOP_H && lx >= 644 && lx < 648)
                    || (ly >= TABS_Y && ly < TABS_Y + TABS_H && lx > 200)
                {
                    return LRESULT(HTCAPTION as isize);
                }
                LRESULT(HTCLIENT as isize)
            }
            WM_MOUSEMOVE => {
                let dpi = STATE.with(|s| s.borrow().as_ref().map(|st| st.dpi).unwrap_or(96));
                let lx = uns((lparam.0 & 0xFFFF) as i16 as i32, dpi);
                let ly = uns(((lparam.0 >> 16) & 0xFFFF) as i16 as i32, dpi);
                update_hover(lx, ly);
                LRESULT(0)
            }
            WM_LBUTTONDOWN => {
                let dpi = STATE.with(|s| s.borrow().as_ref().map(|st| st.dpi).unwrap_or(96));
                let lx = uns((lparam.0 & 0xFFFF) as i16 as i32, dpi);
                let ly = uns(((lparam.0 >> 16) & 0xFFFF) as i16 as i32, dpi);
                handle_click(lx, ly);
                LRESULT(0)
            }
            WM_LBUTTONDBLCLK => {
                let dpi = STATE.with(|s| s.borrow().as_ref().map(|st| st.dpi).unwrap_or(96));
                let ly = uns(((lparam.0 >> 16) & 0xFFFF) as i16 as i32, dpi);
                if ly >= LIST_TOP && ly < BOT_Y {
                    open_selected();
                }
                LRESULT(0)
            }
            WM_RBUTTONUP => {
                let dpi = STATE.with(|s| s.borrow().as_ref().map(|st| st.dpi).unwrap_or(96));
                let lx = uns((lparam.0 & 0xFFFF) as i16 as i32, dpi);
                let ly = uns(((lparam.0 >> 16) & 0xFFFF) as i16 as i32, dpi);
                let selected = STATE.with(|s| {
                    let mut borrow = s.borrow_mut();
                    let st = borrow.as_mut()?;
                    if lx < 14
                        || lx >= if preview_open(st) { 450 } else { LOGICAL_W - 14 }
                        || ly < LIST_TOP
                        || ly >= BOT_Y
                    {
                        return None;
                    }
                    let idx = st.scroll_offset + ((ly - LIST_TOP) / ROW_H) as usize;
                    if idx >= st.results.len() {
                        return None;
                    }
                    st.selected = idx;
                    let _ = SetTimer(st.hwnd, TIMER_SEL, 16, None);
                    Some(st.hwnd)
                });
                if selected.is_some() {
                    open_popup(PopupKind::Actions, Some((lx, ly)));
                    let _ = InvalidateRect(hwnd, None, false);
                }
                LRESULT(0)
            }
            WM_MOUSEWHEEL => {
                let delta = ((wparam.0 >> 16) & 0xFFFF) as i16 as i32;
                let acc = WHEEL.get() + delta;
                let rows = acc / 120;
                WHEEL.set(acc - rows * 120);
                if rows != 0 {
                    scroll_list(-rows as isize);
                }
                LRESULT(0)
            }
            WM_PAINT => {
                paint_window(hwnd);
                LRESULT(0)
            }
            WM_DESTROY => {
                PostQuitMessage(0);
                LRESULT(0)
            }
            _ => DefWindowProcW(hwnd, msg, wparam, lparam),
        }
    }

    unsafe fn update_dpi_fonts(new_dpi: u32) {
        // Messages to the subclassed EDIT re-enter STATE, so send them after the borrow ends.
        let edit = STATE.with(|s_cell| {
            let mut b = s_cell.borrow_mut();
            let st = b.as_mut()?;
            st.dpi = new_dpi;
            for f in [
                st.font_query,
                st.font_title,
                st.font_sub,
                st.font_small,
                st.font_badge,
                st.font_mono,
            ] {
                let _ = DeleteObject(f);
            }
            st.font_query = make_font(-20, FW_NORMAL.0 as i32, new_dpi);
            st.font_title = make_font(-15, FW_SEMIBOLD.0 as i32, new_dpi);
            st.font_sub = make_font(-12, FW_NORMAL.0 as i32, new_dpi);
            st.font_small = make_font(-12, FW_MEDIUM.0 as i32, new_dpi);
            st.font_badge = make_font(-10, FW_BOLD.0 as i32, new_dpi);
            st.font_mono = make_mono(new_dpi);
            Some((st.query_hwnd, st.font_query))
        });
        if let Some((q, font)) = edit {
            SendMessageW(q, WM_SETFONT, WPARAM(font.0 as usize), LPARAM(1));
            let _ = SetWindowPos(q, None, s(56, new_dpi), s(16, new_dpi), s(498, new_dpi), s(28, new_dpi), SWP_NOZORDER);
        }
    }

    unsafe fn run_search_now() {
        let (query, tab, engine, hwnd) = STATE.with(|s| {
            let st = s.borrow();
            let st = st.as_ref().unwrap();
            let mut buf = [0u16; 512];
            let len = GetWindowTextW(st.query_hwnd, &mut buf) as usize;
            let q = String::from_utf16_lossy(&buf[..len]);
            (q, st.active_tab, Arc::clone(&st.engine), st.hwnd)
        });

        let out = engine.search(&query, tab, 40);
        STATE.with(|s| {
            if let Some(st) = s.borrow_mut().as_mut() {
                st.results = out.items;
                st.selected = 0;
                st.scroll_offset = 0;
                st.sel_pos = 0.0;
                if !st.is_indexing {
                    let ms = out.elapsed.as_secs_f64() * 1000.0;
                    st.status_text = format!("{} indexed \u{00B7} {:.0} ms", thousands(out.total_indexed), ms);
                }
            }
        });
        schedule_preview();
        let _ = InvalidateRect(hwnd, None, false);
    }

    unsafe fn toggle_preview() {
        let hwnd = STATE.with(|s| {
            let mut b = s.borrow_mut();
            let st = b.as_mut()?;
            st.preview_pref = Some(!preview_open(st));
            Some(st.hwnd)
        });
        if let Some(hwnd) = hwnd {
            schedule_preview();
            let _ = InvalidateRect(hwnd, None, false);
        }
    }

    unsafe fn move_selection(delta: isize) {
        let hwnd = STATE.with(|s| {
            let mut borrow = s.borrow_mut();
            let st = borrow.as_mut()?;
            if st.results.is_empty() {
                return None;
            }
            let max_idx = st.results.len() - 1;
            let next = (st.selected as isize + delta).clamp(0, max_idx as isize) as usize;
            st.selected = next;
            let _ = SetTimer(st.hwnd, TIMER_SEL, 16, None);
            let visible_rows = ((BOT_Y - LIST_TOP) / ROW_H) as usize;
            if next < st.scroll_offset {
                st.scroll_offset = next;
            } else if next >= st.scroll_offset + visible_rows {
                st.scroll_offset = next + 1 - visible_rows;
            }
            Some(st.hwnd)
        });
        if let Some(hwnd) = hwnd {
            schedule_preview();
            let _ = InvalidateRect(hwnd, None, false);
        }
    }

    unsafe fn scroll_list(delta: isize) {
        let hwnd = STATE.with(|s| {
            let mut borrow = s.borrow_mut();
            let st = borrow.as_mut()?;
            let visible_rows = ((BOT_Y - LIST_TOP) / ROW_H) as usize;
            let max_scroll = st.results.len().saturating_sub(visible_rows);
            st.scroll_offset =
                (st.scroll_offset as isize + delta).clamp(0, max_scroll as isize) as usize;
            let _ = SetTimer(st.hwnd, TIMER_SEL, 16, None);
            Some(st.hwnd)
        });
        if let Some(hwnd) = hwnd {
            let _ = InvalidateRect(hwnd, None, false);
        }
    }

    unsafe fn update_hover(lx: i32, ly: i32) {
        let changed = STATE.with(|s| {
            let mut borrow = s.borrow_mut();
            let st = borrow.as_mut()?;
            let list_right = if preview_open(st) { 450 } else { LOGICAL_W - 14 };
            let new_hover = if lx >= 14 && lx < list_right && ly >= LIST_TOP && ly < BOT_Y {
                let idx = st.scroll_offset + ((ly - LIST_TOP) / ROW_H) as usize;
                (idx < st.results.len()).then_some(idx)
            } else {
                None
            };
            let new_btn = if ly >= 14 && ly <= 44 {
                if lx >= 650 && lx <= 678 {
                    Some(3u8)
                } else if lx >= 682 && lx <= 710 {
                    Some(1u8)
                } else if lx >= 714 && lx <= 742 {
                    Some(2u8)
                } else {
                    None
                }
            } else {
                None
            };
            let hover_target_changed = if let Some(row) = new_hover {
                if st.hover_row != Some(row) || st.hover_goal != 1.0 {
                    st.hover_row = Some(row);
                    st.hover_mix = 0.0;
                    st.hover_goal = 1.0;
                    true
                } else {
                    false
                }
            } else if st.hover_goal != 0.0 {
                st.hover_goal = 0.0;
                true
            } else {
                false
            };
            if hover_target_changed || new_btn != st.hover_btn {
                st.hover_btn = new_btn;
                Some((st.hwnd, hover_target_changed))
            } else {
                None
            }
        });
        if let Some((hwnd, animate_hover)) = changed {
            if animate_hover {
                let _ = SetTimer(hwnd, TIMER_HOVER_ANIMATION, 16, None);
            }
            let _ = InvalidateRect(hwnd, None, false);
        }
    }

    unsafe fn handle_click(lx: i32, ly: i32) {
        // Top-right settings, Minimize & Close buttons
        if ly >= 14 && ly <= 44 {
            if lx >= 650 && lx <= 678 {
                let dpi = STATE.with(|s| s.borrow().as_ref().map(|st| st.dpi).unwrap_or(96));
                show_settings_menu(s(650, dpi), s(44, dpi));
                return;
            }
            if lx >= 682 && lx <= 710 {
                let hwnd = STATE.with(|s| s.borrow().as_ref().map(|st| st.hwnd));
                if let Some(h) = hwnd {
                    let _ = ShowWindow(h, SW_MINIMIZE);
                }
                return;
            }
            if lx >= 714 && lx <= 742 {
                PostQuitMessage(0);
                return;
            }
        }

        // Filter dropdown chip
        if ly >= 14 && ly <= 44 && lx >= 560 && lx <= 640 {
            open_popup(PopupKind::Filter, Some((490, 46)));
            return;
        }

        // Result rows
        let list_right = STATE.with(|s| {
            if s.borrow()
                .as_ref()
                .map(|st| preview_open(st))
                .unwrap_or(false)
            {
                450
            } else {
                LOGICAL_W - 14
            }
        });
        if lx >= 14 && lx < list_right && ly >= LIST_TOP && ly < BOT_Y {
            let hit = STATE.with(|s| {
                let mut borrow = s.borrow_mut();
                let st = borrow.as_mut()?;
                let idx = st.scroll_offset + ((ly - LIST_TOP) / ROW_H) as usize;
                if idx < st.results.len() {
                    st.selected = idx;
                    let _ = SetTimer(st.hwnd, TIMER_SEL, 16, None);
                    return Some((st.hwnd, st.query_hwnd));
                }
                None
            });
            if let Some((hwnd, q)) = hit {
                let _ = SetFocus(q); // outside the borrow: SetFocus re-enters the wndproc
                schedule_preview();
                let _ = InvalidateRect(hwnd, None, false);
                if lx >= list_right - 44 {
                    // the row's "..." button
                    open_popup(PopupKind::Actions, Some((list_right - 14 - 280, ly + 14)));
                }
            }
            return;
        }

        // Footer: Open / Actions
        if ly >= BOT_Y {
            if lx >= 640 {
                open_popup(PopupKind::Actions, None);
            } else if lx >= 560 {
                open_selected();
            }
        }

    }

    unsafe fn show_settings_menu(x: i32, y: i32) {
        let Some(hwnd) = STATE.with(|s| s.borrow().as_ref().map(|st| st.hwnd)) else {
            return;
        };
        let menu = CreatePopupMenu().unwrap();
        append_dark_menu_item(menu, CMD_INDEX_FOLDER, w!("Index Folder..."));
        append_dark_separator(menu);
        append_dark_menu_item(menu, CMD_REINDEX_PC, w!("Re-index Computer"));
        append_dark_separator(menu);
        append_dark_menu_item(menu, CMD_EXIT, w!("Exit FindX"));
        let mut pt = POINT { x, y };
        let _ = windows::Win32::Graphics::Gdi::ClientToScreen(hwnd, &mut pt);
        let _ = TrackPopupMenu(
            menu,
            TPM_LEFTALIGN | TPM_TOPALIGN | TPM_VERPOSANIMATION,
            pt.x,
            pt.y,
            0,
            hwnd,
            None,
        );
        let _ = DestroyMenu(menu);
    }

    unsafe fn append_dark_menu_item(menu: HMENU, id: usize, label: PCWSTR) {
        let _ = AppendMenuW(menu, MF_OWNERDRAW, id, label);
    }

    unsafe fn append_dark_separator(menu: HMENU) {
        let _ = AppendMenuW(menu, MF_OWNERDRAW, 0, PCWSTR::null());
    }

    #[derive(Clone, Copy, PartialEq)]
    enum PopupKind {
        Actions,
        Filter,
    }

    struct Popup {
        hwnd: HWND,
        kind: PopupKind,
        items: Vec<(&'static str, &'static str, usize)>, // (label, hint, command)
        filter: String,
        sel: usize,
        active: usize, // Filter: index of the current tab
        alpha: u32,
        w: i32,
        h: i32,
    }

    const POP_ROW: i32 = 32;
    const POP_FIELD: i32 = 46;

    fn pop_y0(k: PopupKind) -> i32 {
        if k == PopupKind::Actions { POP_FIELD } else { 6 }
    }

    fn popup_visible(p: &Popup) -> Vec<(&'static str, &'static str, usize)> {
        let f = p.filter.to_lowercase();
        p.items.iter().copied().filter(|i| i.0.to_lowercase().contains(&f)).collect()
    }

    unsafe fn dot(gp: *mut GpGraphics, x: i32, y: i32, d: i32, color: COLORREF) {
        let mut brush: *mut windows::Win32::Graphics::GdiPlus::GpSolidFill = std::ptr::null_mut();
        let _ = GdipCreateSolidFill(to_argb(color), &mut brush);
        let _ = GdipFillEllipseI(gp, brush as *mut GpBrush, x, y, d, d);
        let _ = GdipDeleteBrush(brush as *mut GpBrush);
    }

    /// One reusable glass popup (Actions panel, filter dropdown). `at` = top-left in main-window
    /// logical px; None = bottom-right above the footer. Never takes focus: keys are routed in
    /// from the main edit (see popup_key), so typing/IME stay in one place.
    unsafe fn open_popup(kind: PopupKind, at: Option<(i32, i32)>) {
        close_popup();
        let Some((main, dpi, active_tab)) = STATE.with(|s| s.borrow().as_ref().map(|st| (st.hwnd, st.dpi, st.active_tab))) else {
            return;
        };
        let items: Vec<(&'static str, &'static str, usize)> = match kind {
            PopupKind::Actions => vec![
                ("Open", "\u{21B5}", CMD_OPEN),
                ("Reveal in Explorer", "", CMD_REVEAL),
                ("Open With\u{2026}", "", CMD_OPEN_WITH),
                ("Run as Administrator", "", CMD_RUN_ADMIN),
                ("Copy Path", "", CMD_COPY_PATH),
                ("Copy Name", "", CMD_COPY_NAME),
                ("Toggle Preview", "Ctrl P", CMD_PREVIEW),
                ("Index Folder\u{2026}", "", CMD_INDEX_FOLDER),
                ("Reindex", "", CMD_REINDEX_PC),
                ("Exit FindX", "", CMD_EXIT),
            ],
            PopupKind::Filter => TABS.iter().enumerate().map(|(i, t)| (t.label, "", CMD_FILTER + i)).collect(),
        };
        let active = TABS.iter().position(|t| t.tab == Some(active_tab)).unwrap_or(0);
        let (w, h) = (if kind == PopupKind::Actions { 280 } else { 150 }, pop_y0(kind) + items.len() as i32 * POP_ROW + 6);
        let (lx, ly) = at.unwrap_or((LOGICAL_W - w - 12, BOT_Y - h - 6));
        let (lx, ly) = (lx.min(LOGICAL_W - w - 8).max(8), ly.min(LOGICAL_H - h - 8).max(8));
        let mut rc = RECT::default();
        let _ = GetWindowRect(main, &mut rc);
        let inst: windows::Win32::Foundation::HINSTANCE = GetModuleHandleW(None).unwrap_or_default().into();
        let Ok(hwnd) = CreateWindowExW(
            WS_EX_LAYERED | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
            w!("FindXPopup"),
            w!(""),
            WS_POPUP,
            rc.left + s(lx, dpi),
            rc.top + s(ly, dpi),
            s(w, dpi),
            s(h, dpi),
            main,
            None,
            inst,
            None,
        ) else {
            return;
        };
        let corners = 2i32;
        let backdrop = DWMSBT_TRANSIENTWINDOW.0;
        let _ = DwmSetWindowAttribute(hwnd, DWMWA_WINDOW_CORNER_PREFERENCE, &corners as *const _ as _, 4);
        let _ = DwmSetWindowAttribute(hwnd, DWMWA_SYSTEMBACKDROP_TYPE, &backdrop as *const _ as _, 4);
        let _ = DwmExtendFrameIntoClientArea(hwnd, &MARGINS { cxLeftWidth: -1, cxRightWidth: -1, cyTopHeight: -1, cyBottomHeight: -1 });
        let _ = SetLayeredWindowAttributes(hwnd, COLORREF(0), 0, LWA_ALPHA);
        POPUP.with(|c| {
            *c.borrow_mut() = Some(Popup {
                hwnd,
                kind,
                items,
                filter: String::new(),
                sel: if kind == PopupKind::Filter { active } else { 0 },
                active,
                alpha: 0,
                w,
                h,
            })
        });
        let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        let _ = SetTimer(hwnd, 1, 15, None); // ~120 ms fade-in; timer dies when done
        let _ = SetCapture(hwnd);
    }

    unsafe fn close_popup() {
        if let Some(p) = POPUP.with(|c| c.borrow_mut().take()) {
            let _ = ReleaseCapture();
            let _ = DestroyWindow(p.hwnd);
        }
    }

    unsafe fn popup_activate(idx: Option<usize>) {
        let cmd = POPUP.with(|c| {
            let b = c.borrow();
            let p = b.as_ref()?;
            popup_visible(p).get(idx.unwrap_or(p.sel)).map(|x| x.2)
        });
        let Some(cmd) = cmd else { return };
        close_popup();
        if cmd >= CMD_FILTER {
            if let Some(t) = TABS[cmd - CMD_FILTER].tab {
                STATE.with(|s| {
                    if let Some(st) = s.borrow_mut().as_mut() {
                        st.active_tab = t;
                    }
                });
                run_search_now();
            }
        } else {
            handle_menu_command(cmd);
        }
    }

    /// Routes main-edit keys into the open popup. Returns true if swallowed.
    unsafe fn popup_key(msg: u32, wparam: WPARAM) -> bool {
        if POPUP.with(|c| c.borrow().is_none()) {
            return false;
        }
        let mut repaint = None;
        match msg {
            WM_KEYDOWN => {
                let vk = wparam.0 as u16;
                let ctrl = (GetKeyState(VK_CONTROL.0 as i32) as u16 & 0x8000) != 0;
                if vk == VK_ESCAPE.0 || (ctrl && vk == 0x4B) {
                    close_popup();
                } else if vk == VK_RETURN.0 {
                    popup_activate(None);
                } else {
                    repaint = POPUP.with(|c| {
                        let mut b = c.borrow_mut();
                        let p = b.as_mut()?;
                        let n = popup_visible(p).len();
                        if vk == VK_DOWN.0 && n > 0 {
                            p.sel = (p.sel + 1) % n;
                        } else if vk == VK_UP.0 && n > 0 {
                            p.sel = (p.sel + n - 1) % n;
                        } else if vk == VK_BACK.0 && p.kind == PopupKind::Actions {
                            p.filter.pop();
                            p.sel = 0;
                        }
                        Some(p.hwnd)
                    });
                }
            }
            WM_CHAR => {
                let ch = char::from_u32(wparam.0 as u32).unwrap_or('\0');
                repaint = POPUP.with(|c| {
                    let mut b = c.borrow_mut();
                    let p = b.as_mut()?;
                    if p.kind == PopupKind::Actions && !ch.is_control() {
                        p.filter.push(ch);
                        p.sel = 0;
                    }
                    Some(p.hwnd)
                });
            }
            _ => {}
        }
        if let Some(h) = repaint {
            let _ = InvalidateRect(h, None, false);
        }
        true
    }

    unsafe extern "system" fn popup_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
        match msg {
            WM_PAINT => {
                paint_popup(hwnd);
                LRESULT(0)
            }
            WM_ERASEBKGND => LRESULT(1),
            WM_MOUSEACTIVATE => LRESULT(3), // MA_NOACTIVATE
            WM_TIMER => {
                let a = POPUP.with(|c| {
                    c.borrow_mut().as_mut().map(|p| {
                        p.alpha = (p.alpha + 32).min(255);
                        p.alpha
                    })
                });
                match a {
                    Some(a) => {
                        let _ = SetLayeredWindowAttributes(hwnd, COLORREF(0), a as u8, LWA_ALPHA);
                        if a >= 255 {
                            let _ = KillTimer(hwnd, 1);
                        }
                    }
                    None => {
                        let _ = KillTimer(hwnd, 1);
                    }
                }
                LRESULT(0)
            }
            WM_MOUSEMOVE | WM_LBUTTONDOWN => {
                let dpi = STATE.with(|s| s.borrow().as_ref().map(|st| st.dpi).unwrap_or(96));
                let lx = uns((lparam.0 & 0xFFFF) as i16 as i32, dpi);
                let ly = uns(((lparam.0 >> 16) & 0xFFFF) as i16 as i32, dpi);
                let hit = POPUP.with(|c| {
                    let b = c.borrow();
                    let p = b.as_ref()?;
                    let inside = lx >= 0 && ly >= 0 && lx < p.w && ly < p.h;
                    let y0 = pop_y0(p.kind);
                    let n = popup_visible(p).len() as i32;
                    let row = (inside && ly >= y0 && ly < y0 + n * POP_ROW).then(|| ((ly - y0) / POP_ROW) as usize);
                    Some((inside, row))
                });
                let Some((inside, row)) = hit else { return LRESULT(0) };
                if msg == WM_LBUTTONDOWN {
                    if !inside {
                        close_popup();
                    } else if let Some(r) = row {
                        popup_activate(Some(r));
                    }
                } else if let Some(r) = row {
                    let changed = POPUP.with(|c| {
                        let mut b = c.borrow_mut();
                        let p = b.as_mut()?;
                        (p.sel != r).then(|| {
                            p.sel = r;
                        })
                    });
                    if changed.is_some() {
                        let _ = InvalidateRect(hwnd, None, false);
                    }
                }
                LRESULT(0)
            }
            WM_CAPTURECHANGED => {
                close_popup();
                LRESULT(0)
            }
            _ => DefWindowProcW(hwnd, msg, wparam, lparam),
        }
    }

    /// GDI+ canvas over a 32-bit ARGB DIB for one WM_PAINT (same technique as paint_window).
    unsafe fn with_dib(hwnd: HWND, w_l: i32, h_l: i32, f: impl FnOnce(HDC, *mut GpGraphics, u32)) {
        let mut ps = PAINTSTRUCT::default();
        let hdc_screen = BeginPaint(hwnd, &mut ps);
        let dpi = STATE.with(|s| s.borrow().as_ref().map(|st| st.dpi).unwrap_or(96));
        let (win_w, win_h) = (s(w_l, dpi), s(h_l, dpi));
        let hdc = CreateCompatibleDC(hdc_screen);
        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: win_w,
                biHeight: -win_h,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..zeroed()
            },
            ..zeroed()
        };
        let mut bits: *mut std::ffi::c_void = std::ptr::null_mut();
        let bmp = CreateDIBSection(hdc_screen, &bmi, DIB_RGB_COLORS, &mut bits, None, 0).unwrap_or_default();
        let old_bmp = SelectObject(hdc, bmp);
        let mut gp_bmp: *mut GpBitmap = std::ptr::null_mut();
        let _ = GdipCreateBitmapFromScan0(win_w, win_h, win_w * 4, 0x000E200B, Some(bits as *const u8), &mut gp_bmp);
        let mut gp: *mut GpGraphics = std::ptr::null_mut();
        let _ = GdipGetImageGraphicsContext(gp_bmp as *mut GpImage, &mut gp);
        let _ = GdipSetSmoothingMode(gp, SmoothingModeAntiAlias);
        let _ = GdipSetTextRenderingHint(gp, TextRenderingHintAntiAliasGridFit);
        CUR_GP.set(gp);
        f(hdc, gp, dpi);
        CUR_GP.set(std::ptr::null_mut());
        let _ = GdipDeleteGraphics(gp);
        let _ = GdipDisposeImage(gp_bmp as *mut GpImage);
        let _ = BitBlt(hdc_screen, 0, 0, win_w, win_h, hdc, 0, 0, SRCCOPY);
        SelectObject(hdc, old_bmp);
        let _ = DeleteObject(bmp);
        let _ = DeleteDC(hdc);
        let _ = EndPaint(hwnd, &ps);
    }

    unsafe fn paint_popup(hwnd: HWND) {
        let Some((pw, ph)) = POPUP.with(|c| c.borrow().as_ref().map(|p| (p.w, p.h))) else {
            let mut ps = PAINTSTRUCT::default();
            BeginPaint(hwnd, &mut ps);
            let _ = EndPaint(hwnd, &ps);
            return;
        };
        with_dib(hwnd, pw, ph, |hdc, gp, dpi| {
            fill_rect(hdc, 0, 0, s(pw, dpi), s(ph, dpi), BG_MAIN);
            fill_rect(hdc, 0, 0, s(pw, dpi), 1, EDGE_LIGHT);
            if GLASS.get() {
                let mut pen: *mut GpPen = std::ptr::null_mut();
                let _ = GdipCreatePen1(argb(0x30, 255, 255, 255), 1.0, UnitPixel, &mut pen);
                let _ = GdipDrawRectangleI(gp, pen, 0, 0, s(pw, dpi) - 1, s(ph, dpi) - 1);
                let _ = GdipDeletePen(pen);
            }
            STATE.with(|sc| {
                POPUP.with(|pc| {
                    let (b1, b2) = (sc.borrow(), pc.borrow());
                    let (Some(st), Some(p)) = (b1.as_ref(), b2.as_ref()) else { return };
                    let y0 = pop_y0(p.kind);
                    if p.kind == PopupKind::Actions {
                        let (t, c) = if p.filter.is_empty() { ("Search for actions\u{2026}", TEXT_DIM) } else { (p.filter.as_str(), TEXT_PRIMARY) };
                        draw_text_rect(hdc, t, s(16, dpi), 0, s(pw - 16, dpi), s(POP_FIELD, dpi), st.font_title, c, dt_left_flags());
                        fill_rect(hdc, 0, s(POP_FIELD - 1, dpi), s(pw, dpi), s(POP_FIELD - 1, dpi) + 1, BORDER_SUBTLE);
                    }
                    let vis = popup_visible(p);
                    if vis.is_empty() {
                        draw_text_rect(hdc, "No matching actions", s(16, dpi), s(y0, dpi), s(pw - 16, dpi), s(y0 + POP_ROW, dpi), st.font_small, TEXT_DIM, dt_left_flags());
                    }
                    for (i, (label, hint, cmd)) in vis.iter().enumerate() {
                        let ry = y0 + i as i32 * POP_ROW;
                        if i == p.sel {
                            gp_round_rect(gp, s(6, dpi), s(ry + 1, dpi), s(pw - 12, dpi), s(POP_ROW - 2, dpi), s(8, dpi), BG_ROW_SEL, BORDER_SEL);
                        }
                        draw_text_rect(hdc, label, s(16, dpi), s(ry, dpi), s(pw - 70, dpi), s(ry + POP_ROW, dpi), st.font_small, TEXT_PRIMARY, dt_left_flags());
                        if !hint.is_empty() {
                            draw_text_rect(hdc, hint, s(pw - 70, dpi), s(ry, dpi), s(pw - 16, dpi), s(ry + POP_ROW, dpi), st.font_small, TEXT_DIM, dt_right_flags());
                        }
                        if p.kind == PopupKind::Filter && *cmd - CMD_FILTER == p.active {
                            dot(gp, s(pw - 24, dpi), s(ry + POP_ROW / 2 - 3, dpi), s(6, dpi), CARET);
                        }
                    }
                });
            });
        });
    }

    unsafe fn handle_menu_command(id: usize) {
        match id {
            CMD_OPEN => open_selected(),
            CMD_REVEAL => reveal_selected(),
            CMD_COPY_PATH => copy_selected_path(),
            CMD_INDEX_FOLDER => pick_and_index_folder(),
            CMD_REINDEX_PC => {
                let (engine, hwnd) = STATE.with(|s| {
                    let mut b = s.borrow_mut();
                    let st = b.as_mut().unwrap();
                    st.is_indexing = true;
                    st.status_text = "Re-indexing computer...".into();
                    (Arc::clone(&st.engine), st.hwnd)
                });
                let _ = InvalidateRect(hwnd, None, false);
                spawn_whole_pc_index(engine, hwnd.0 as isize);
            }
            CMD_COPY_NAME => {
                if let Some(item) = selected_item() {
                    copy_text(&item.name);
                }
            }
            CMD_OPEN_WITH => open_with(),
            CMD_RUN_ADMIN => shell_verb(w!("runas")),
            CMD_PREVIEW => toggle_preview(),
            CMD_EXIT => PostQuitMessage(0),
            _ => {}
        }
    }

    fn selected_item() -> Option<FileResultItem> {
        STATE.with(|s| {
            let borrow = s.borrow();
            let st = borrow.as_ref()?;
            st.results.get(st.selected).cloned()
        })
    }

    unsafe fn open_selected() {
        let Some(item) = selected_item() else { return };
        STATE.with(|s| {
            if let Some(st) = s.borrow().as_ref() {
                st.engine.record_open(item.entry_id);
            }
        });
        let wpath = wide(&item.full_path);
        ShellExecuteW(
            None,
            w!("open"),
            PCWSTR(wpath.as_ptr()),
            PCWSTR::null(),
            PCWSTR::null(),
            SW_SHOWNORMAL,
        );
    }

    unsafe fn reveal_selected() {
        let Some(item) = selected_item() else { return };
        if item.is_web {
            return;
        }
        let args = wide(&format!("/select,\"{}\"", item.full_path));
        ShellExecuteW(
            None,
            w!("open"),
            w!("explorer.exe"),
            PCWSTR(args.as_ptr()),
            PCWSTR::null(),
            SW_SHOWNORMAL,
        );
    }

    unsafe fn open_with() {
        let Some(item) = selected_item() else { return };
        if item.is_web || item.is_dir {
            return;
        }
        let args = wide(&format!("shell32.dll,OpenAs_RunDLL {}", item.full_path));
        ShellExecuteW(None, w!("open"), w!("rundll32.exe"), PCWSTR(args.as_ptr()), PCWSTR::null(), SW_SHOWNORMAL);
    }

    unsafe fn shell_verb(verb: PCWSTR) {
        let Some(item) = selected_item() else { return };
        if item.is_web {
            return;
        }
        let wpath = wide(&item.full_path);
        ShellExecuteW(None, verb, PCWSTR(wpath.as_ptr()), PCWSTR::null(), PCWSTR::null(), SW_SHOWNORMAL);
    }

    unsafe fn copy_selected_path() {
        if let Some(item) = selected_item() {
            copy_text(&item.full_path);
        }
    }

    unsafe fn copy_text(text: &str) {
        let wpath = wide(text);
        let bytes = wpath.len() * 2;
        if OpenClipboard(None).is_ok() {
            let _ = EmptyClipboard();
            if let Ok(hmem) = GlobalAlloc(GMEM_MOVEABLE, bytes) {
                let ptr = GlobalLock(hmem) as *mut u16;
                if !ptr.is_null() {
                    std::ptr::copy_nonoverlapping(wpath.as_ptr(), ptr, wpath.len());
                    let _ = GlobalUnlock(hmem);
                    let _ = SetClipboardData(13, windows::Win32::Foundation::HANDLE(hmem.0));
                }
            }
            let _ = CloseClipboard();
        }
    }

    unsafe fn pick_and_index_folder() {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let folder: Option<PathBuf> = (|| {
            let dialog: IFileOpenDialog =
                CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER).ok()?;
            let opts = dialog.GetOptions().ok()?;
            dialog.SetOptions(opts | FOS_PICKFOLDERS).ok()?;
            dialog.Show(None).ok()?;
            let item: IShellItem = dialog.GetResult().ok()?;
            let pwstr: PWSTR = item.GetDisplayName(SIGDN_FILESYSPATH).ok()?;
            let path = pwstr.to_string().ok();
            CoTaskMemFree(Some(pwstr.0 as *const _));
            path.map(PathBuf::from)
        })();
        CoUninitialize();

        if let Some(dir) = folder {
            let (engine, hwnd) = STATE.with(|s| {
                let mut b = s.borrow_mut();
                let st = b.as_mut().unwrap();
                st.is_indexing = true;
                st.status_text = format!("Indexing {}...", dir.display());
                (Arc::clone(&st.engine), st.hwnd)
            });
            let _ = InvalidateRect(hwnd, None, false);
            spawn_folder_index(engine, dir, hwnd.0 as isize);
        }
    }

    unsafe fn paint_window(hwnd: HWND) {
        let mut ps = PAINTSTRUCT::default();
        let hdc_screen = BeginPaint(hwnd, &mut ps);
        let dpi = STATE.with(|s| s.borrow().as_ref().map(|st| st.dpi).unwrap_or(96));
        let win_w = s(LOGICAL_W, dpi);
        let win_h = s(LOGICAL_H, dpi);

        // 32-bit top-down ARGB DIB; GDI+ draws straight into its bits (premultiplied) so
        // every pixel carries alpha for DWM. The HDC is only used to resolve HFONTs.
        let hdc = CreateCompatibleDC(hdc_screen);
        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: win_w,
                biHeight: -win_h,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..zeroed()
            },
            ..zeroed()
        };
        let mut bits: *mut std::ffi::c_void = std::ptr::null_mut();
        let bmp = CreateDIBSection(hdc_screen, &bmi, DIB_RGB_COLORS, &mut bits, None, 0)
            .unwrap_or_default();
        let old_bmp = SelectObject(hdc, bmp);

        let mut gp_bmp: *mut GpBitmap = std::ptr::null_mut();
        let _ = GdipCreateBitmapFromScan0(
            win_w,
            win_h,
            win_w * 4,
            0x000E200B, // PixelFormat32bppPARGB
            Some(bits as *const u8),
            &mut gp_bmp,
        );
        let mut gp: *mut GpGraphics = std::ptr::null_mut();
        let _ = GdipGetImageGraphicsContext(gp_bmp as *mut GpImage, &mut gp);
        let _ = GdipSetSmoothingMode(gp, SmoothingModeAntiAlias);
        let _ = GdipSetTextRenderingHint(gp, TextRenderingHintAntiAliasGridFit);
        CUR_GP.set(gp);

        // Panel background (alpha-tinted on glass, opaque otherwise).
        fill_rect(hdc, 0, 0, win_w, win_h, BG_MAIN);

        // Dividers
        fill_rect(hdc, 0, s(BOT_Y, dpi), win_w, win_h, BG_BOTTOM);
        fill_rect(hdc, 0, 0, win_w, 1, EDGE_LIGHT); // 1px top edge light
        fill_rect(
            hdc,
            0,
            s(TOP_H, dpi),
            win_w,
            s(TOP_H, dpi) + 1,
            BORDER_SUBTLE,
        );
        fill_rect(
            hdc,
            0,
            s(BOT_Y, dpi),
            win_w,
            s(BOT_Y, dpi) + 1,
            BORDER_SUBTLE,
        );

        STATE.with(|s_cell| {
            let borrow = s_cell.borrow();
            let Some(st) = borrow.as_ref() else { return };

            // Top bar: search, shortcut, settings, minimize, and close controls
            // No box: text, caret and selection are drawn straight on the glass.
            // ponytail: positions come from the (hidden) EDIT's GDI metrics; GDI+ glyph widths can
            // drift a px or two on long text. Mouse selection not supported (keyboard only).
            {
                let q = st.query_hwnd;
                let mut buf = [0u16; 512];
                let n = GetWindowTextW(q, &mut buf) as usize;
                let text = String::from_utf16_lossy(&buf[..n]);
                let (fx, fy0, fy1) = (s(56, dpi), s(16, dpi), s(44, dpi));
                let pos = |i: usize| -> i32 {
                    (SendMessageW(q, 0xD6, WPARAM(i), LPARAM(0)).0 & 0xFFFF) as i16 as i32 // EM_POSFROMCHAR
                };
                let _ = GdipSetClipRectI(gp, fx, fy0, s(498, dpi), fy1 - fy0, CombineModeReplace);
                let (mut sa, mut sb) = (0u32, 0u32);
                SendMessageW(q, 0xB0, WPARAM(&mut sa as *mut u32 as usize), LPARAM(&mut sb as *mut u32 as isize)); // EM_GETSEL
                if n == 0 {
                    draw_text_rect(hdc, "Search files\u{2026}", fx, fy0, fx + s(498, dpi), fy1, st.font_query, TEXT_DIM, dt_left_flags());
                } else {
                    let x0 = fx + pos(0);
                    if sa != sb {
                        fill_rect(hdc, fx + pos(sa as usize), fy0 + s(3, dpi), fx + pos(sb as usize), fy1 - s(3, dpi), ACCENT_GREEN);
                    }
                    draw_text_rect(hdc, &text, x0, fy0, x0 + s(2000, dpi), fy1, st.font_query, TEXT_PRIMARY, dt_left_flags());
                }
                if GetFocus() == q {
                    let mut cp = POINT::default();
                    let _ = GetCaretPos(&mut cp);
                    let cx = fx + cp.x;
                    fill_rect(hdc, cx, fy0 + s(4, dpi), cx + s(2, dpi), fy1 - s(4, dpi), CARET);
                }
                let _ = GdipResetClip(gp);
            }
            draw_search_glyph(gp, s(22, dpi), s(20, dpi), dpi, TEXT_MUTED);
            // Filter dropdown chip at the right end of the search bar.
            gp_round_rect(gp, s(560, dpi), s(15, dpi), s(80, dpi), s(28, dpi), s(7, dpi), BG_KEYCAP, BORDER_SUBTLE);
            let label = TABS.iter().find(|t| t.tab == Some(st.active_tab)).map(|t| t.label).unwrap_or("All");
            draw_text_rect(hdc, label, s(572, dpi), s(15, dpi), s(618, dpi), s(43, dpi), st.font_small, TEXT_PRIMARY, dt_left_flags());
            {
                let mut pen: *mut GpPen = std::ptr::null_mut();
                let _ = GdipCreatePen1(to_argb(TEXT_MUTED), (s(1, dpi) as f32).max(1.2), UnitPixel, &mut pen);
                let (cx, cy) = (s(624, dpi), s(28, dpi));
                let _ = GdipDrawLineI(gp, pen, cx - s(3, dpi), cy, cx, cy + s(3, dpi));
                let _ = GdipDrawLineI(gp, pen, cx, cy + s(3, dpi), cx + s(3, dpi), cy);
                let _ = GdipDeletePen(pen);
            }

            let settings_bg = if st.hover_btn == Some(3) {
                BG_ROW_SEL
            } else {
                BG_KEYCAP
            };
            gp_round_rect(
                gp,
                s(650, dpi),
                s(15, dpi),
                s(28, dpi),
                s(28, dpi),
                s(6, dpi),
                settings_bg,
                BORDER_SUBTLE,
            );
            draw_text_rect(
                hdc,
                "⚙",
                s(650, dpi),
                s(15, dpi),
                s(678, dpi),
                s(43, dpi),
                st.font_small,
                TEXT_MUTED,
                dt_center_flags(),
            );

            // Minimize button (—)
            let min_bg = if st.hover_btn == Some(1) {
                BG_ROW_SEL
            } else {
                BG_KEYCAP
            };
            gp_round_rect(
                gp,
                s(682, dpi),
                s(15, dpi),
                s(28, dpi),
                s(28, dpi),
                s(6, dpi),
                min_bg,
                BORDER_SUBTLE,
            );
            draw_text_rect(
                hdc,
                "—",
                s(682, dpi),
                s(14, dpi),
                s(710, dpi),
                s(43, dpi),
                st.font_small,
                TEXT_MUTED,
                dt_center_flags(),
            );

            // Close button (×)
            let cls_bg = if st.hover_btn == Some(2) {
                rgb(175, 48, 58)
            } else {
                BG_KEYCAP
            };
            gp_round_rect(
                gp,
                s(714, dpi),
                s(15, dpi),
                s(28, dpi),
                s(28, dpi),
                s(6, dpi),
                cls_bg,
                BORDER_SUBTLE,
            );
            draw_text_rect(
                hdc,
                "✕",
                s(714, dpi),
                s(15, dpi),
                s(742, dpi),
                s(43, dpi),
                st.font_small,
                TEXT_PRIMARY,
                dt_center_flags(),
            );

            // Section header
            draw_text_rect(hdc, "Results", s(20, dpi), s(TABS_Y, dpi), s(300, dpi), s(TABS_Y + TABS_H, dpi), st.font_small, TEXT_DIM, dt_left_flags());

            // Results area
            let list_right_l = if preview_open(st) { 450 } else { LOGICAL_W - 14 };
            let visible_rows = ((BOT_Y - LIST_TOP) / ROW_H) as usize;

            if st.results.is_empty() {
                draw_text_rect(
                    hdc,
                    if st.is_indexing {
                        "Scanning your computer..."
                    } else {
                        "No matching results"
                    },
                    s(24, dpi),
                    s(LIST_TOP + 18, dpi),
                    s(list_right_l, dpi),
                    s(LIST_TOP + 48, dpi),
                    st.font_title,
                    TEXT_DIM,
                    dt_left_flags(),
                );
            } else {
                for (slot, item) in st
                    .results
                    .iter()
                    .enumerate()
                    .skip(st.scroll_offset)
                    .take(visible_rows)
                {
                    let row_i = slot - st.scroll_offset;
                    let ry = LIST_TOP + (row_i as i32) * ROW_H;
                    let is_sel = slot == st.selected;
                    let is_hov = st.hover_row == Some(slot);

                    if is_sel {
                        let sy = LIST_TOP as f32 + st.sel_pos * ROW_H as f32;
                        gp_round_rect(
                            gp,
                            s(14, dpi),
                            s(sy.round() as i32 + 2, dpi),
                            s(list_right_l - 14, dpi),
                            s(ROW_H - 4, dpi),
                            s(10, dpi),
                            BG_ROW_SEL,
                            BORDER_SEL,
                        );
                    } else if is_hov && st.hover_mix > 0.0 {
                        // ponytail: no hover fade on glass (blend is only defined for the opaque palette).
                        let hover_fill = if st.glass_enabled { BG_ROW_HOVER } else { blend_color(BG_MAIN, BG_ROW_HOVER, st.hover_mix) };
                        gp_round_rect(
                            gp,
                            s(14, dpi),
                            s(ry + 2, dpi),
                            s(list_right_l - 14, dpi),
                            s(ROW_H - 4, dpi),
                            s(10, dpi),
                            hover_fill,
                            hover_fill,
                        );
                    }

                    let _ = GdipTranslateWorldTransform(gp, s(24, dpi) as f32, s(ry + 9, dpi) as f32, MatrixOrderPrepend);
                    let _ = GdipScaleWorldTransform(gp, 0.8, 0.8, MatrixOrderPrepend);
                    draw_result_icon(hdc, gp, 0, 0, dpi, item, st.font_badge);
                    let _ = GdipResetWorldTransform(gp);

                    // name | shortened path (grey) | type on the right
                    let type_w = 64;
                    let avail = list_right_l - 46 - 58 - type_w;
                    let name_r = 58 + avail * 45 / 100;
                    draw_text_rect(hdc, &item.name, s(58, dpi), s(ry, dpi), s(name_r, dpi), s(ry + ROW_H, dpi), st.font_title, TEXT_PRIMARY, dt_left_flags());
                    draw_text_rect(hdc, &short_path(item), s(name_r + 8, dpi), s(ry, dpi), s(list_right_l - 46 - type_w, dpi), s(ry + ROW_H, dpi), st.font_sub, TEXT_DIM, dt_left_flags());
                    draw_text_rect(hdc, &type_label(item), s(list_right_l - 46 - type_w, dpi), s(ry, dpi), s(list_right_l - 46, dpi), s(ry + ROW_H, dpi), st.font_sub, TEXT_DIM, dt_right_flags());
                    if is_sel || is_hov {
                        let (cx, cy, d) = (s(list_right_l - 29, dpi), s(ry + ROW_H / 2, dpi), s(3, dpi).max(2));
                        for dx in [-6, 0, 6] {
                            dot(gp, cx + s(dx, dpi) - d / 2, cy - d / 2, d, TEXT_MUTED);
                        }
                    }
                }
            }

            // Preview pane: text / PDF page / image on top, compact metadata below.
            if preview_open(st) {
                gp_round_rect(
                    gp,
                    s(462, dpi),
                    s(LIST_TOP + 2, dpi),
                    s(LOGICAL_W - 476, dpi),
                    s(BOT_Y - LIST_TOP - 12, dpi),
                    s(10, dpi),
                    BG_PREVIEW,
                    BORDER_SUBTLE,
                );
                if let Some(item) = st.results.get(st.selected) {
                    draw_text_rect(
                        hdc,
                        &item.name,
                        s(PV_X, dpi),
                        s(LIST_TOP + 16, dpi),
                        s(LOGICAL_W - 28, dpi),
                        s(LIST_TOP + 42, dpi),
                        st.font_title,
                        TEXT_PRIMARY,
                        dt_left_flags(),
                    );
                    use crate::preview::Body;
                    let body = st
                        .preview
                        .as_ref()
                        .filter(|p| p.path == item.full_path && preview_kind(item) != crate::preview::Kind::None)
                        .map(|p| &p.body)
                        .filter(|b| !matches!(b, Body::Unavailable));
                    let rect = |y: i32, h: i32| (s(PV_X, dpi), s(y, dpi), s(PV_X + PV_W, dpi), s(y + h, dpi));
                    match body {
                        Some(Body::Text(lines)) => {
                            for (i, l) in lines.iter().enumerate() {
                                let (l_, t, r_, b_) = rect(PV_Y + i as i32 * PV_LINE, PV_LINE);
                                draw_text_rect(hdc, l, l_, t, r_, b_, st.font_mono, TEXT_MUTED, dt_left_flags());
                            }
                        }
                        Some(Body::Binary) => {
                            let (l_, t, r_, b_) = rect(PV_Y, 24);
                            draw_text_rect(hdc, "Binary file", l_, t, r_, b_, st.font_sub, TEXT_DIM, dt_left_flags());
                        }
                        Some(Body::Image { w, h, px, note }) => {
                            let x = s(PV_X, dpi) + (s(PV_W, dpi) - w) / 2;
                            let y = s(PV_Y, dpi);
                            let mut img: *mut GpBitmap = std::ptr::null_mut();
                            let _ = GdipCreateBitmapFromScan0(*w, *h, *w * 4, 0x000E200B, Some(px.as_ptr()), &mut img);
                            if !img.is_null() {
                                let _ = GdipDrawImageRectI(gp, img as *mut GpImage, x, y, *w, *h);
                                let _ = GdipDisposeImage(img as *mut GpImage);
                            }
                            draw_text_rect(
                                hdc, note, s(PV_X, dpi), y + *h + s(4, dpi), s(PV_X + PV_W, dpi),
                                y + *h + s(22, dpi), st.font_sub, TEXT_DIM, dt_left_flags(),
                            );
                        }
                        _ => {}
                    }
                    if body.is_some() {
                        let by = BOT_Y - 62;
                        let (l_, t, r_, b_) = rect(by, 22);
                        let line = format!("{}  \u{2022}  {}", item.size_display, item.modified_display);
                        draw_text_rect(hdc, &line, l_, t, r_, b_, st.font_sub, TEXT_MUTED, dt_left_flags());
                        let (l_, t, r_, b_) = rect(by + 22, 22);
                        draw_text_rect(hdc, &item.where_display, l_, t, r_, b_, st.font_sub, TEXT_DIM, dt_left_flags());
                    } else {
                        let meta = [
                            ("Where", item.where_display.as_str()),
                            ("Size", item.size_display.as_str()),
                            ("Modified", item.modified_display.as_str()),
                            ("Created", item.created_display.as_str()),
                        ];
                        for (i, (k, v)) in meta.iter().enumerate() {
                            let my = LIST_TOP + 58 + (i as i32) * 32;
                            draw_text_rect(
                                hdc, k, s(PV_X, dpi), s(my, dpi), s(552, dpi), s(my + 24, dpi),
                                st.font_sub, TEXT_DIM, dt_left_flags(),
                            );
                            draw_text_rect(
                                hdc, v, s(554, dpi), s(my, dpi), s(LOGICAL_W - 28, dpi), s(my + 24, dpi),
                                st.font_sub, TEXT_MUTED, dt_left_flags(),
                            );
                        }
                    }
                }
            }

            // Footer: selected icon + status on the left, actions on the right.
            if let Some(item) = st.results.get(st.selected) {
                let _ = GdipTranslateWorldTransform(gp, s(16, dpi) as f32, s(BOT_Y + 11, dpi) as f32, MatrixOrderPrepend);
                let _ = GdipScaleWorldTransform(gp, 0.5, 0.5, MatrixOrderPrepend);
                draw_result_icon(hdc, gp, 0, 0, dpi, item, st.font_badge);
                let _ = GdipResetWorldTransform(gp);
            }
            draw_text_rect(hdc, &st.status_text, s(40, dpi), s(BOT_Y + 1, dpi), s(420, dpi), s(LOGICAL_H, dpi), st.font_sub, TEXT_DIM, dt_left_flags());
            draw_text_rect(hdc, "Open", s(566, dpi), s(BOT_Y + 1, dpi), s(600, dpi), s(LOGICAL_H, dpi), st.font_sub, TEXT_MUTED, dt_right_flags());
            draw_keycap(hdc, gp, s(606, dpi), s(BOT_Y + 8, dpi), s(24, dpi), s(24, dpi), dpi, "\u{21B5}", st.font_small);
            fill_rect(hdc, s(640, dpi), s(BOT_Y + 11, dpi), s(640, dpi) + 1, s(BOT_Y + 29, dpi), BORDER_SUBTLE);
            draw_text_rect(hdc, "Actions", s(646, dpi), s(BOT_Y + 1, dpi), s(688, dpi), s(LOGICAL_H, dpi), st.font_sub, TEXT_MUTED, dt_right_flags());
            draw_keycap(hdc, gp, s(694, dpi), s(BOT_Y + 8, dpi), s(48, dpi), s(24, dpi), dpi, "Ctrl K", st.font_small);
        });

        if GLASS.get() {
            // 1px glass-edge highlight.
            let mut pen: *mut GpPen = std::ptr::null_mut();
            let _ = GdipCreatePen1(argb(0x30, 255, 255, 255), 1.0, UnitPixel, &mut pen);
            let _ = GdipDrawRectangleI(gp, pen, 0, 0, win_w - 1, win_h - 1);
            let _ = GdipDeletePen(pen);
        }
        CUR_GP.set(std::ptr::null_mut());
        let _ = GdipDeleteGraphics(gp);
        let _ = GdipDisposeImage(gp_bmp as *mut GpImage);
        let _ = BitBlt(hdc_screen, 0, 0, win_w, win_h, hdc, 0, 0, SRCCOPY);
        SelectObject(hdc, old_bmp);
        let _ = DeleteObject(bmp);
        let _ = DeleteDC(hdc);
        let _ = EndPaint(hwnd, &ps);
    }

    fn dt_left_flags() -> u32 {
        (DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS | DT_NOPREFIX).0
    }
    fn dt_right_flags() -> u32 {
        (DT_RIGHT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS | DT_NOPREFIX).0
    }
    fn dt_center_flags() -> u32 {
        (windows::Win32::Graphics::Gdi::DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX).0
    }

    unsafe fn fill_rect(_hdc: HDC, l: i32, t: i32, r: i32, b: i32, color: COLORREF) {
        let gp = CUR_GP.get();
        let mut brush: *mut windows::Win32::Graphics::GdiPlus::GpSolidFill = std::ptr::null_mut();
        let _ = GdipCreateSolidFill(to_argb(color), &mut brush);
        let _ = GdipFillRectangleI(gp, brush as *mut GpBrush, l, t, r - l, b - t);
        let _ = GdipDeleteBrush(brush as *mut GpBrush);
    }

    unsafe fn gp_round_rect(
        gp: *mut GpGraphics,
        x: i32,
        y: i32,
        w: i32,
        h: i32,
        r: i32,
        fill: COLORREF,
        border: COLORREF,
    ) {
        let d = (r * 2).min(w).min(h).max(2);
        let mut path: *mut GpPath = std::ptr::null_mut();
        let _ = GdipCreatePath(FillModeWinding, &mut path);
        let _ = GdipAddPathArcI(path, x, y, d, d, 180.0, 90.0);
        let _ = GdipAddPathArcI(path, x + w - d, y, d, d, 270.0, 90.0);
        let _ = GdipAddPathArcI(path, x + w - d, y + h - d, d, d, 0.0, 90.0);
        let _ = GdipAddPathArcI(path, x, y + h - d, d, d, 90.0, 90.0);
        let _ = GdipClosePathFigure(path);

        let mut brush: *mut windows::Win32::Graphics::GdiPlus::GpSolidFill = std::ptr::null_mut();
        let _ = GdipCreateSolidFill(to_argb(fill), &mut brush);
        let _ = GdipFillPath(gp, brush as *mut GpBrush, path);
        let _ = GdipDeleteBrush(brush as *mut GpBrush);

        if border != fill {
            let mut pen: *mut GpPen = std::ptr::null_mut();
            let _ = GdipCreatePen1(to_argb(border), 1.0, UnitPixel, &mut pen);
            let _ = GdipDrawPath(gp, pen, path);
            let _ = GdipDeletePen(pen);
        }
        let _ = GdipDeletePath(path);
    }

    unsafe fn draw_keycap(
        hdc: HDC,
        gp: *mut GpGraphics,
        x: i32,
        y: i32,
        w: i32,
        h: i32,
        dpi: u32,
        label: &str,
        font: HFONT,
    ) {
        gp_round_rect(gp, x, y, w, h, s(5, dpi), BG_KEYCAP, BORDER_SUBTLE);
        draw_text_rect(
            hdc,
            label,
            x,
            y,
            x + w,
            y + h,
            font,
            TEXT_MUTED,
            dt_center_flags(),
        );
    }

    /// GDI+ text (grayscale AA; ClearType cannot blend on alpha). `flags` are the DT_* constants.
    unsafe fn draw_text_rect(
        hdc: HDC,
        text: &str,
        l: i32,
        t: i32,
        r: i32,
        b: i32,
        font: HFONT,
        color: COLORREF,
        flags: u32,
    ) {
        let gp = CUR_GP.get();
        if text.is_empty() || gp.is_null() {
            return;
        }
        let old_f = SelectObject(hdc, font);
        let mut gfont: *mut GpFont = std::ptr::null_mut();
        let _ = GdipCreateFontFromDC(hdc, &mut gfont);
        SelectObject(hdc, old_f);
        // Typographic format: no GDI+ default padding/space inflation.
        let mut generic: *mut GpStringFormat = std::ptr::null_mut();
        let _ = GdipStringFormatGetGenericTypographic(&mut generic);
        let mut fmt: *mut GpStringFormat = std::ptr::null_mut();
        let _ = GdipCloneStringFormat(generic, &mut fmt);
        let center = flags & windows::Win32::Graphics::Gdi::DT_CENTER.0 != 0;
        let right = flags & DT_RIGHT.0 != 0;
        let _ = GdipSetStringFormatAlign(fmt, if center { StringAlignmentCenter } else if right { StringAlignmentFar } else { StringAlignmentNear });
        let _ = GdipSetStringFormatLineAlign(fmt, StringAlignmentCenter);
        let _ = GdipSetStringFormatFlags(fmt, 0x1000 | 0x0800); // NoWrap | MeasureTrailingSpaces
        if flags & DT_END_ELLIPSIS.0 != 0 {
            let _ = GdipSetStringFormatTrimming(fmt, StringTrimmingEllipsisCharacter);
        }
        let mut brush: *mut windows::Win32::Graphics::GdiPlus::GpSolidFill = std::ptr::null_mut();
        let _ = GdipCreateSolidFill(to_argb(color), &mut brush);
        let rc = RectF { X: l as f32, Y: t as f32, Width: (r - l) as f32, Height: (b - t) as f32 };
        let wtext: Vec<u16> = text.encode_utf16().collect();
        let _ = GdipDrawString(gp, PCWSTR(wtext.as_ptr()), wtext.len() as i32, gfont, &rc, fmt, brush as *mut GpBrush);
        let _ = GdipDeleteBrush(brush as *mut GpBrush);
        let _ = GdipDeleteStringFormat(fmt);
        let _ = GdipDeleteFont(gfont);
    }

    unsafe fn draw_search_glyph(gp: *mut GpGraphics, x: i32, y: i32, dpi: u32, color: COLORREF) {
        let mut pen: *mut GpPen = std::ptr::null_mut();
        let _ = GdipCreatePen1(
            to_argb(color),
            (s(2, dpi) as f32).max(1.5),
            UnitPixel,
            &mut pen,
        );
        let r = s(15, dpi);
        let _ = GdipDrawEllipseI(gp, pen, x, y, r, r);
        let _ = GdipDrawLineI(
            gp,
            pen,
            x + s(13, dpi),
            y + s(13, dpi),
            x + s(19, dpi),
            y + s(19, dpi),
        );
        let _ = GdipDeletePen(pen);
    }

    /// Material Icon Theme PNGs (material-extensions/vscode-material-icon-theme), embedded.
    const ICON_PNGS: &[(&str, &[u8])] = &[
        ("audio", include_bytes!("../assets/icons/audio.png") as &[u8]),
        ("c", include_bytes!("../assets/icons/c.png") as &[u8]),
        ("certificate", include_bytes!("../assets/icons/certificate.png") as &[u8]),
        ("console", include_bytes!("../assets/icons/console.png") as &[u8]),
        ("cpp", include_bytes!("../assets/icons/cpp.png") as &[u8]),
        ("csharp", include_bytes!("../assets/icons/csharp.png") as &[u8]),
        ("css", include_bytes!("../assets/icons/css.png") as &[u8]),
        ("database", include_bytes!("../assets/icons/database.png") as &[u8]),
        ("document", include_bytes!("../assets/icons/document.png") as &[u8]),
        ("folder", include_bytes!("../assets/icons/folder.png") as &[u8]),
        ("git", include_bytes!("../assets/icons/git.png") as &[u8]),
        ("go", include_bytes!("../assets/icons/go.png") as &[u8]),
        ("html", include_bytes!("../assets/icons/html.png") as &[u8]),
        ("http", include_bytes!("../assets/icons/http.png") as &[u8]),
        ("image", include_bytes!("../assets/icons/image.png") as &[u8]),
        ("java", include_bytes!("../assets/icons/java.png") as &[u8]),
        ("javascript", include_bytes!("../assets/icons/javascript.png") as &[u8]),
        ("json", include_bytes!("../assets/icons/json.png") as &[u8]),
        ("lock", include_bytes!("../assets/icons/lock.png") as &[u8]),
        ("log", include_bytes!("../assets/icons/log.png") as &[u8]),
        ("markdown", include_bytes!("../assets/icons/markdown.png") as &[u8]),
        ("nodejs", include_bytes!("../assets/icons/nodejs.png") as &[u8]),
        ("pdf", include_bytes!("../assets/icons/pdf.png") as &[u8]),
        ("powerpoint", include_bytes!("../assets/icons/powerpoint.png") as &[u8]),
        ("python", include_bytes!("../assets/icons/python.png") as &[u8]),
        ("readme", include_bytes!("../assets/icons/readme.png") as &[u8]),
        ("rust", include_bytes!("../assets/icons/rust.png") as &[u8]),
        ("settings", include_bytes!("../assets/icons/settings.png") as &[u8]),
        ("table", include_bytes!("../assets/icons/table.png") as &[u8]),
        ("toml", include_bytes!("../assets/icons/toml.png") as &[u8]),
        ("typescript", include_bytes!("../assets/icons/typescript.png") as &[u8]),
        ("video", include_bytes!("../assets/icons/video.png") as &[u8]),
        ("word", include_bytes!("../assets/icons/word.png") as &[u8]),
        ("xml", include_bytes!("../assets/icons/xml.png") as &[u8]),
        ("yaml", include_bytes!("../assets/icons/yaml.png") as &[u8]),
        ("zip", include_bytes!("../assets/icons/zip.png") as &[u8]),
    ];

    thread_local! {
        static ICON_CACHE: RefCell<std::collections::HashMap<&'static str, usize>> = RefCell::new(Default::default());
    }

    fn icon_name(item: &FileResultItem) -> Option<&'static str> {
        if item.is_web {
            return Some("http");
        }
        if item.is_dir {
            return Some("folder");
        }
        if item.is_app {
            return None;
        }
        let ext = item.extension.as_deref().unwrap_or("").to_lowercase();
        Some(match ext.as_str() {
            "pdf" => "pdf",
            "doc" | "docx" | "rtf" | "odt" => "word",
            "xls" | "xlsx" | "csv" | "ods" => "table",
            "ppt" | "pptx" | "odp" => "powerpoint",
            "rs" => "rust",
            "ts" | "tsx" => "typescript",
            "js" | "jsx" | "mjs" | "cjs" => "javascript",
            "md" => "markdown",
            "txt" => "document",
            "png" | "jpg" | "jpeg" | "gif" | "bmp" | "webp" | "svg" | "ico" => "image",
            "zip" | "7z" | "rar" | "tar" | "gz" => "zip",
            "py" => "python",
            "json" => "json",
            "html" | "htm" => "html",
            "css" => "css",
            "mp3" | "wav" | "flac" | "ogg" | "m4a" => "audio",
            "mp4" | "mkv" | "avi" | "mov" | "webm" => "video",
            "bat" | "cmd" | "ps1" | "sh" => "console",
            "java" => "java",
            "c" | "h" => "c",
            "cpp" | "hpp" | "cc" => "cpp",
            "cs" => "csharp",
            "go" => "go",
            "yml" | "yaml" => "yaml",
            "toml" => "toml",
            "xml" => "xml",
            "log" => "log",
            "sql" | "db" | "sqlite" => "database",
            "pem" | "crt" | "cer" => "certificate",
            "lock" => "lock",
            _ => "document",
        })
    }

    /// Decoded GDI+ bitmap for an embedded icon (cached; None if the name isn't embedded).
    unsafe fn icon_bitmap(name: &'static str) -> Option<*mut GpBitmap> {
        if let Some(p) = ICON_CACHE.with(|c| c.borrow().get(name).copied()) {
            return (p != 0).then_some(p as *mut GpBitmap);
        }
        let mut bmp: *mut GpBitmap = std::ptr::null_mut();
        if let Some((_, bytes)) = ICON_PNGS.iter().find(|(n, _)| *n == name) {
            if let Some(stream) = windows::Win32::UI::Shell::SHCreateMemStream(Some(bytes)) {
                let _ = windows::Win32::Graphics::GdiPlus::GdipCreateBitmapFromStream(&stream, &mut bmp);
                std::mem::forget(stream); // GDI+ reads lazily; keep the stream alive for the process
            }
        }
        ICON_CACHE.with(|c| c.borrow_mut().insert(name, bmp as usize));
        (!bmp.is_null()).then_some(bmp)
    }

    unsafe fn draw_result_icon(
        hdc: HDC,
        gp: *mut GpGraphics,
        x: i32,
        y: i32,
        dpi: u32,
        item: &FileResultItem,
        font: HFONT,
    ) {
        if let Some(bmp) = icon_name(item).and_then(|n| icon_bitmap(n)) {
            let _ = windows::Win32::Graphics::GdiPlus::GdipSetInterpolationMode(gp, windows::Win32::Graphics::GdiPlus::InterpolationModeHighQualityBicubic);
            let _ = GdipDrawImageRectI(gp, bmp as *mut GpImage, x, y, s(32, dpi), s(32, dpi));
            return;
        }
        if item.is_web {
            let mut pen: *mut GpPen = std::ptr::null_mut();
            let _ = GdipCreatePen1(
                to_argb(rgb(88, 130, 210)),
                (s(2, dpi) as f32).max(1.5),
                UnitPixel,
                &mut pen,
            );
            let _ = GdipDrawEllipseI(
                gp,
                pen,
                x + s(2, dpi),
                y + s(2, dpi),
                s(28, dpi),
                s(28, dpi),
            );
            let _ = GdipDrawEllipseI(
                gp,
                pen,
                x + s(9, dpi),
                y + s(2, dpi),
                s(14, dpi),
                s(28, dpi),
            );
            let _ = GdipDrawLineI(
                gp,
                pen,
                x + s(2, dpi),
                y + s(16, dpi),
                x + s(30, dpi),
                y + s(16, dpi),
            );
            let _ = GdipDeletePen(pen);
            return;
        }
        if item.is_dir {
            gp_round_rect(
                gp,
                x + s(1, dpi),
                y + s(4, dpi),
                s(15, dpi),
                s(9, dpi),
                s(3, dpi),
                rgb(228, 174, 48),
                rgb(228, 174, 48),
            );
            gp_round_rect(
                gp,
                x + s(1, dpi),
                y + s(8, dpi),
                s(31, dpi),
                s(22, dpi),
                s(5, dpi),
                rgb(246, 198, 68),
                rgb(246, 198, 68),
            );
            return;
        }
        if item.is_app {
            gp_round_rect(
                gp,
                x + s(2, dpi),
                y + s(2, dpi),
                s(30, dpi),
                s(30, dpi),
                s(8, dpi),
                rgb(42, 128, 232),
                rgb(64, 152, 248),
            );
            let mut brush: *mut windows::Win32::Graphics::GdiPlus::GpSolidFill =
                std::ptr::null_mut();
            let _ = GdipCreateSolidFill(to_argb(TEXT_PRIMARY), &mut brush);
            let _ = GdipFillEllipseI(
                gp,
                brush as *mut GpBrush,
                x + s(11, dpi),
                y + s(11, dpi),
                s(12, dpi),
                s(12, dpi),
            );
            let _ = GdipDeleteBrush(brush as *mut GpBrush);
            return;
        }
        let ext = item.extension.as_deref().unwrap_or("");
        let (fill, tag) = match ext {
            "docx" | "doc" => (rgb(38, 108, 216), "DOC"),
            "pdf" => (rgb(214, 62, 62), "PDF"),
            "xlsx" | "xls" => (rgb(36, 148, 82), "XLS"),
            "rs" => (rgb(212, 100, 48), "RS"),
            "ts" | "tsx" => (rgb(48, 118, 198), "TS"),
            "js" | "jsx" => (rgb(198, 162, 32), "JS"),
            "md" | "txt" => (rgb(78, 118, 178), "MD"),
            "png" | "jpg" | "jpeg" => (rgb(52, 152, 212), "IMG"),
            "zip" | "7z" => (rgb(194, 138, 48), "ZIP"),
            _ => (rgb(66, 80, 112), "FILE"),
        };
        gp_round_rect(
            gp,
            x + s(4, dpi),
            y + s(2, dpi),
            s(26, dpi),
            s(30, dpi),
            s(5, dpi),
            fill,
            fill,
        );
        draw_text_rect(
            hdc,
            tag,
            x + s(4, dpi),
            y + s(8, dpi),
            x + s(30, dpi),
            y + s(28, dpi),
            font,
            TEXT_PRIMARY,
            dt_center_flags(),
        );
    }

    fn wide(text: &str) -> Vec<u16> {
        text.encode_utf16().chain(std::iter::once(0)).collect()
    }
}

#[cfg(windows)]
fn main() -> windows::core::Result<()> {
    app::run()
}

#[cfg(not(windows))]
fn main() {
    eprintln!("findx-ui is a native Windows application.");
}
