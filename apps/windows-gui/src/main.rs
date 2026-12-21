//! IronVault Windows GUI (native Win32, presentation layer only).
//!
//! Staged user interface: Connect -> Backup -> Restore -> Compare. All backup,
//! history, browse, diff, restore, locking, and run-report logic lives in
//! `ironvault-agent-ops` / `ironvault-core`; this binary only reads controls,
//! invokes those shared operations off the UI thread, and displays results.

#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

#[cfg(not(windows))]
fn main() {
    eprintln!("ironvault-gui is a Windows GUI application; on Linux use ironvault-agent.");
    std::process::exit(1);
}

#[cfg(windows)]
mod win {
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicBool, Ordering};

    use ironvault_agent_ops::{
        browse_entries, diff_snapshots, install_windows_task, latest_reports, list_history,
        list_physical_disks, remove_windows_task, restore_from_snapshot, run_disk_job, run_job,
        windows_task_status, PhysicalDiskInfo, RunReport, RunStatus,
    };
    use ironvault_client::RemoteClient;
    use ironvault_core::config::{
        load_agent_config, AgentConfig, AgentSettings, JobConfig, Secret,
    };
    use ironvault_core::diff::DiffOutcome;
    use ironvault_core::manifest::{Entry, SnapshotSummary};
    use ironvault_core::restore::RestoreTarget;
    use windows_sys::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, RECT, WPARAM};
    use windows_sys::Win32::Graphics::Gdi::{
        BeginPaint, CreateFontW, CreateSolidBrush, DeleteObject, DrawTextW, Ellipse, EndPaint,
        FillRect, GetStockObject, InvalidateRect, RoundRect, SelectObject, SetBkColor, SetBkMode,
        SetTextColor, DT_CENTER, DT_LEFT, DT_SINGLELINE, DT_VCENTER, HDC, HFONT, HGDIOBJ, NULL_PEN,
        PAINTSTRUCT, TRANSPARENT,
    };
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::UI::Controls::{
        InitCommonControlsEx, DRAWITEMSTRUCT, ICC_LISTVIEW_CLASSES, ICC_STANDARD_CLASSES,
        INITCOMMONCONTROLSEX, LVCF_FMT, LVCF_SUBITEM, LVCF_TEXT, LVCF_WIDTH, LVCOLUMNW, LVIF_STATE,
        LVIF_TEXT, LVIS_FOCUSED, LVIS_SELECTED, LVIS_STATEIMAGEMASK, LVITEMW, LVM_DELETEALLITEMS,
        LVM_GETITEMSTATE, LVM_GETNEXTITEM, LVM_INSERTCOLUMNW, LVM_INSERTITEMW,
        LVM_SETEXTENDEDLISTVIEWSTYLE, LVM_SETITEMSTATE, LVM_SETITEMTEXTW, LVNI_SELECTED,
        LVN_ITEMCHANGED, LVS_EX_CHECKBOXES, LVS_EX_DOUBLEBUFFER, LVS_EX_FULLROWSELECT,
        LVS_EX_INFOTIP, LVS_REPORT, LVS_SHOWSELALWAYS, LVS_SINGLESEL, NMHDR, ODS_DISABLED,
        ODS_SELECTED,
    };
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::EnableWindow;
    use windows_sys::Win32::UI::Shell::{
        ILFree, SHBrowseForFolderW, SHGetPathFromIDListW, BIF_NEWDIALOGSTYLE, BIF_RETURNONLYFSDIRS,
        BROWSEINFOW,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::*;

    const WM_APP_LOG: u32 = WM_APP + 1;
    const WM_APP_HISTORY: u32 = WM_APP + 2;
    const WM_APP_IDLE: u32 = WM_APP + 3;
    const WM_APP_BACKUP_DONE: u32 = WM_APP + 4;
    const WM_APP_RESULT: u32 = WM_APP + 5;
    const WM_APP_BROWSE: u32 = WM_APP + 6;
    const WM_APP_SIGNED_IN: u32 = WM_APP + 7;
    const WM_APP_DISKS: u32 = WM_APP + 8;

    const EM_SETSEL: u32 = 0x00B1;
    const EM_REPLACESEL: u32 = 0x00C2;
    const BM_GETCHECK: u32 = 0x00F0;
    const BM_SETCHECK: u32 = 0x00F1;
    const BST_CHECKED: usize = 1;
    const BN_CLICKED: u32 = 0;
    const SS_ETCHEDHORZ: u32 = 0x10;

    const RT_LOG: usize = 0;
    const RT_RESTORE: usize = 1;
    const RT_DIFF: usize = 2;
    const RT_CONNECT: usize = 3;
    const RT_SCHEDULE: usize = 4;
    const RT_DISK: usize = 5;

    const IDC_NAV_CONNECT: i32 = 201;
    const IDC_NAV_BACKUP: i32 = 202;
    const IDC_NAV_RESTORE: i32 = 203;
    const IDC_NAV_COMPARE: i32 = 204;
    const IDC_NAV_DISK: i32 = 205;

    const IDC_CONFIG: i32 = 101;
    const IDC_LOAD_CONFIG: i32 = 102;
    const IDC_CONTINUE: i32 = 103;
    const IDC_CONNECT_STATUS: i32 = 104;
    const IDC_AUTH_FILE: i32 = 150;
    const IDC_AUTH_URL: i32 = 151;
    const IDC_URL: i32 = 152;
    const IDC_LOGIN: i32 = 153;
    const IDC_PASSWORD: i32 = 154;
    const IDC_CA_CERT: i32 = 155;
    const IDC_JOB_NAME: i32 = 156;
    const IDC_JOB_FOLDER: i32 = 157;
    const IDC_SIGN_IN: i32 = 158;
    const IDC_BROWSE_JOB_FOLDER: i32 = 159;

    const ES_PASSWORD: u32 = 0x0020;

    const IDC_JOBS: i32 = 110;
    const IDC_BACKUP: i32 = 111;
    const IDC_STATUS: i32 = 112;
    const IDC_LAST_RUN: i32 = 113;
    const IDC_LOG: i32 = 114;
    const IDC_CLEAR_LOG: i32 = 115;

    const IDC_RESTORE_SNAPSHOTS: i32 = 120;
    const IDC_RESTORE_REFRESH: i32 = 121;
    const IDC_PATH: i32 = 122;
    const IDC_BROWSE: i32 = 123;
    const IDC_FILES: i32 = 124;
    const IDC_DEST: i32 = 125;
    const IDC_OVERWRITE: i32 = 126;
    const IDC_RESTORE: i32 = 127;
    const IDC_RESTORE_RESULT: i32 = 128;

    const IDC_COMPARE_SNAPSHOTS: i32 = 130;
    const IDC_COMPARE_REFRESH: i32 = 131;
    const IDC_COMPARE_PATH: i32 = 132;
    const IDC_DIFF: i32 = 133;
    const IDC_DIFF_OUTPUT: i32 = 134;
    const IDC_BROWSE_DEST: i32 = 135;

    const IDC_SCHED_TIME: i32 = 140;
    const IDC_SCHED_INSTALL: i32 = 141;
    const IDC_SCHED_REMOVE: i32 = 142;
    const IDC_SCHED_STATUS: i32 = 143;
    const IDC_SCHED_RESULT: i32 = 144;

    const IDC_PROGRESS: i32 = 145;
    const IDC_DISKS: i32 = 170;
    const IDC_DISK_REFRESH: i32 = 171;
    const IDC_DISK_BACKUP: i32 = 172;
    const IDC_DISK_RESULT: i32 = 173;

    const CLIENT_W: i32 = 1080;
    const CLIENT_H: i32 = 700;
    const SIDEBAR_W: i32 = 220;
    const CONTENT_X: i32 = 244;
    const CONTENT_W: i32 = 812;

    const fn rgb(r: u32, g: u32, b: u32) -> COLORREF {
        r | (g << 8) | (b << 16)
    }
    const C_WHITE: COLORREF = rgb(255, 255, 255);
    const C_SIDEBAR: COLORREF = rgb(15, 23, 42);
    const C_SIDEBAR_SUBTEXT: COLORREF = rgb(148, 163, 184);
    const C_NAV_TEXT: COLORREF = rgb(203, 213, 225);
    const C_NAV_CIRCLE: COLORREF = rgb(30, 58, 95);
    const C_ACCENT: COLORREF = rgb(37, 99, 235);
    const C_ACCENT_PRESSED: COLORREF = rgb(29, 78, 216);
    const C_DISABLED: COLORREF = rgb(203, 213, 225);
    const C_DISABLED_TEXT: COLORREF = rgb(148, 163, 184);

    static BUSY: AtomicBool = AtomicBool::new(false);

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum Page {
        Connect,
        Backup,
        Restore,
        Compare,
        Disk,
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum AuthMethod {
        ConfigFile,
        UrlLogin,
    }

    impl Page {
        fn index(self) -> usize {
            match self {
                Page::Connect => 0,
                Page::Backup => 1,
                Page::Restore => 2,
                Page::Compare => 3,
                Page::Disk => 4,
            }
        }
        fn title(self) -> (&'static str, &'static str) {
            match self {
                Page::Connect => (
                    "Connect to your backup server",
                    "Load the agent configuration file to get started.",
                ),
                Page::Backup => (
                    "Back up your files",
                    "Choose a job and create a new recovery point on the server.",
                ),
                Page::Restore => (
                    "Restore your files",
                    "Pick a recovery point, choose what you need, and restore it safely.",
                ),
                Page::Compare => (
                    "Compare two versions",
                    "Tick two recovery points and choose a text file to see what changed.",
                ),
                Page::Disk => (
                    "Back up a whole disk",
                    "Capture a Windows physical disk as a raw disk image for Live Recovery restore.",
                ),
            }
        }
    }

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    struct Fonts {
        normal: HFONT,
        bold: HFONT,
        section: HFONT,
        title: HFONT,
        subtitle: HFONT,
        button: HFONT,
        mono: HFONT,
        brand: HFONT,
        nav: HFONT,
        nav_num: HFONT,
    }

    impl Drop for Fonts {
        fn drop(&mut self) {
            for font in [
                self.normal,
                self.bold,
                self.section,
                self.title,
                self.subtitle,
                self.button,
                self.mono,
                self.brand,
                self.nav,
                self.nav_num,
            ] {
                if !font.is_null() {
                    unsafe {
                        DeleteObject(font as HGDIOBJ);
                    }
                }
            }
        }
    }

    struct BrowseFile {
        kind: String,
        path: String,
        size: String,
    }

    struct AppUi {
        hwnd: HWND,
        title_label: HWND,
        subtitle_label: HWND,
        status_label: HWND,
        nav_buttons: [HWND; 5],
        page: Page,
        page_controls: [Vec<HWND>; 5],
        config_edit: HWND,
        connect_status_edit: HWND,
        continue_button: HWND,
        auth_method: AuthMethod,
        auth_file_radio: HWND,
        auth_url_radio: HWND,
        url_edit: HWND,
        login_edit: HWND,
        password_edit: HWND,
        ca_edit: HWND,
        job_name_edit: HWND,
        job_folder_edit: HWND,
        schedule_time_edit: HWND,
        schedule_result_edit: HWND,
        config_path: Option<PathBuf>,
        file_panel: Vec<HWND>,
        url_panel: Vec<HWND>,
        jobs_list: HWND,
        last_run_edit: HWND,
        log_edit: HWND,
        restore_snapshot_list: HWND,
        restore_path_edit: HWND,
        restore_files_list: HWND,
        restore_dest_edit: HWND,
        restore_overwrite_check: HWND,
        restore_result_edit: HWND,
        compare_snapshot_list: HWND,
        compare_path_edit: HWND,
        compare_diff_edit: HWND,
        disk_list: HWND,
        disk_result_edit: HWND,
        physical_disks: Vec<PhysicalDiskInfo>,
        config: Option<AgentConfig>,
        jobs: Vec<String>,
        snapshots: Vec<SnapshotSummary>,
        browse_files: Vec<BrowseFile>,
        fonts: Fonts,
    }

    unsafe fn make_font(height: i32, weight: u32, face: &str) -> HFONT {
        let face_w = wide(face);
        CreateFontW(
            height,
            0,
            0,
            0,
            weight as i32,
            0,
            0,
            0,
            1,
            0,
            0,
            5,
            0,
            face_w.as_ptr(),
        )
    }

    unsafe fn apply_font(control: HWND, font: HFONT) {
        SendMessageW(control, WM_SETFONT, font as usize, 1);
    }

    #[allow(clippy::too_many_arguments)]
    unsafe fn create_control(
        parent: HWND,
        class: &str,
        text: &str,
        style: u32,
        ex_style: u32,
        x: i32,
        y: i32,
        w: i32,
        h: i32,
        id: i32,
        font: HFONT,
    ) -> HWND {
        let class_w = wide(class);
        let text_w = wide(text);
        let instance = GetModuleHandleW(std::ptr::null());
        let control = CreateWindowExW(
            ex_style,
            class_w.as_ptr(),
            text_w.as_ptr(),
            WS_CHILD | style,
            x,
            y,
            w,
            h,
            parent,
            id as usize as HMENU,
            instance,
            std::ptr::null(),
        );
        if !font.is_null() {
            apply_font(control, font);
        }
        control
    }

    unsafe fn read_text(hwnd: HWND) -> String {
        let len = GetWindowTextLengthW(hwnd);
        if len <= 0 {
            return String::new();
        }
        let mut buf = vec![0u16; len as usize + 1];
        let copied = GetWindowTextW(hwnd, buf.as_mut_ptr(), buf.len() as i32);
        String::from_utf16_lossy(&buf[..copied.max(0) as usize])
    }

    unsafe fn set_text(hwnd: HWND, text: &str) {
        let w = wide(text);
        SetWindowTextW(hwnd, w.as_ptr());
    }

    unsafe fn append_text(hwnd: HWND, text: &str) {
        if text.is_empty() {
            return;
        }
        let w = wide(text);
        SendMessageW(hwnd, EM_SETSEL, usize::MAX, -1);
        SendMessageW(hwnd, EM_REPLACESEL, 0, w.as_ptr() as isize);
    }

    unsafe fn pick_folder(hwnd: HWND, title: &str) -> Option<String> {
        let title_w = wide(title);
        let mut display = vec![0u16; 260];
        let bi = BROWSEINFOW {
            hwndOwner: hwnd,
            pidlRoot: std::ptr::null_mut(),
            pszDisplayName: display.as_mut_ptr(),
            lpszTitle: title_w.as_ptr(),
            ulFlags: BIF_RETURNONLYFSDIRS | BIF_NEWDIALOGSTYLE,
            lpfn: None,
            lParam: 0,
            iImage: 0,
        };
        let pidl = SHBrowseForFolderW(&bi);
        if pidl.is_null() {
            return None;
        }
        let mut path = vec![0u16; 1024];
        let ok = SHGetPathFromIDListW(pidl, path.as_mut_ptr());
        ILFree(pidl);
        if ok == 0 {
            return None;
        }
        let len = path.iter().position(|&c| c == 0).unwrap_or(path.len());
        Some(String::from_utf16_lossy(&path[..len]))
    }

    unsafe fn set_busy_progress(hwnd: HWND, active: bool) {
        let progress = GetDlgItem(hwnd, IDC_PROGRESS);
        if progress.is_null() {
            return;
        }
        SendMessageW(
            progress,
            windows_sys::Win32::UI::Controls::PBM_SETMARQUEE,
            usize::from(active),
            0,
        );
        ShowWindow(progress, if active { SW_SHOW } else { SW_HIDE });
    }

    fn post_log(hwnd_addr: usize, text: String) {
        if text.is_empty() {
            return;
        }
        let text = if text.ends_with('\n') {
            text
        } else {
            format!("{text}\r\n")
        };
        let w = wide(&text.replace("\r\n", "\n").replace('\n', "\r\n"));
        unsafe {
            SendMessageW(hwnd_addr as HWND, WM_APP_LOG, 0, w.as_ptr() as isize);
        }
    }

    unsafe fn set_status(status_label: HWND, text: &str) {
        if !status_label.is_null() {
            set_text(status_label, text);
        }
    }

    fn lparam_text(lparam: LPARAM) -> String {
        if lparam == 0 {
            return String::new();
        }
        unsafe {
            let ptr = lparam as *const u16;
            let mut len = 0usize;
            while *ptr.add(len) != 0 {
                len += 1;
            }
            String::from_utf16_lossy(std::slice::from_raw_parts(ptr, len))
        }
    }

    // ------------------------------------------------------------------
    // Sidebar and owner-drawn controls
    // ------------------------------------------------------------------

    unsafe fn paint_main(hwnd: HWND) {
        let mut ps: PAINTSTRUCT = std::mem::zeroed();
        let hdc = BeginPaint(hwnd, &mut ps);
        let white = CreateSolidBrush(C_WHITE);
        let full = RECT {
            left: 0,
            top: 0,
            right: CLIENT_W,
            bottom: CLIENT_H,
        };
        FillRect(hdc, &full, white);
        DeleteObject(white as HGDIOBJ);

        let navy = CreateSolidBrush(C_SIDEBAR);
        let side = RECT {
            left: 0,
            top: 0,
            right: SIDEBAR_W,
            bottom: CLIENT_H,
        };
        FillRect(hdc, &side, navy);
        DeleteObject(navy as HGDIOBJ);

        let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut AppUi;
        if !ptr.is_null() {
            let ui = &*ptr;
            SetBkMode(hdc, TRANSPARENT as i32);

            SelectObject(hdc, ui.fonts.brand);
            SetTextColor(hdc, C_WHITE);
            let brand = wide("IronVault");
            let mut brand_rect = RECT {
                left: 20,
                top: 24,
                right: SIDEBAR_W - 16,
                bottom: 58,
            };
            DrawTextW(
                hdc,
                brand.as_ptr(),
                -1,
                &mut brand_rect,
                DT_LEFT | DT_SINGLELINE | DT_VCENTER,
            );

            SelectObject(hdc, ui.fonts.subtitle);
            SetTextColor(hdc, C_SIDEBAR_SUBTEXT);
            let sub = wide("Backup & Recovery");
            let mut sub_rect = RECT {
                left: 22,
                top: 58,
                right: SIDEBAR_W - 16,
                bottom: 80,
            };
            DrawTextW(
                hdc,
                sub.as_ptr(),
                -1,
                &mut sub_rect,
                DT_LEFT | DT_SINGLELINE | DT_VCENTER,
            );

            let mut ai_rect = RECT {
                left: 22,
                top: CLIENT_H - 78,
                right: SIDEBAR_W - 16,
                bottom: CLIENT_H - 52,
            };
            let ai_note = wide("AI-assisted development");
            DrawTextW(
                hdc,
                ai_note.as_ptr(),
                -1,
                &mut ai_rect,
                DT_LEFT | DT_SINGLELINE | DT_VCENTER,
            );

            let mut foot_rect = RECT {
                left: 22,
                top: CLIENT_H - 42,
                right: SIDEBAR_W - 16,
                bottom: CLIENT_H - 20,
            };
            let foot = wide("Local agent console  v0.1");
            DrawTextW(
                hdc,
                foot.as_ptr(),
                -1,
                &mut foot_rect,
                DT_LEFT | DT_SINGLELINE | DT_VCENTER,
            );
        }
        EndPaint(hwnd, &ps);
    }

    unsafe fn fill_round_rect(hdc: HDC, rect: &RECT, color: COLORREF, radius: i32) {
        let brush = CreateSolidBrush(color);
        let old_brush = SelectObject(hdc, brush as HGDIOBJ);
        let old_pen = SelectObject(hdc, GetStockObject(NULL_PEN) as HGDIOBJ);
        RoundRect(
            hdc,
            rect.left,
            rect.top,
            rect.right,
            rect.bottom,
            radius,
            radius,
        );
        SelectObject(hdc, old_pen);
        SelectObject(hdc, old_brush);
        DeleteObject(brush as HGDIOBJ);
    }

    unsafe fn draw_centered_text(
        hdc: HDC,
        font: HFONT,
        text: &str,
        rect: &RECT,
        color: COLORREF,
        flags: u32,
    ) {
        let old_font = SelectObject(hdc, font as HGDIOBJ);
        SetBkMode(hdc, TRANSPARENT as i32);
        SetTextColor(hdc, color);
        let w = wide(text);
        let mut r = *rect;
        DrawTextW(hdc, w.as_ptr(), -1, &mut r, flags);
        SelectObject(hdc, old_font);
    }

    unsafe fn draw_item(ui: &AppUi, dis: &DRAWITEMSTRUCT) {
        let id = dis.CtlID as i32;
        let hdc = dis.hDC;
        let mut label_w = [0u16; 64];
        let len = GetWindowTextW(dis.hwndItem, label_w.as_mut_ptr(), label_w.len() as i32);
        let label = String::from_utf16_lossy(&label_w[..len.max(0) as usize]);

        let nav_page = match id {
            IDC_NAV_CONNECT => Some(Page::Connect),
            IDC_NAV_BACKUP => Some(Page::Backup),
            IDC_NAV_RESTORE => Some(Page::Restore),
            IDC_NAV_COMPARE => Some(Page::Compare),
            IDC_NAV_DISK => Some(Page::Disk),
            _ => None,
        };
        if let Some(page) = nav_page {
            let background = CreateSolidBrush(C_SIDEBAR);
            FillRect(hdc, &dis.rcItem, background);
            DeleteObject(background as HGDIOBJ);

            let active = ui.page == page;
            if active {
                let mut pill = dis.rcItem;
                pill.left += 10;
                pill.right -= 10;
                pill.top += 5;
                pill.bottom -= 5;
                let pressed = (dis.itemState & ODS_SELECTED) != 0;
                fill_round_rect(
                    hdc,
                    &pill,
                    if pressed { C_ACCENT_PRESSED } else { C_ACCENT },
                    12,
                );
            }

            let center_y = (dis.rcItem.top + dis.rcItem.bottom) / 2;
            let circle_left = 26;
            let circle_rect = RECT {
                left: circle_left,
                top: center_y - 14,
                right: circle_left + 28,
                bottom: center_y + 14,
            };
            let circle_brush = CreateSolidBrush(if active { C_WHITE } else { C_NAV_CIRCLE });
            let old_brush = SelectObject(hdc, circle_brush as HGDIOBJ);
            let old_pen = SelectObject(hdc, GetStockObject(NULL_PEN) as HGDIOBJ);
            Ellipse(
                hdc,
                circle_rect.left,
                circle_rect.top,
                circle_rect.right,
                circle_rect.bottom,
            );
            SelectObject(hdc, old_pen);
            SelectObject(hdc, old_brush);
            DeleteObject(circle_brush as HGDIOBJ);

            draw_centered_text(
                hdc,
                ui.fonts.nav_num,
                &(page.index() + 1).to_string(),
                &circle_rect,
                if active { C_ACCENT } else { C_WHITE },
                DT_CENTER | DT_VCENTER | DT_SINGLELINE,
            );
            let text_rect = RECT {
                left: 68,
                top: dis.rcItem.top,
                right: dis.rcItem.right - 12,
                bottom: dis.rcItem.bottom,
            };
            draw_centered_text(
                hdc,
                ui.fonts.nav,
                &label,
                &text_rect,
                if active { C_WHITE } else { C_NAV_TEXT },
                DT_LEFT | DT_VCENTER | DT_SINGLELINE,
            );
            return;
        }

        // Primary accent buttons.
        let white = CreateSolidBrush(C_WHITE);
        FillRect(hdc, &dis.rcItem, white);
        DeleteObject(white as HGDIOBJ);
        let disabled = (dis.itemState & ODS_DISABLED) != 0;
        let pressed = (dis.itemState & ODS_SELECTED) != 0;
        let color = if disabled {
            C_DISABLED
        } else if pressed {
            C_ACCENT_PRESSED
        } else {
            C_ACCENT
        };
        let mut rect = dis.rcItem;
        rect.left += 1;
        rect.top += 1;
        rect.right -= 1;
        rect.bottom -= 1;
        fill_round_rect(hdc, &rect, color, 12);
        draw_centered_text(
            hdc,
            ui.fonts.button,
            &label,
            &dis.rcItem,
            if disabled { C_DISABLED_TEXT } else { C_WHITE },
            DT_CENTER | DT_VCENTER | DT_SINGLELINE,
        );
    }

    // ------------------------------------------------------------------
    // Shared state updates, history, and page management
    // ------------------------------------------------------------------

    struct HistoryPayload {
        snapshots: Option<Vec<SnapshotSummary>>,
        message: String,
    }

    unsafe fn populate_snapshots(list: HWND, snapshots: &[SnapshotSummary], select_first: bool) {
        SendMessageW(list, LVM_DELETEALLITEMS, 0, 0);
        for (row, snap) in snapshots.iter().enumerate() {
            let mut cell0 = wide(&snap.snapshot_id);
            let mut item = LVITEMW {
                mask: LVIF_TEXT,
                iItem: row as i32,
                iSubItem: 0,
                state: 0,
                stateMask: 0,
                pszText: cell0.as_mut_ptr(),
                cchTextMax: 0,
                iImage: 0,
                lParam: 0,
                iIndent: 0,
                iGroupId: 0,
                cColumns: 0,
                puColumns: std::ptr::null_mut(),
                piColFmt: std::ptr::null_mut(),
                iGroup: 0,
            };
            SendMessageW(list, LVM_INSERTITEMW, 0, &mut item as *mut LVITEMW as isize);
            let _ = &mut cell0;
            let created = snap
                .created_at
                .chars()
                .take(19)
                .collect::<String>()
                .replace('T', " ");
            let cells = [
                created,
                snap.job.clone(),
                snap.status.as_str().to_string(),
                snap.file_count.to_string(),
                snap.total_bytes.to_string(),
            ];
            for (offset, value) in cells.iter().enumerate() {
                let mut w = wide(value);
                let mut sub = LVITEMW {
                    mask: 0,
                    iItem: row as i32,
                    iSubItem: (offset + 1) as i32,
                    state: 0,
                    stateMask: 0,
                    pszText: w.as_mut_ptr(),
                    cchTextMax: 0,
                    iImage: 0,
                    lParam: 0,
                    iIndent: 0,
                    iGroupId: 0,
                    cColumns: 0,
                    puColumns: std::ptr::null_mut(),
                    piColFmt: std::ptr::null_mut(),
                    iGroup: 0,
                };
                SendMessageW(
                    list,
                    LVM_SETITEMTEXTW,
                    row,
                    &mut sub as *mut LVITEMW as isize,
                );
                let _ = &mut w;
            }
        }
        if select_first && !snapshots.is_empty() {
            let mut state = LVITEMW {
                mask: LVIF_STATE,
                iItem: 0,
                iSubItem: 0,
                state: LVIS_SELECTED | LVIS_FOCUSED,
                stateMask: LVIS_SELECTED | LVIS_FOCUSED,
                pszText: std::ptr::null_mut(),
                cchTextMax: 0,
                iImage: 0,
                lParam: 0,
                iIndent: 0,
                iGroupId: 0,
                cColumns: 0,
                puColumns: std::ptr::null_mut(),
                piColFmt: std::ptr::null_mut(),
                iGroup: 0,
            };
            SendMessageW(
                list,
                LVM_SETITEMSTATE,
                0,
                &mut state as *mut LVITEMW as isize,
            );
        }
    }

    unsafe fn setup_list_columns(list: HWND, columns: &[(&str, i32)]) {
        for (idx, (title, width)) in columns.iter().enumerate() {
            let mut title_w = wide(title);
            let mut col = LVCOLUMNW {
                mask: LVCF_TEXT | LVCF_WIDTH | LVCF_SUBITEM | LVCF_FMT,
                fmt: 0,
                cx: *width,
                pszText: title_w.as_mut_ptr(),
                cchTextMax: 0,
                iSubItem: idx as i32,
                iImage: 0,
                iOrder: 0,
                cxMin: 0,
                cxDefault: 0,
                cxIdeal: 0,
            };
            SendMessageW(
                list,
                LVM_INSERTCOLUMNW,
                idx,
                &mut col as *mut LVCOLUMNW as isize,
            );
            let _ = &mut title_w;
        }
    }

    unsafe fn make_list_view(
        hwnd: HWND,
        id: i32,
        x: i32,
        y: i32,
        w: i32,
        h: i32,
        font: HFONT,
        checkboxes: bool,
        columns: &[(&str, i32)],
    ) -> HWND {
        let list = create_control(
            hwnd,
            "SysListView32",
            "",
            (WS_BORDER
                | WS_TABSTOP
                | (LVS_REPORT as u32)
                | (LVS_SHOWSELALWAYS as u32)
                | (LVS_SINGLESEL as u32)) as u32,
            0,
            x,
            y,
            w,
            h,
            id,
            font,
        );
        let mut ex_style = LVS_EX_FULLROWSELECT | LVS_EX_DOUBLEBUFFER | LVS_EX_INFOTIP;
        if checkboxes {
            ex_style |= LVS_EX_CHECKBOXES;
        }
        SendMessageW(
            list,
            LVM_SETEXTENDEDLISTVIEWSTYLE,
            ex_style as usize,
            ex_style as isize,
        );
        setup_list_columns(list, columns);
        list
    }

    unsafe fn selected_row(list: HWND) -> Option<usize> {
        let idx = SendMessageW(list, LVM_GETNEXTITEM, usize::MAX, LVNI_SELECTED as isize);
        if idx < 0 {
            None
        } else {
            Some(idx as usize)
        }
    }

    unsafe fn checked_rows(list: HWND, count: usize) -> Vec<usize> {
        let mut result = Vec::new();
        for i in 0..count {
            let state =
                SendMessageW(list, LVM_GETITEMSTATE, i, LVIS_STATEIMAGEMASK as isize) as u32;
            if (state & 0xF000) == 0x2000 {
                result.push(i);
            }
        }
        result
    }

    unsafe fn populate_jobs(ui: &AppUi, jobs: &[String]) {
        SendMessageW(ui.jobs_list, LB_RESETCONTENT, 0, 0);
        for job in jobs {
            let w = wide(job);
            SendMessageW(ui.jobs_list, LB_ADDSTRING, 0, w.as_ptr() as isize);
        }
        if !jobs.is_empty() {
            SendMessageW(ui.jobs_list, LB_SETCURSEL, 0, 0);
        }
    }

    unsafe fn populate_files(ui: &AppUi, files: &[BrowseFile]) {
        let list = ui.restore_files_list;
        SendMessageW(list, LVM_DELETEALLITEMS, 0, 0);
        for (row, file) in files.iter().enumerate() {
            let mut cell0 = wide(&file.kind);
            let mut item = LVITEMW {
                mask: LVIF_TEXT,
                iItem: row as i32,
                iSubItem: 0,
                state: 0,
                stateMask: 0,
                pszText: cell0.as_mut_ptr(),
                cchTextMax: 0,
                iImage: 0,
                lParam: 0,
                iIndent: 0,
                iGroupId: 0,
                cColumns: 0,
                puColumns: std::ptr::null_mut(),
                piColFmt: std::ptr::null_mut(),
                iGroup: 0,
            };
            SendMessageW(list, LVM_INSERTITEMW, 0, &mut item as *mut LVITEMW as isize);
            let _ = &mut cell0;
            let cells = [file.path.clone(), file.size.clone()];
            for (offset, value) in cells.iter().enumerate() {
                let mut w = wide(value);
                let mut sub = LVITEMW {
                    mask: 0,
                    iItem: row as i32,
                    iSubItem: (offset + 1) as i32,
                    state: 0,
                    stateMask: 0,
                    pszText: w.as_mut_ptr(),
                    cchTextMax: 0,
                    iImage: 0,
                    lParam: 0,
                    iIndent: 0,
                    iGroupId: 0,
                    cColumns: 0,
                    puColumns: std::ptr::null_mut(),
                    piColFmt: std::ptr::null_mut(),
                    iGroup: 0,
                };
                SendMessageW(
                    list,
                    LVM_SETITEMTEXTW,
                    row,
                    &mut sub as *mut LVITEMW as isize,
                );
                let _ = &mut w;
            }
        }
    }

    unsafe fn refresh_last_run(ui: &AppUi) {
        let Some(config) = &ui.config else {
            set_text(ui.last_run_edit, "No configuration loaded.");
            return;
        };
        let latest = latest_reports(&config.agent.state_dir);
        if latest.is_empty() {
            set_text(ui.last_run_edit, "No backup runs recorded yet.");
            return;
        }
        let mut text = String::new();
        for (job, report) in latest {
            let finished = report
                .finished_at
                .chars()
                .take(19)
                .collect::<String>()
                .replace('T', " ");
            text.push_str(&format!("{}  -  {}\r\n", job, report.status.as_str()));
            text.push_str(&format!("  {}\r\n", finished));
            if let Some(sid) = &report.snapshot_id {
                text.push_str(&format!("  {}\r\n", sid));
            }
            let stats = report.stats.as_ref();
            text.push_str(&format!(
                "  files: {}  errors: {}\r\n",
                stats.map(|s| s.files).unwrap_or(0),
                report.errors.len() + usize::from(report.error.is_some())
            ));
            if let Some(err) = &report.error {
                text.push_str(&format!("  error: {err}\r\n"));
            }
            text.push_str("\r\n");
        }
        set_text(ui.last_run_edit, text.trim_end());
    }

    unsafe fn connect_status_text(
        config: &AgentConfig,
        snapshots: Option<&[SnapshotSummary]>,
        error: Option<&str>,
        method: AuthMethod,
    ) -> String {
        let job_names: Vec<&str> = config.jobs.iter().map(|j| j.name.as_str()).collect();
        let mut text = String::new();
        text.push_str(match method {
            AuthMethod::ConfigFile => "Method: Configuration file\r\n",
            AuthMethod::UrlLogin => "Method: Server URL + login & password\r\n",
        });
        text.push_str(&format!("Agent: {}\r\n", config.agent.id));
        text.push_str(&format!("Server: {}\r\n", config.agent.server_url));
        if job_names.is_empty() {
            text.push_str("Jobs: (none - Restore and Compare only)\r\n");
        } else {
            text.push_str(&format!("Jobs: {}\r\n", job_names.join(", ")));
        }
        if let Some(ca) = &config.agent.ca_cert {
            text.push_str(&format!("CA certificate: {}\r\n", ca.display()));
        }
        text.push_str(&format!(
            "Local state: {}\r\n",
            config.agent.state_dir.display()
        ));
        if let Some(err) = error {
            text.push_str(&format!("\r\nConnection failed:\r\n{err}"));
        } else if let Some(snaps) = snapshots {
            text.push_str(&format!(
                "\r\nConnected successfully. {} recovery point(s) available.",
                snaps.len()
            ));
        } else {
            text.push_str("\r\nSigned in. Checking server connection...");
        }
        text
    }

    unsafe fn update_connect_status(
        ui: &AppUi,
        snapshots: Option<&[SnapshotSummary]>,
        error: Option<&str>,
    ) {
        if let Some(config) = &ui.config {
            set_text(
                ui.connect_status_edit,
                &connect_status_text(config, snapshots, error, ui.auth_method),
            );
        }
    }

    fn default_state_dir() -> PathBuf {
        if let Ok(local) = std::env::var("LOCALAPPDATA") {
            return PathBuf::from(local).join("IronVault").join("state");
        }
        if let Ok(appdata) = std::env::var("APPDATA") {
            return PathBuf::from(appdata).join("IronVault").join("state");
        }
        std::env::temp_dir().join("IronVault").join("state")
    }

    unsafe fn apply_auth_method(ui: &AppUi, method: AuthMethod) {
        SendMessageW(
            ui.auth_file_radio,
            BM_SETCHECK,
            if method == AuthMethod::ConfigFile {
                BST_CHECKED
            } else {
                0
            },
            0,
        );
        SendMessageW(
            ui.auth_url_radio,
            BM_SETCHECK,
            if method == AuthMethod::UrlLogin {
                BST_CHECKED
            } else {
                0
            },
            0,
        );
        if ui.page != Page::Connect {
            return;
        }
        let show_file = method == AuthMethod::ConfigFile;
        for ctrl in &ui.file_panel {
            ShowWindow(*ctrl, if show_file { SW_SHOW } else { SW_HIDE });
        }
        for ctrl in &ui.url_panel {
            ShowWindow(*ctrl, if !show_file { SW_SHOW } else { SW_HIDE });
        }
    }

    unsafe fn switch_auth_method(ui: &mut AppUi, method: AuthMethod) {
        ui.auth_method = method;
        apply_auth_method(ui, method);
    }

    unsafe fn clear_signed_in(ui: &mut AppUi) {
        ui.config = None;
        ui.config_path = None;
        ui.jobs.clear();
        populate_jobs(ui, &[]);
        set_text(ui.last_run_edit, "No configuration loaded.");
        EnableWindow(ui.continue_button, 0);
        InvalidateRect(ui.continue_button, std::ptr::null(), 1);
    }

    struct SignInPayload {
        result: Result<AgentConfig, String>,
    }

    unsafe fn sign_in_with_login(ui: &mut AppUi) {
        let server_url = read_text(ui.url_edit).trim().to_string();
        let login = read_text(ui.login_edit).trim().to_string();
        let password = read_text(ui.password_edit);
        let ca_text = read_text(ui.ca_edit).trim().to_string();
        let job_name = read_text(ui.job_name_edit).trim().to_string();
        let job_folder = read_text(ui.job_folder_edit).trim().to_string();

        let show_error = |ui: &mut AppUi, message: String| {
            clear_signed_in(ui);
            set_text(ui.connect_status_edit, &message);
            set_status(ui.status_label, "Sign in failed");
        };

        if !server_url.starts_with("https://") {
            show_error(
                ui,
                "Could not sign in:\r\nServer URL must start with https://".to_string(),
            );
            return;
        }
        if login.is_empty() {
            show_error(ui, "Could not sign in:\r\nLogin is required.".to_string());
            return;
        }
        if login.contains(':') {
            show_error(
                ui,
                "Could not sign in:\r\nLogin must not contain ':'.".to_string(),
            );
            return;
        }
        if password.is_empty() {
            show_error(
                ui,
                "Could not sign in:\r\nPassword is required.".to_string(),
            );
            return;
        }
        let ca_cert = if ca_text.is_empty() {
            None
        } else {
            let path = PathBuf::from(ca_text);
            if !path.is_file() {
                show_error(
                    ui,
                    format!(
                        "Could not sign in:\r\nCA certificate file was not found: {}",
                        path.display()
                    ),
                );
                return;
            }
            Some(path)
        };
        if !job_folder.is_empty() && !PathBuf::from(&job_folder).is_absolute() {
            show_error(
                ui,
                format!(
                    "Could not sign in:\r\nBackup folder must be an absolute path: {job_folder}"
                ),
            );
            return;
        }
        let hwnd_addr = ui.hwnd as usize;
        if BUSY.swap(true, Ordering::SeqCst) {
            set_text(
                ui.connect_status_edit,
                "Another operation is still running. Please wait and try again.",
            );
            return;
        }
        set_text(
            ui.connect_status_edit,
            "Signing in... verifying server URL, login and password.",
        );
        set_status(ui.status_label, "Signing in...");
        set_busy_progress(ui.hwnd, true);
        std::thread::spawn(move || {
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(
                || -> Result<AgentConfig, String> {
                    let client = RemoteClient::connect_basic(
                        &server_url,
                        ca_cert.as_deref(),
                        &login,
                        &password,
                    )
                    .map_err(|e| format!("Could not connect: {e:#}"))?;
                    let who = client
                        .whoami()
                        .map_err(|e| format!("Login failed: {e:#}"))?;
                    let mut jobs = Vec::new();
                    if !job_folder.is_empty() {
                        let name = if job_name.is_empty() {
                            "default".to_string()
                        } else {
                            job_name.clone()
                        };
                        jobs.push(JobConfig {
                            name,
                            paths: vec![PathBuf::from(job_folder)],
                            exclude: Vec::new(),
                            use_vss: false,
                            pre_backup: Vec::new(),
                            post_backup: Vec::new(),
                            filesystem_snapshot: Default::default(),
                            snapshot_temp_dir: None,
                            snapshot_size: None,
                        });
                    }
                    let config = AgentConfig {
                        config_version: 1,
                        agent: AgentSettings {
                            id: who.agent_id,
                            server_url,
                            ca_cert,
                            token: None,
                            token_file: None,
                            login: Some(login),
                            password: Some(Secret::new(password)),
                            password_file: None,
                            bandwidth_limit_kib_per_sec: None,
                            client_cert_file: None,
                            client_key_file: None,
                            state_dir: default_state_dir(),
                        },
                        jobs,
                    };
                    config
                        .validate()
                        .map_err(|e| format!("Could not sign in: {e}"))?;
                    Ok(config)
                },
            ))
            .unwrap_or_else(|_| Err("Sign in failed unexpectedly.".to_string()));
            BUSY.store(false, Ordering::SeqCst);
            let payload = Box::new(SignInPayload { result });
            SendMessageW(
                hwnd_addr as HWND,
                WM_APP_SIGNED_IN,
                0,
                Box::into_raw(payload) as isize,
            );
        });
    }

    unsafe fn idle_status(ui: &AppUi) {
        match &ui.config {
            Some(config) => set_status(
                ui.status_label,
                &format!(
                    "Ready  |  Agent '{}'  |  {}  |  {} job(s)",
                    config.agent.id,
                    config.agent.server_url,
                    config.jobs.len()
                ),
            ),
            None => set_status(ui.status_label, "Ready  |  No configuration loaded"),
        }
    }

    unsafe fn show_page(ui: &mut AppUi, page: Page) {
        for (idx, controls) in ui.page_controls.iter().enumerate() {
            let show = idx == page.index();
            for ctrl in controls {
                ShowWindow(*ctrl, if show { SW_SHOW } else { SW_HIDE });
            }
        }
        ui.page = page;
        let (title, subtitle) = page.title();
        set_text(ui.title_label, title);
        set_text(ui.subtitle_label, subtitle);
        for nav in ui.nav_buttons {
            InvalidateRect(nav, std::ptr::null(), 1);
        }
        if page == Page::Backup {
            refresh_last_run(ui);
        }
        if page == Page::Disk {
            trigger_disks(ui);
        }
        if page == Page::Connect {
            apply_auth_method(ui, ui.auth_method);
        }
        InvalidateRect(ui.hwnd, std::ptr::null(), 1);
    }

    // ------------------------------------------------------------------
    // Background operations
    // ------------------------------------------------------------------

    struct DisksPayload {
        disks: Option<Vec<PhysicalDiskInfo>>,
        message: String,
    }

    unsafe fn trigger_disks(ui: &mut AppUi) {
        let hwnd_addr = ui.hwnd as usize;
        spawn_operation(
            ui.hwnd,
            ui.status_label,
            "listing physical disks",
            None,
            RT_LOG,
            move || {
                match list_physical_disks() {
                    Ok(disks) => {
                        let message = format!(
                            "{} physical disk(s) found. Select one and click Backup Whole Disk.",
                            disks.len()
                        );
                        let payload = Box::new(DisksPayload {
                            disks: Some(disks),
                            message,
                        });
                        SendMessageW(
                            hwnd_addr as HWND,
                            WM_APP_DISKS,
                            0,
                            Box::into_raw(payload) as isize,
                        );
                    }
                    Err(e) => {
                        let payload = Box::new(DisksPayload {
                            disks: None,
                            message: format!("Disk enumeration failed: {e:#}"),
                        });
                        SendMessageW(
                            hwnd_addr as HWND,
                            WM_APP_DISKS,
                            0,
                            Box::into_raw(payload) as isize,
                        );
                    }
                }
                String::new()
            },
        );
    }

    unsafe fn trigger_history(ui: &AppUi) {
        let Some(config) = ui.config.clone() else {
            return;
        };
        let hwnd_addr = ui.hwnd as usize;
        spawn_operation(
            ui.hwnd,
            ui.status_label,
            "refreshing recovery points",
            None,
            RT_LOG,
            move || {
                let client = match RemoteClient::from_settings(&config.agent) {
                    Ok(c) => c,
                    Err(e) => {
                        let message = format!("failed to initialize client: {e:#}");
                        let payload = Box::new(HistoryPayload {
                            snapshots: None,
                            message,
                        });
                        SendMessageW(
                            hwnd_addr as HWND,
                            WM_APP_HISTORY,
                            0,
                            Box::into_raw(payload) as isize,
                        );
                        return String::new();
                    }
                };
                match list_history(&client, None) {
                    Ok(snapshots) => {
                        let mut message = format!("{} snapshot(s) available.\n", snapshots.len());
                        for s in &snapshots {
                            message.push_str(&format!(
                                "{}  {}  {}  {}  {} files  {} bytes\n",
                                s.snapshot_id,
                                s.created_at,
                                s.job,
                                s.status.as_str(),
                                s.file_count,
                                s.total_bytes
                            ));
                        }
                        let payload = Box::new(HistoryPayload {
                            snapshots: Some(snapshots),
                            message,
                        });
                        SendMessageW(
                            hwnd_addr as HWND,
                            WM_APP_HISTORY,
                            0,
                            Box::into_raw(payload) as isize,
                        );
                        String::new()
                    }
                    Err(e) => {
                        let message = format!("history failed: {e:#}");
                        let payload = Box::new(HistoryPayload {
                            snapshots: None,
                            message,
                        });
                        SendMessageW(
                            hwnd_addr as HWND,
                            WM_APP_HISTORY,
                            0,
                            Box::into_raw(payload) as isize,
                        );
                        String::new()
                    }
                }
            },
        );
    }

    unsafe fn spawn_operation<F>(
        hwnd: HWND,
        status_label: HWND,
        label: &str,
        done_msg: Option<u32>,
        result_target: usize,
        f: F,
    ) where
        F: FnOnce() -> String + Send + 'static,
    {
        let hwnd_addr = hwnd as usize;
        if BUSY.swap(true, Ordering::SeqCst) {
            post_log(hwnd_addr, "An operation is already running.".to_string());
            return;
        }
        post_log(hwnd_addr, format!("== {label} =="));
        set_status(status_label, &format!("Working: {label}..."));
        set_busy_progress(hwnd, true);
        std::thread::spawn(move || {
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(f))
                .unwrap_or_else(|_| "Operation failed unexpectedly.".to_string());
            if result_target == RT_LOG {
                post_log(hwnd_addr, result);
            } else if !result.is_empty() {
                let w = wide(&result.replace("\r\n", "\n").replace('\n', "\r\n"));
                SendMessageW(
                    hwnd_addr as HWND,
                    WM_APP_RESULT,
                    result_target,
                    w.as_ptr() as isize,
                );
            }
            BUSY.store(false, Ordering::SeqCst);
            set_busy_progress(hwnd_addr as HWND, false);
            SendMessageW(hwnd_addr as HWND, done_msg.unwrap_or(WM_APP_IDLE), 0, 0);
        });
    }

    fn format_report(report: &RunReport) -> String {
        let mut out = String::new();
        match report.status {
            RunStatus::Success | RunStatus::Partial => {
                let stats = report.stats.as_ref();
                out.push_str(&format!(
                    "job '{}': snapshot {} committed ({} files, {} dirs, {} symlinks, {} bytes, {} new blocks, {} reused blocks, {} errors)\n",
                    report.job,
                    report.snapshot_id.as_deref().unwrap_or("-"),
                    stats.map(|s| s.files).unwrap_or(0),
                    stats.map(|s| s.directories).unwrap_or(0),
                    stats.map(|s| s.symlinks).unwrap_or(0),
                    stats.map(|s| s.bytes).unwrap_or(0),
                    stats.map(|s| s.blocks_new).unwrap_or(0),
                    stats.map(|s| s.blocks_reused).unwrap_or(0),
                    report.errors.len()
                ));
                for err in &report.errors {
                    out.push_str(&format!("  error: {}: {}\n", err.path, err.message));
                }
            }
            RunStatus::Failure => {
                out.push_str(&format!(
                    "job '{}' failed: {}\n",
                    report.job,
                    report.error.as_deref().unwrap_or("unknown error")
                ));
            }
        }
        out
    }

    // ------------------------------------------------------------------
    // Event handling
    // ------------------------------------------------------------------

    unsafe fn load_config_into_ui(ui: &mut AppUi) -> bool {
        let path = PathBuf::from(read_text(ui.config_edit).trim());
        match load_agent_config(&path) {
            Ok(config) => {
                let jobs: Vec<String> = config.jobs.iter().map(|j| j.name.clone()).collect();
                populate_jobs(ui, &jobs);
                append_text(
                    ui.log_edit,
                    &format!(
                        "Loaded configuration for agent '{}' with {} job(s).\r\n",
                        config.agent.id,
                        jobs.len()
                    ),
                );
                ui.jobs = jobs;
                ui.config = Some(config);
                ui.config_path = Some(path);
                ui.auth_method = AuthMethod::ConfigFile;
                apply_auth_method(ui, AuthMethod::ConfigFile);
                refresh_last_run(ui);
                update_connect_status(ui, None, None);
                EnableWindow(ui.continue_button, 1);
                InvalidateRect(ui.continue_button, std::ptr::null(), 1);
                idle_status(ui);
                trigger_history(ui);
                true
            }
            Err(e) => {
                clear_signed_in(ui);
                set_text(
                    ui.connect_status_edit,
                    &format!("Could not load configuration:\r\n{e}"),
                );
                append_text(ui.log_edit, &format!("Configuration error: {e}\r\n"));
                set_status(ui.status_label, "Configuration error");
                false
            }
        }
    }

    unsafe fn selected_restore_snapshot(ui: &AppUi) -> Option<SnapshotSummary> {
        selected_row(ui.restore_snapshot_list).and_then(|idx| ui.snapshots.get(idx).cloned())
    }

    unsafe fn schedule_command(ui: &mut AppUi, mode: &str) {
        let Some(config) = ui.config.clone() else {
            set_text(ui.schedule_result_edit, "Load a configuration first.");
            return;
        };
        let idx = SendMessageW(ui.jobs_list, LB_GETCURSEL, 0, 0);
        let Some(job_name) = (if idx >= 0 {
            ui.jobs.get(idx as usize).cloned()
        } else {
            None
        }) else {
            set_text(
                ui.schedule_result_edit,
                "Select a backup job first, then install or inspect its schedule.",
            );
            return;
        };
        let agent_id = config.agent.id.clone();
        match mode {
            "install" => {
                let Some(config_path) = ui.config_path.clone() else {
                    set_text(
                        ui.schedule_result_edit,
                        "Scheduling requires a configuration file loaded from disk; URL sign-in has no config file to save the task against.",
                    );
                    return;
                };
                let daily_at = read_text(ui.schedule_time_edit).trim().to_string();
                spawn_operation(
                    ui.hwnd,
                    ui.status_label,
                    &format!("installing scheduled task for '{job_name}'"),
                    None,
                    RT_SCHEDULE,
                    move || {
                        let exe = match std::env::current_exe() {
                            Ok(p) => p,
                            Err(e) => return format!("Could not locate executable: {e}"),
                        };
                        match install_windows_task(
                            &agent_id,
                            &job_name,
                            &exe,
                            &config_path,
                            &daily_at,
                        ) {
                            Ok(out) => format!(
                                "Installed daily task for job '{job_name}' at {daily_at}.\n{}",
                                out.trim()
                            ),
                            Err(e) => format!("Install schedule failed: {e:#}"),
                        }
                    },
                );
            }
            "remove" => {
                spawn_operation(
                    ui.hwnd,
                    ui.status_label,
                    &format!("removing scheduled task for '{job_name}'"),
                    None,
                    RT_SCHEDULE,
                    move || match remove_windows_task(&agent_id, &job_name) {
                        Ok(out) => format!(
                            "Removed scheduled task for job '{job_name}'.\n{}",
                            out.trim()
                        ),
                        Err(e) => format!("Remove schedule failed: {e:#}"),
                    },
                );
            }
            _ => {
                spawn_operation(
                    ui.hwnd,
                    ui.status_label,
                    &format!("querying scheduled task for '{job_name}'"),
                    None,
                    RT_SCHEDULE,
                    move || match windows_task_status(&agent_id, &job_name) {
                        Ok(out) => format!(
                            "Scheduled task status for job '{job_name}':\n{}",
                            out.trim()
                        ),
                        Err(e) => format!("Task status failed: {e:#}"),
                    },
                );
            }
        }
    }

    unsafe fn handle_command(ui: &mut AppUi, id: i32, code: u32) {
        let nav_target = match id {
            IDC_NAV_CONNECT => Some(Page::Connect),
            IDC_NAV_BACKUP => Some(Page::Backup),
            IDC_NAV_RESTORE => Some(Page::Restore),
            IDC_NAV_COMPARE => Some(Page::Compare),
            IDC_NAV_DISK => Some(Page::Disk),
            _ => None,
        };
        if let Some(page) = nav_target {
            if page != Page::Connect && ui.config.is_none() {
                set_text(
                    ui.connect_status_edit,
                    "Please load a configuration file before using Backup, Restore, or Compare.",
                );
                show_page(ui, Page::Connect);
            } else {
                show_page(ui, page);
            }
            return;
        }
        if id < IDC_CONFIG || code != BN_CLICKED {
            return;
        }
        match id {
            IDC_AUTH_FILE => switch_auth_method(ui, AuthMethod::ConfigFile),
            IDC_AUTH_URL => switch_auth_method(ui, AuthMethod::UrlLogin),
            IDC_SIGN_IN => sign_in_with_login(ui),
            IDC_LOAD_CONFIG => {
                load_config_into_ui(ui);
            }
            IDC_CONTINUE => {
                if ui.config.is_some() {
                    show_page(ui, Page::Backup);
                } else {
                    set_text(
                        ui.connect_status_edit,
                        "Please load a configuration file first.",
                    );
                }
            }
            IDC_STATUS => {
                if ui.config.is_some() {
                    refresh_last_run(ui);
                    append_text(ui.log_edit, "Local run status refreshed.\r\n");
                }
            }
            IDC_CLEAR_LOG => set_text(ui.log_edit, ""),
            IDC_BROWSE_JOB_FOLDER => {
                if let Some(folder) = pick_folder(ui.hwnd, "Select backup folder") {
                    set_text(ui.job_folder_edit, &folder);
                }
            }
            IDC_BROWSE_DEST => {
                if let Some(folder) = pick_folder(ui.hwnd, "Select restore destination folder") {
                    set_text(ui.restore_dest_edit, &folder);
                }
            }
            IDC_SCHED_INSTALL => schedule_command(ui, "install"),
            IDC_SCHED_REMOVE => schedule_command(ui, "remove"),
            IDC_SCHED_STATUS => schedule_command(ui, "status"),
            IDC_DISK_REFRESH => trigger_disks(ui),
            IDC_DISK_BACKUP => {
                let Some(config) = ui.config.clone() else {
                    set_text(ui.disk_result_edit, "Load a configuration first.");
                    return;
                };
                let idx = SendMessageW(ui.disk_list, LB_GETCURSEL, 0, 0);
                let Some(disk) = (if idx >= 0 {
                    ui.physical_disks.get(idx as usize).cloned()
                } else {
                    None
                }) else {
                    set_text(ui.disk_result_edit, "Select a physical disk first.");
                    return;
                };
                let device = PathBuf::from(&disk.path);
                let disk_path = disk.path.clone();
                set_text(
                    ui.disk_result_edit,
                    &format!(
                        "Backing up whole disk {disk_path} (raw sectors). This can take a while..."
                    ),
                );
                spawn_operation(
                    ui.hwnd,
                    ui.status_label,
                    &format!("backing up whole disk {disk_path}"),
                    Some(WM_APP_BACKUP_DONE),
                    RT_DISK,
                    move || match RemoteClient::from_settings(&config.agent) {
                        Ok(client) => {
                            let report = run_disk_job(&config, &client, "disk", &[device]);
                            format_report(&report)
                        }
                        Err(e) => format!("failed to initialize client: {e:#}"),
                    },
                );
            }
            IDC_BACKUP => {
                let Some(config) = ui.config.clone() else {
                    return;
                };
                let idx = SendMessageW(ui.jobs_list, LB_GETCURSEL, 0, 0);
                let Some(job_name) = (if idx >= 0 {
                    ui.jobs.get(idx as usize).cloned()
                } else {
                    None
                }) else {
                    append_text(ui.log_edit, "Select a job first.\r\n");
                    return;
                };
                let Some(job) = config.job(&job_name).cloned() else {
                    append_text(ui.log_edit, "Selected job not found in configuration.\r\n");
                    return;
                };
                spawn_operation(
                    ui.hwnd,
                    ui.status_label,
                    &format!("backing up job '{job_name}'"),
                    Some(WM_APP_BACKUP_DONE),
                    RT_LOG,
                    move || match RemoteClient::from_settings(&config.agent) {
                        Ok(client) => format_report(&run_job(&config, &client, &job)),
                        Err(e) => format!("failed to initialize client: {e:#}"),
                    },
                );
            }
            IDC_RESTORE_REFRESH | IDC_COMPARE_REFRESH => trigger_history(ui),
            IDC_BROWSE => {
                let Some(config) = ui.config.clone() else {
                    return;
                };
                let Some(snapshot) = selected_restore_snapshot(ui) else {
                    set_text(ui.restore_result_edit, "Select a recovery point first.");
                    return;
                };
                let path = read_text(ui.restore_path_edit).trim().to_string();
                let hwnd_addr = ui.hwnd as usize;
                spawn_operation(
                    ui.hwnd,
                    ui.status_label,
                    "listing files in recovery point",
                    None,
                    RT_RESTORE,
                    move || {
                        let client = match RemoteClient::from_settings(&config.agent) {
                            Ok(c) => c,
                            Err(e) => return format!("Could not connect: {e:#}"),
                        };
                        let manifest = match client.get_manifest(&snapshot.snapshot_id) {
                            Ok(m) => m,
                            Err(e) => return format!("Browse failed: {e:#}"),
                        };
                        let prefix = if path.is_empty() {
                            None
                        } else {
                            Some(path.as_str())
                        };
                        match browse_entries(&manifest, prefix) {
                            Ok(entries) => {
                                let files: Vec<BrowseFile> = entries
                                    .iter()
                                    .map(|entry| match entry {
                                        Entry::File {
                                            path, size, blocks, ..
                                        } => BrowseFile {
                                            kind: "file".to_string(),
                                            path: path.clone(),
                                            size: format!("{} ({} blocks)", size, blocks.len()),
                                        },
                                        Entry::Dir { path, .. } => BrowseFile {
                                            kind: "dir".to_string(),
                                            path: path.clone(),
                                            size: "-".to_string(),
                                        },
                                        Entry::Symlink { path, target, .. } => BrowseFile {
                                            kind: "symlink".to_string(),
                                            path: path.clone(),
                                            size: format!("-> {target}"),
                                        },
                                        Entry::DiskImage {
                                            path, size, blocks, ..
                                        } => BrowseFile {
                                            kind: "disk".to_string(),
                                            path: path.clone(),
                                            size: format!(
                                                "{} ({} blocks) - restore with Live Recovery",
                                                size,
                                                blocks.len()
                                            ),
                                        },
                                    })
                                    .collect();
                                let message = format!(
                                    "Found {} item(s) in recovery point {}. Click a row to select its path, or type a path manually.",
                                    files.len(),
                                    snapshot.snapshot_id
                                );
                                let payload = Box::new(BrowsePayload { files, message });
                                SendMessageW(
                                    hwnd_addr as HWND,
                                    WM_APP_BROWSE,
                                    0,
                                    Box::into_raw(payload) as isize,
                                );
                                String::new()
                            }
                            Err(e) => format!("Browse failed: {e:#}"),
                        }
                    },
                );
            }
            IDC_RESTORE => {
                let Some(config) = ui.config.clone() else {
                    return;
                };
                let Some(snapshot) = selected_restore_snapshot(ui) else {
                    set_text(ui.restore_result_edit, "Select a recovery point first.");
                    return;
                };
                let mut path = read_text(ui.restore_path_edit).trim().to_string();
                if path.is_empty() {
                    if let Some(idx) = selected_row(ui.restore_files_list) {
                        if let Some(file) = ui.browse_files.get(idx) {
                            path = file.path.clone();
                        }
                    }
                }
                if path.is_empty() {
                    set_text(
                        ui.restore_result_edit,
                        "Choose a file or folder to restore (browse or type a snapshot path).",
                    );
                    return;
                }
                let dest = read_text(ui.restore_dest_edit).trim().to_string();
                let overwrite = SendMessageW(ui.restore_overwrite_check, BM_GETCHECK, 0, 0) != 0;
                let target = if dest.is_empty() {
                    RestoreTarget::Original
                } else {
                    RestoreTarget::Directory(PathBuf::from(&dest))
                };
                let target_label = if dest.is_empty() {
                    "original location(s)".to_string()
                } else {
                    dest.clone()
                };
                spawn_operation(
                    ui.hwnd,
                    ui.status_label,
                    "restoring files",
                    None,
                    RT_RESTORE,
                    move || {
                        let client = match RemoteClient::from_settings(&config.agent) {
                            Ok(c) => c,
                            Err(e) => return format!("Could not connect: {e:#}"),
                        };
                        match restore_from_snapshot(
                            &client,
                            &snapshot.snapshot_id,
                            &path,
                            target,
                            overwrite,
                            true,
                        ) {
                            Ok(report) => {
                                let mut out = format!(
                                    "Restore complete: {} file(s), {} directorie(s), {} symlink(s), {} bytes into {}.\n",
                                    report.restored_files.len(),
                                    report.restored_directories.len(),
                                    report.restored_symlinks.len(),
                                    report.bytes_written,
                                    target_label
                                );
                                for backup in &report.backups_created {
                                    out.push_str(&format!("Previous version kept at: {backup}\n"));
                                }
                                for pending in &report.pending_reboot {
                                    out.push_str(&format!(
                                        "Locked file scheduled for replacement on next reboot: {pending}\n"
                                    ));
                                }
                                out
                            }
                            Err(e) => format!("Restore failed: {e:#}"),
                        }
                    },
                );
            }
            IDC_DIFF => {
                let Some(config) = ui.config.clone() else {
                    return;
                };
                let checked = checked_rows(ui.compare_snapshot_list, ui.snapshots.len());
                if checked.len() != 2 {
                    set_text(
                        ui.compare_diff_edit,
                        "Tick exactly two recovery points to compare.",
                    );
                    return;
                }
                let first = ui.snapshots[checked[0]].clone();
                let second = ui.snapshots[checked[1]].clone();
                let path = read_text(ui.compare_path_edit).trim().to_string();
                if path.is_empty() {
                    set_text(ui.compare_path_edit, "");
                    set_text(
                        ui.compare_diff_edit,
                        "Enter a snapshot file path to compare.",
                    );
                    return;
                }
                spawn_operation(
                    ui.hwnd,
                    ui.status_label,
                    "comparing versions",
                    None,
                    RT_DIFF,
                    move || {
                        let client = match RemoteClient::from_settings(&config.agent) {
                            Ok(c) => c,
                            Err(e) => return format!("Could not connect: {e:#}"),
                        };
                        match diff_snapshots(
                            &client,
                            &first.snapshot_id,
                            &second.snapshot_id,
                            &path,
                        ) {
                            Ok(summary) => {
                                let mut out = String::new();
                                if summary.swapped {
                                    out.push_str(&format!(
                                        "Note: ordered older {} vs newer {}.\n",
                                        summary.older_snapshot, summary.newer_snapshot
                                    ));
                                }
                                match summary.outcome {
                                    DiffOutcome::Text {
                                        unified_diff,
                                        identical,
                                    } => {
                                        if identical {
                                            out.push_str("The files are identical.\n");
                                        } else {
                                            out.push_str(&unified_diff);
                                        }
                                    }
                                    DiffOutcome::Structured {
                                        summary, identical, ..
                                    } => {
                                        if identical {
                                            out.push_str("The documents are identical.\n");
                                        } else {
                                            out.push_str(&summary);
                                        }
                                    }
                                    DiffOutcome::Unsupported { reason } => {
                                        out.push_str(&format!(
                                            "This file cannot be compared: {reason}\n"
                                        ));
                                    }
                                }
                                out
                            }
                            Err(e) => format!("Compare failed: {e:#}"),
                        }
                    },
                );
            }
            _ => {}
        }
    }

    struct BrowsePayload {
        files: Vec<BrowseFile>,
        message: String,
    }

    unsafe extern "system" fn wnd_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut AppUi;
        match msg {
            WM_PAINT => {
                paint_main(hwnd);
                0
            }
            WM_CTLCOLORSTATIC => {
                let hdc = wparam as HDC;
                let ctrl = lparam as HWND;
                let mut color = rgb(15, 23, 42);
                if !ptr.is_null() && !ctrl.is_null() {
                    let ui = &*ptr;
                    if ctrl == ui.subtitle_label {
                        color = rgb(71, 85, 105);
                    } else if ctrl == ui.status_label {
                        let text = read_text(ctrl);
                        if text.starts_with("Working") || text.starts_with("Signing in") {
                            color = rgb(37, 99, 235);
                        } else if text.contains("failed") || text.contains("error") {
                            color = rgb(185, 28, 28);
                        } else if text.starts_with("Ready") {
                            color = rgb(21, 128, 61);
                        }
                    } else if ctrl == ui.connect_status_edit {
                        let text = read_text(ctrl);
                        if text.contains("Connected successfully") {
                            color = rgb(21, 128, 61);
                        } else if text.starts_with("Signing in") {
                            color = rgb(37, 99, 235);
                        } else if text.contains("Could not")
                            || text.contains("failed")
                            || text.contains("not signed")
                        {
                            color = rgb(185, 28, 28);
                        }
                    } else if ctrl == ui.restore_result_edit {
                        let text = read_text(ctrl);
                        if text.starts_with("Restore complete") {
                            color = rgb(21, 128, 61);
                        } else if text.contains("failed") || text.starts_with("Could not") {
                            color = rgb(185, 28, 28);
                        }
                    }
                }
                SetBkMode(hdc, TRANSPARENT as i32);
                SetBkColor(hdc, C_WHITE);
                SetTextColor(hdc, color);
                GetStockObject(0) as LRESULT
            }
            WM_DRAWITEM => {
                if !ptr.is_null() && lparam != 0 {
                    let dis = &*(lparam as *const DRAWITEMSTRUCT);
                    draw_item(&*ptr, dis);
                    return 1;
                }
                0
            }
            WM_COMMAND => {
                if !ptr.is_null() {
                    let id = (wparam & 0xFFFF) as i32;
                    let code = ((wparam >> 16) & 0xFFFF) as u32;
                    handle_command(&mut *ptr, id, code);
                }
                0
            }
            WM_NOTIFY => {
                if !ptr.is_null() && lparam != 0 {
                    let ui = &mut *ptr;
                    let nm = &*(lparam as *const NMHDR);
                    if nm.code == LVN_ITEMCHANGED && nm.hwndFrom == ui.restore_files_list {
                        if let Some(idx) = selected_row(ui.restore_files_list) {
                            if let Some(file) = ui.browse_files.get(idx) {
                                set_text(ui.restore_path_edit, &file.path);
                            }
                        }
                    }
                }
                0
            }
            WM_APP_LOG => {
                if !ptr.is_null() && lparam != 0 {
                    let text = lparam_text(lparam);
                    append_text((*ptr).log_edit, &text);
                }
                0
            }
            WM_APP_RESULT => {
                if !ptr.is_null() && lparam != 0 {
                    let ui = &mut *ptr;
                    let text = lparam_text(lparam);
                    match wparam {
                        RT_RESTORE => set_text(ui.restore_result_edit, &text),
                        RT_DIFF => set_text(ui.compare_diff_edit, &text),
                        RT_CONNECT => set_text(ui.connect_status_edit, &text),
                        RT_SCHEDULE => set_text(ui.schedule_result_edit, &text),
                        RT_DISK => set_text(ui.disk_result_edit, &text),
                        _ => {}
                    }
                }
                0
            }
            WM_APP_BROWSE => {
                if !ptr.is_null() && lparam != 0 {
                    let ui = &mut *ptr;
                    let payload = Box::from_raw(lparam as *mut BrowsePayload);
                    ui.browse_files = payload.files;
                    let files = std::mem::take(&mut ui.browse_files);
                    populate_files(ui, &files);
                    ui.browse_files = files;
                    set_text(ui.restore_result_edit, &payload.message);
                }
                0
            }
            WM_APP_DISKS => {
                if !ptr.is_null() && lparam != 0 {
                    let ui = &mut *ptr;
                    let payload = Box::from_raw(lparam as *mut DisksPayload);
                    SendMessageW(ui.disk_list, LB_RESETCONTENT, 0, 0);
                    if let Some(disks) = payload.disks {
                        for disk in &disks {
                            let label = format!(
                                "{}  |  {} ({:.2} GiB)  |  {}  |  {} / {}",
                                disk.path,
                                disk.model.as_deref().unwrap_or("Unknown disk"),
                                disk.size_bytes as f64 / (1024.0 * 1024.0 * 1024.0),
                                disk.bus_type.as_deref().unwrap_or("-"),
                                disk.partition_style.as_deref().unwrap_or("-"),
                                if disk.size_bytes < 1024 * 1024 * 1024 {
                                    format!("{} MiB", disk.size_bytes / (1024 * 1024))
                                } else {
                                    format!(
                                        "{:.2} GiB",
                                        disk.size_bytes as f64 / (1024.0 * 1024.0 * 1024.0)
                                    )
                                }
                            );
                            let w = wide(&label);
                            SendMessageW(ui.disk_list, LB_ADDSTRING, 0, w.as_ptr() as isize);
                        }
                        ui.physical_disks = disks;
                        if !ui.physical_disks.is_empty() {
                            SendMessageW(ui.disk_list, LB_SETCURSEL, 0, 0);
                        }
                    }
                    set_text(ui.disk_result_edit, &payload.message);
                    append_text(ui.log_edit, &format!("{}\r\n", payload.message));
                }
                0
            }
            WM_APP_SIGNED_IN => {
                if !ptr.is_null() && lparam != 0 {
                    let ui = &mut *ptr;
                    set_busy_progress(ui.hwnd, false);
                    let payload = Box::from_raw(lparam as *mut SignInPayload);
                    match payload.result {
                        Ok(config) => {
                            let jobs: Vec<String> =
                                config.jobs.iter().map(|j| j.name.clone()).collect();
                            populate_jobs(ui, &jobs);
                            append_text(
                                ui.log_edit,
                                &format!(
                                    "Signed in with server URL and password for agent '{}' ({} job(s)).\r\n",
                                    config.agent.id,
                                    jobs.len()
                                ),
                            );
                            ui.jobs = jobs;
                            ui.config = Some(config);
                            ui.config_path = None;
                            switch_auth_method(ui, AuthMethod::UrlLogin);
                            refresh_last_run(ui);
                            update_connect_status(ui, None, None);
                            EnableWindow(ui.continue_button, 1);
                            InvalidateRect(ui.continue_button, std::ptr::null(), 1);
                            idle_status(ui);
                            trigger_history(ui);
                        }
                        Err(message) => {
                            clear_signed_in(ui);
                            set_text(
                                ui.connect_status_edit,
                                &format!("Could not sign in:\r\n{message}"),
                            );
                            set_status(ui.status_label, "Sign in failed");
                        }
                    }
                }
                0
            }
            WM_APP_HISTORY => {
                if !ptr.is_null() && lparam != 0 {
                    let ui = &mut *ptr;
                    let payload = Box::from_raw(lparam as *mut HistoryPayload);
                    if let Some(snapshots) = payload.snapshots {
                        ui.snapshots = snapshots;
                        let snaps = ui.snapshots.clone();
                        populate_snapshots(ui.restore_snapshot_list, &snaps, true);
                        populate_snapshots(ui.compare_snapshot_list, &snaps, false);
                        update_connect_status(ui, Some(&snaps), None);
                        if !payload.message.is_empty() {
                            append_text(ui.log_edit, &payload.message.replace('\n', "\r\n"));
                        }
                    } else {
                        update_connect_status(ui, None, Some(&payload.message));
                        append_text(ui.log_edit, &format!("{}\r\n", payload.message));
                    }
                }
                0
            }
            WM_APP_IDLE => {
                if !ptr.is_null() {
                    idle_status(&*ptr);
                }
                0
            }
            WM_APP_BACKUP_DONE => {
                if !ptr.is_null() {
                    let ui = &mut *ptr;
                    refresh_last_run(ui);
                    trigger_history(ui);
                }
                0
            }
            WM_DESTROY => {
                PostQuitMessage(0);
                0
            }
            _ => DefWindowProcW(hwnd, msg, wparam, lparam),
        }
    }

    fn default_config_path() -> PathBuf {
        let args: Vec<String> = std::env::args().collect();
        for i in 0..args.len() {
            if args[i] == "--config" && i + 1 < args.len() {
                return PathBuf::from(&args[i + 1]);
            }
            if let Some(rest) = args[i].strip_prefix("--config=") {
                return PathBuf::from(rest);
            }
        }
        if let Ok(appdata) = std::env::var("APPDATA") {
            let per_user = PathBuf::from(appdata).join("IronVault").join("agent.toml");
            if per_user.exists() {
                return per_user;
            }
        }
        if let Ok(exe) = std::env::current_exe() {
            if let Some(dir) = exe.parent() {
                return dir.join("agent.toml");
            }
        }
        if let Ok(appdata) = std::env::var("APPDATA") {
            return PathBuf::from(appdata).join("IronVault").join("agent.toml");
        }
        PathBuf::from("agent.toml")
    }

    pub fn run() {
        unsafe {
            let icc = INITCOMMONCONTROLSEX {
                dwSize: std::mem::size_of::<INITCOMMONCONTROLSEX>() as u32,
                dwICC: ICC_LISTVIEW_CLASSES | ICC_STANDARD_CLASSES,
            };
            InitCommonControlsEx(&icc);

            let instance = GetModuleHandleW(std::ptr::null());
            let class_name = wide("IronVaultGuiWindow");
            let wnd_class = WNDCLASSEXW {
                cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
                style: 0,
                lpfnWndProc: Some(wnd_proc),
                cbClsExtra: 0,
                cbWndExtra: 0,
                hInstance: instance,
                hIcon: std::ptr::null_mut(),
                hCursor: LoadCursorW(std::ptr::null_mut(), IDC_ARROW),
                hbrBackground: (5 + 1) as usize as *mut core::ffi::c_void,
                lpszMenuName: std::ptr::null(),
                lpszClassName: class_name.as_ptr(),
                hIconSm: std::ptr::null_mut(),
            };
            if RegisterClassExW(&wnd_class) == 0 {
                MessageBoxW(
                    std::ptr::null_mut(),
                    wide("Failed to register window class.").as_ptr(),
                    wide("IronVault").as_ptr(),
                    MB_OK | MB_ICONERROR,
                );
                return;
            }

            let fonts = Fonts {
                normal: make_font(-14, 400, "Segoe UI"),
                bold: make_font(-15, 600, "Segoe UI"),
                section: make_font(-12, 600, "Segoe UI"),
                title: make_font(-24, 600, "Segoe UI"),
                subtitle: make_font(-13, 400, "Segoe UI"),
                button: make_font(-16, 600, "Segoe UI"),
                mono: make_font(-12, 400, "Consolas"),
                brand: make_font(-27, 700, "Segoe UI"),
                nav: make_font(-15, 600, "Segoe UI"),
                nav_num: make_font(-13, 700, "Segoe UI"),
            };

            let app_title = wide("IronVault Backup & Recovery");
            let style = WS_OVERLAPPEDWINDOW & !WS_THICKFRAME & !WS_MAXIMIZEBOX | WS_CLIPCHILDREN;
            let mut rect = RECT {
                left: 0,
                top: 0,
                right: CLIENT_W,
                bottom: CLIENT_H,
            };
            AdjustWindowRectEx(&mut rect, style, 0, 0);
            let hwnd = CreateWindowExW(
                0,
                class_name.as_ptr(),
                app_title.as_ptr(),
                style,
                CW_USEDEFAULT,
                CW_USEDEFAULT,
                rect.right - rect.left,
                rect.bottom - rect.top,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                instance,
                std::ptr::null(),
            );
            if hwnd.is_null() {
                MessageBoxW(
                    std::ptr::null_mut(),
                    wide("Failed to create main window.").as_ptr(),
                    wide("IronVault").as_ptr(),
                    MB_OK | MB_ICONERROR,
                );
                return;
            }

            let label = |text: &str, x: i32, y: i32, w: i32, h: i32, font: HFONT| {
                create_control(hwnd, "STATIC", text, 0, 0, x, y, w, h, 0, font)
            };
            let button = |text: &str,
                          x: i32,
                          y: i32,
                          w: i32,
                          h: i32,
                          id: i32,
                          font: HFONT,
                          owner_draw: bool| {
                let base = if owner_draw {
                    (BS_OWNERDRAW as u32) | WS_TABSTOP
                } else {
                    (BS_PUSHBUTTON as u32) | WS_TABSTOP
                };
                create_control(hwnd, "BUTTON", text, base, 0, x, y, w, h, id, font)
            };
            let edit =
                |text: &str, x: i32, y: i32, w: i32, h: i32, id: i32, font: HFONT, extra: u32| {
                    create_control(
                        hwnd,
                        "EDIT",
                        text,
                        WS_BORDER | WS_TABSTOP | (ES_AUTOHSCROLL as u32) | extra,
                        0,
                        x,
                        y,
                        w,
                        h,
                        id,
                        font,
                    )
                };

            // Sidebar: brand is painted by WM_PAINT; navigation buttons are
            // owner-drawn.
            let mut nav_buttons = [std::ptr::null_mut(); 5];
            let nav_labels = ["Connect", "Backup", "Restore", "Compare", "Disk"];
            let nav_ids = [
                IDC_NAV_CONNECT,
                IDC_NAV_BACKUP,
                IDC_NAV_RESTORE,
                IDC_NAV_COMPARE,
                IDC_NAV_DISK,
            ];
            for i in 0..5 {
                nav_buttons[i] = create_control(
                    hwnd,
                    "BUTTON",
                    nav_labels[i],
                    (WS_VISIBLE | BS_OWNERDRAW as u32 | WS_TABSTOP) as u32,
                    0,
                    16,
                    116 + i as i32 * 52,
                    188,
                    46,
                    nav_ids[i],
                    fonts.nav,
                );
            }

            // Global content header.
            let title_label = create_control(
                hwnd,
                "STATIC",
                "Connect to your backup server",
                WS_VISIBLE,
                0,
                CONTENT_X,
                22,
                CONTENT_W,
                34,
                0,
                fonts.title,
            );
            let subtitle_label = create_control(
                hwnd,
                "STATIC",
                "Load the agent configuration file to get started.",
                WS_VISIBLE,
                0,
                CONTENT_X,
                58,
                CONTENT_W,
                22,
                0,
                fonts.subtitle,
            );
            // Status bar at the bottom.
            create_control(
                hwnd,
                "STATIC",
                "",
                WS_VISIBLE | SS_ETCHEDHORZ,
                0,
                CONTENT_X,
                660,
                CONTENT_W,
                2,
                0,
                fonts.normal,
            );
            let status_label = create_control(
                hwnd,
                "STATIC",
                "Ready  |  No configuration loaded",
                WS_VISIBLE,
                0,
                CONTENT_X,
                670,
                CONTENT_W - 210,
                22,
                0,
                fonts.normal,
            );
            let progress_bar = create_control(
                hwnd,
                "msctls_progress32",
                "",
                windows_sys::Win32::UI::Controls::PBS_MARQUEE as u32,
                0,
                CONTENT_X + CONTENT_W - 190,
                672,
                190,
                16,
                IDC_PROGRESS,
                fonts.normal,
            );
            ShowWindow(progress_bar, SW_HIDE);

            let mut page_controls: [Vec<HWND>; 5] =
                [Vec::new(), Vec::new(), Vec::new(), Vec::new(), Vec::new()];

            // ---------------- Page 1: Connect ----------------
            let mut connect_ctrls = Vec::new();
            connect_ctrls.push(label(
                "1  CHOOSE HOW TO SIGN IN",
                CONTENT_X,
                112,
                400,
                18,
                fonts.section,
            ));
            let auth_file_radio = create_control(
                hwnd,
                "BUTTON",
                "Configuration file",
                (WS_TABSTOP | WS_GROUP | 4) as u32,
                0,
                CONTENT_X,
                138,
                220,
                22,
                IDC_AUTH_FILE,
                fonts.normal,
            );
            SendMessageW(auth_file_radio, BM_SETCHECK, BST_CHECKED, 0);
            let auth_url_radio = create_control(
                hwnd,
                "BUTTON",
                "Server URL + login & password",
                (WS_TABSTOP | 4) as u32,
                0,
                CONTENT_X + 240,
                138,
                280,
                22,
                IDC_AUTH_URL,
                fonts.normal,
            );
            connect_ctrls.push(auth_file_radio);
            connect_ctrls.push(auth_url_radio);

            // Sign-in method A: configuration file.
            let mut file_panel = Vec::new();
            file_panel.push(label(
                "Configuration file path",
                CONTENT_X,
                176,
                300,
                20,
                fonts.bold,
            ));
            let config_edit = edit(
                &default_config_path().display().to_string(),
                CONTENT_X,
                200,
                620,
                30,
                IDC_CONFIG,
                fonts.normal,
                0,
            );
            file_panel.push(config_edit);
            let load_button = button(
                "Load Configuration",
                CONTENT_X + CONTENT_W - 190,
                200,
                190,
                32,
                IDC_LOAD_CONFIG,
                fonts.button,
                true,
            );
            file_panel.push(load_button);
            file_panel.push(label(
                "Pick the agent.toml file that contains your server address, agent identity and credentials, then click Load Configuration.\r\nThe file is usually next to this app or in %APPDATA%\\IronVault\\agent.toml.",
                CONTENT_X,
                242,
                CONTENT_W,
                44,
                fonts.normal,
            ));
            file_panel.push(label(
                "You can also switch to Server URL + login & password to sign in without a configuration file.",
                CONTENT_X,
                302,
                CONTENT_W,
                20,
                fonts.normal,
            ));
            connect_ctrls.extend(file_panel.iter().copied());

            // Sign-in method B: server URL + login & password.
            let mut url_panel = Vec::new();
            url_panel.push(label("Server URL", CONTENT_X, 176, 300, 20, fonts.bold));
            let url_edit = edit(
                "https://",
                CONTENT_X,
                200,
                400,
                28,
                IDC_URL,
                fonts.normal,
                0,
            );
            url_panel.push(url_edit);
            url_panel.push(label("Login", CONTENT_X + 416, 176, 300, 20, fonts.bold));
            let login_edit = edit(
                "",
                CONTENT_X + 416,
                200,
                396,
                28,
                IDC_LOGIN,
                fonts.normal,
                0,
            );
            url_panel.push(login_edit);
            url_panel.push(label("Password", CONTENT_X, 240, 300, 20, fonts.bold));
            let password_edit = edit(
                "",
                CONTENT_X,
                264,
                400,
                28,
                IDC_PASSWORD,
                fonts.normal,
                ES_PASSWORD,
            );
            url_panel.push(password_edit);
            url_panel.push(label(
                "CA certificate file (optional)",
                CONTENT_X + 416,
                240,
                320,
                20,
                fonts.bold,
            ));
            let ca_edit = edit(
                "",
                CONTENT_X + 416,
                264,
                396,
                28,
                IDC_CA_CERT,
                fonts.normal,
                0,
            );
            url_panel.push(ca_edit);
            url_panel.push(label(
                "Backup job name",
                CONTENT_X,
                304,
                300,
                20,
                fonts.bold,
            ));
            let job_name_edit = edit(
                "default",
                CONTENT_X,
                328,
                180,
                28,
                IDC_JOB_NAME,
                fonts.normal,
                0,
            );
            url_panel.push(job_name_edit);
            url_panel.push(label(
                "Backup folder (optional - needed for Backup)",
                CONTENT_X + 196,
                304,
                420,
                20,
                fonts.bold,
            ));
            let job_folder_edit = edit(
                "",
                CONTENT_X + 196,
                328,
                500,
                28,
                IDC_JOB_FOLDER,
                fonts.normal,
                0,
            );
            url_panel.push(job_folder_edit);
            let browse_job_folder = button(
                "Folder...",
                CONTENT_X + 704,
                328,
                88,
                28,
                IDC_BROWSE_JOB_FOLDER,
                fonts.normal,
                false,
            );
            url_panel.push(browse_job_folder);
            let sign_in_button = button(
                "Sign In",
                CONTENT_X + CONTENT_W - 190,
                372,
                190,
                36,
                IDC_SIGN_IN,
                fonts.button,
                true,
            );
            url_panel.push(sign_in_button);
            url_panel.push(label(
                "We will verify your server URL, login and password. Leave Backup folder blank to use only Restore and Compare. Your password stays in memory and is never written to logs.",
                CONTENT_X,
                376,
                600,
                44,
                fonts.normal,
            ));
            connect_ctrls.extend(url_panel.iter().copied());

            connect_ctrls.push(label(
                "CONNECTION STATUS",
                CONTENT_X,
                414,
                300,
                18,
                fonts.section,
            ));
            let connect_status_edit = create_control(
                hwnd,
                "EDIT",
                "Not signed in yet. Choose a sign-in method above.",
                WS_BORDER | (ES_MULTILINE as u32) | (ES_AUTOVSCROLL as u32) | (ES_READONLY as u32),
                0,
                CONTENT_X,
                448,
                CONTENT_W,
                118,
                IDC_CONNECT_STATUS,
                fonts.normal,
            );
            connect_ctrls.push(connect_status_edit);
            let continue_button = button(
                "Continue to Backup",
                CONTENT_X + CONTENT_W - 230,
                588,
                230,
                38,
                IDC_CONTINUE,
                fonts.button,
                true,
            );
            EnableWindow(continue_button, 0);
            connect_ctrls.push(continue_button);
            connect_ctrls.push(label(
                "Next: use the sidebar to Backup, Restore, or Compare recovery points.",
                CONTENT_X,
                596,
                560,
                22,
                fonts.normal,
            ));
            page_controls[0] = connect_ctrls;

            // ---------------- Page 2: Backup ----------------
            let mut backup_ctrls = Vec::new();
            backup_ctrls.push(label("BACKUP JOB", CONTENT_X, 112, 280, 18, fonts.section));
            let jobs_list = create_control(
                hwnd,
                "LISTBOX",
                "",
                (WS_BORDER | WS_VSCROLL | LBS_NOTIFY as u32 | LBS_NOINTEGRALHEIGHT as u32) as u32,
                0,
                CONTENT_X,
                138,
                292,
                142,
                IDC_JOBS,
                fonts.normal,
            );
            backup_ctrls.push(jobs_list);
            let backup_button = button(
                "Backup Now",
                CONTENT_X,
                294,
                292,
                46,
                IDC_BACKUP,
                fonts.button,
                true,
            );
            backup_ctrls.push(backup_button);
            let status_button = button(
                "Refresh Status",
                CONTENT_X,
                350,
                292,
                30,
                IDC_STATUS,
                fonts.normal,
                false,
            );
            backup_ctrls.push(status_button);
            backup_ctrls.push(label(
                "LAST RUN",
                CONTENT_X + 316,
                112,
                280,
                18,
                fonts.section,
            ));
            let last_run_edit = create_control(
                hwnd,
                "EDIT",
                "",
                WS_BORDER
                    | WS_VSCROLL
                    | (ES_MULTILINE as u32)
                    | (ES_AUTOVSCROLL as u32)
                    | (ES_READONLY as u32),
                0,
                CONTENT_X + 316,
                138,
                CONTENT_W - 316,
                242,
                IDC_LAST_RUN,
                fonts.mono,
            );
            backup_ctrls.push(last_run_edit);
            backup_ctrls.push(label(
                "SCHEDULE (WINDOWS TASK SCHEDULER)",
                CONTENT_X,
                392,
                360,
                18,
                fonts.section,
            ));
            backup_ctrls.push(label(
                "Daily at HH:MM",
                CONTENT_X,
                420,
                110,
                20,
                fonts.normal,
            ));
            let schedule_time_edit = edit(
                "02:00",
                CONTENT_X + 112,
                416,
                64,
                28,
                IDC_SCHED_TIME,
                fonts.normal,
                0,
            );
            backup_ctrls.push(schedule_time_edit);
            let schedule_install = button(
                "Install Schedule",
                CONTENT_X + 186,
                416,
                126,
                28,
                IDC_SCHED_INSTALL,
                fonts.normal,
                false,
            );
            backup_ctrls.push(schedule_install);
            let schedule_remove = button(
                "Remove",
                CONTENT_X + 320,
                416,
                86,
                28,
                IDC_SCHED_REMOVE,
                fonts.normal,
                false,
            );
            backup_ctrls.push(schedule_remove);
            let schedule_status = button(
                "Status",
                CONTENT_X + 414,
                416,
                86,
                28,
                IDC_SCHED_STATUS,
                fonts.normal,
                false,
            );
            backup_ctrls.push(schedule_status);
            let schedule_result_edit = edit(
                "Select a job and a daily time to install a Windows Task Scheduler task.",
                CONTENT_X,
                448,
                CONTENT_W,
                28,
                IDC_SCHED_RESULT,
                fonts.normal,
                ES_READONLY as u32,
            );
            backup_ctrls.push(schedule_result_edit);
            backup_ctrls.push(label(
                "ACTIVITY LOG",
                CONTENT_X,
                486,
                220,
                18,
                fonts.section,
            ));
            let clear_log = button(
                "Clear Log",
                CONTENT_X + CONTENT_W - 110,
                480,
                110,
                26,
                IDC_CLEAR_LOG,
                fonts.normal,
                false,
            );
            backup_ctrls.push(clear_log);
            let log_edit = create_control(
                hwnd,
                "EDIT",
                "",
                WS_BORDER
                    | WS_VSCROLL
                    | WS_TABSTOP
                    | (ES_MULTILINE as u32)
                    | (ES_AUTOVSCROLL as u32)
                    | (ES_READONLY as u32),
                0,
                CONTENT_X,
                510,
                CONTENT_W,
                136,
                IDC_LOG,
                fonts.mono,
            );
            backup_ctrls.push(log_edit);
            page_controls[1] = backup_ctrls;

            // ---------------- Page 3: Restore ----------------
            let mut restore_ctrls = Vec::new();
            restore_ctrls.push(label(
                "1  CHOOSE A RECOVERY POINT",
                CONTENT_X,
                112,
                320,
                18,
                fonts.section,
            ));
            let restore_refresh = button(
                "Refresh",
                CONTENT_X + CONTENT_W - 110,
                106,
                110,
                26,
                IDC_RESTORE_REFRESH,
                fonts.normal,
                false,
            );
            restore_ctrls.push(restore_refresh);
            let restore_snapshot_list = make_list_view(
                hwnd,
                IDC_RESTORE_SNAPSHOTS,
                CONTENT_X,
                138,
                CONTENT_W,
                118,
                fonts.normal,
                false,
                &[
                    ("Snapshot ID", 318),
                    ("Created (UTC)", 160),
                    ("Job", 78),
                    ("Status", 76),
                    ("Files", 48),
                    ("Size (bytes)", 80),
                ],
            );
            restore_ctrls.push(restore_snapshot_list);
            restore_ctrls.push(label(
                "2  CHOOSE A FILE OR FOLDER",
                CONTENT_X,
                268,
                320,
                18,
                fonts.section,
            ));
            let restore_path_edit = edit("", CONTENT_X, 294, 648, 28, IDC_PATH, fonts.normal, 0);
            restore_ctrls.push(restore_path_edit);
            let browse_button = button(
                "Browse Snapshot",
                CONTENT_X + CONTENT_W - 150,
                294,
                150,
                28,
                IDC_BROWSE,
                fonts.normal,
                false,
            );
            restore_ctrls.push(browse_button);
            let restore_files_list = make_list_view(
                hwnd,
                IDC_FILES,
                CONTENT_X,
                332,
                CONTENT_W,
                118,
                fonts.mono,
                false,
                &[("Type", 80), ("Snapshot path", 610), ("Size / target", 112)],
            );
            restore_ctrls.push(restore_files_list);
            restore_ctrls.push(label("3  RESTORE", CONTENT_X, 464, 200, 18, fonts.section));
            restore_ctrls.push(label("Restore to:", CONTENT_X, 492, 96, 20, fonts.normal));
            let restore_dest_edit =
                edit("", CONTENT_X + 102, 486, 460, 28, IDC_DEST, fonts.normal, 0);
            restore_ctrls.push(restore_dest_edit);
            let browse_dest_button = button(
                "Folder...",
                CONTENT_X + 570,
                486,
                90,
                28,
                IDC_BROWSE_DEST,
                fonts.normal,
                false,
            );
            restore_ctrls.push(browse_dest_button);
            let restore_button = button(
                "Restore",
                CONTENT_X + 690,
                486,
                122,
                34,
                IDC_RESTORE,
                fonts.button,
                true,
            );
            restore_ctrls.push(restore_button);
            let restore_overwrite_check = create_control(
                hwnd,
                "BUTTON",
                "Replace existing files (previous version kept as a backup copy). Leave Restore to blank for the original location.",
                (BS_AUTOCHECKBOX as u32) | WS_TABSTOP,
                0,
                CONTENT_X,
                522,
                806,
                22,
                IDC_OVERWRITE,
                fonts.normal,
            );
            SendMessageW(restore_overwrite_check, BM_SETCHECK, BST_CHECKED, 0);
            restore_ctrls.push(restore_overwrite_check);
            let restore_result_edit = create_control(
                hwnd,
                "EDIT",
                "Select a recovery point and click Browse Snapshot to see its files.",
                WS_BORDER
                    | WS_VSCROLL
                    | (ES_MULTILINE as u32)
                    | (ES_AUTOVSCROLL as u32)
                    | (ES_READONLY as u32),
                0,
                CONTENT_X,
                558,
                CONTENT_W,
                84,
                IDC_RESTORE_RESULT,
                fonts.normal,
            );
            restore_ctrls.push(restore_result_edit);
            page_controls[2] = restore_ctrls;

            // ---------------- Page 4: Compare ----------------
            let mut compare_ctrls = Vec::new();
            compare_ctrls.push(label(
                "1  TICK TWO RECOVERY POINTS TO COMPARE",
                CONTENT_X,
                112,
                360,
                18,
                fonts.section,
            ));
            let compare_refresh = button(
                "Refresh",
                CONTENT_X + CONTENT_W - 110,
                106,
                110,
                26,
                IDC_COMPARE_REFRESH,
                fonts.normal,
                false,
            );
            compare_ctrls.push(compare_refresh);
            let compare_snapshot_list = make_list_view(
                hwnd,
                IDC_COMPARE_SNAPSHOTS,
                CONTENT_X,
                138,
                CONTENT_W,
                166,
                fonts.normal,
                true,
                &[
                    ("Snapshot ID", 318),
                    ("Created (UTC)", 160),
                    ("Job", 78),
                    ("Status", 76),
                    ("Files", 48),
                    ("Size (bytes)", 80),
                ],
            );
            compare_ctrls.push(compare_snapshot_list);
            compare_ctrls.push(label(
                "2  CHOOSE A TEXT FILE PATH",
                CONTENT_X,
                316,
                320,
                18,
                fonts.section,
            ));
            let compare_path_edit = edit(
                "",
                CONTENT_X,
                342,
                640,
                28,
                IDC_COMPARE_PATH,
                fonts.normal,
                0,
            );
            compare_ctrls.push(compare_path_edit);
            let compare_button = button(
                "Compare Files",
                CONTENT_X + CONTENT_W - 160,
                342,
                160,
                32,
                IDC_DIFF,
                fonts.button,
                true,
            );
            compare_ctrls.push(compare_button);
            compare_ctrls.push(label(
                "3  DIFFERENCES (OLDER ON THE LEFT, NEWER ON THE RIGHT)",
                CONTENT_X,
                386,
                500,
                18,
                fonts.section,
            ));
            let compare_diff_edit = create_control(
                hwnd,
                "EDIT",
                "Tick two snapshots, enter a text file path, and click Compare Files.",
                WS_BORDER
                    | WS_VSCROLL
                    | WS_TABSTOP
                    | (ES_MULTILINE as u32)
                    | (ES_AUTOVSCROLL as u32)
                    | (ES_READONLY as u32),
                0,
                CONTENT_X,
                412,
                CONTENT_W,
                230,
                IDC_DIFF_OUTPUT,
                fonts.mono,
            );
            compare_ctrls.push(compare_diff_edit);
            page_controls[3] = compare_ctrls;

            // ---------------- Page 5: Disk ----------------
            let mut disk_ctrls = Vec::new();
            disk_ctrls.push(label(
                "PHYSICAL DISKS (RAW WHOLE-DISK BACKUP)",
                CONTENT_X,
                112,
                420,
                18,
                fonts.section,
            ));
            let disk_refresh = button(
                "Refresh",
                CONTENT_X + CONTENT_W - 110,
                106,
                110,
                26,
                IDC_DISK_REFRESH,
                fonts.normal,
                false,
            );
            disk_ctrls.push(disk_refresh);
            let disk_list = create_control(
                hwnd,
                "LISTBOX",
                "",
                (WS_BORDER | WS_VSCROLL | LBS_NOTIFY as u32 | LBS_NOINTEGRALHEIGHT as u32) as u32,
                0,
                CONTENT_X,
                138,
                CONTENT_W,
                190,
                IDC_DISKS,
                fonts.normal,
            );
            disk_ctrls.push(disk_list);
            let disk_backup_button = button(
                "Backup Whole Disk",
                CONTENT_X,
                342,
                240,
                42,
                IDC_DISK_BACKUP,
                fonts.button,
                true,
            );
            disk_ctrls.push(disk_backup_button);
            disk_ctrls.push(label(
                "Captures raw sectors of the selected physical disk into a snapshot (entry disks/PhysicalDriveN). Requires administrator privileges. Restore with IronVault Live Recovery -> Disk Restore (--plan / --confirm).",
                CONTENT_X + 256,
                338,
                CONTENT_W - 256,
                50,
                fonts.normal,
            ));
            let disk_result_edit = create_control(
                hwnd,
                "EDIT",
                "Select a physical disk to back up.",
                WS_BORDER
                    | WS_VSCROLL
                    | (ES_MULTILINE as u32)
                    | (ES_AUTOVSCROLL as u32)
                    | (ES_READONLY as u32),
                0,
                CONTENT_X,
                410,
                CONTENT_W,
                200,
                IDC_DISK_RESULT,
                fonts.mono,
            );
            disk_ctrls.push(disk_result_edit);
            page_controls[4] = disk_ctrls;

            let mut ui = Box::new(AppUi {
                hwnd,
                title_label,
                subtitle_label,
                status_label,
                nav_buttons,
                page: Page::Connect,
                page_controls,
                config_edit,
                connect_status_edit,
                continue_button,
                auth_method: AuthMethod::ConfigFile,
                auth_file_radio,
                auth_url_radio,
                url_edit,
                login_edit,
                password_edit,
                ca_edit,
                job_name_edit,
                job_folder_edit,
                schedule_time_edit,
                schedule_result_edit,
                config_path: None,
                file_panel,
                url_panel,
                jobs_list,
                last_run_edit,
                log_edit,
                restore_snapshot_list,
                restore_path_edit,
                restore_files_list,
                restore_dest_edit,
                restore_overwrite_check,
                restore_result_edit,
                compare_snapshot_list,
                compare_path_edit,
                compare_diff_edit,
                disk_list,
                disk_result_edit,
                physical_disks: Vec::new(),
                config: None,
                jobs: Vec::new(),
                snapshots: Vec::new(),
                browse_files: Vec::new(),
                fonts,
            });
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, (&mut *ui as *mut AppUi) as isize);
            append_text(log_edit, "IronVault GUI ready.\r\n");
            refresh_last_run(&ui);
            let loaded = load_config_into_ui(&mut ui);
            let initial = if loaded { Page::Backup } else { Page::Connect };
            show_page(&mut ui, initial);
            ShowWindow(hwnd, SW_SHOW);
            InvalidateRect(hwnd, std::ptr::null(), 1);

            let mut msg: MSG = std::mem::zeroed();
            while GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) > 0 {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            drop(ui);
        }
    }
}

#[cfg(windows)]
fn main() {
    win::run();
}
