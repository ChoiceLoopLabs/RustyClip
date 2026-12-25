//! Native, tray-driven Rimfall Clip dashboard. All window objects stay on the Win32 UI thread.
use crate::tray_hotkey::Action;
use anyhow::{anyhow, Result};
use std::{
    cell::RefCell,
    ffi::c_void,
    mem::{size_of, zeroed},
    ptr::{null, null_mut},
};
use tokio::sync::mpsc::UnboundedSender;
use windows_sys::Win32::{
    Foundation::{COLORREF, HWND, LPARAM, LRESULT, RECT, WPARAM},
    Graphics::{
        Dwm::{
            DwmSetWindowAttribute, DWMWA_SYSTEMBACKDROP_TYPE, DWMWA_USE_IMMERSIVE_DARK_MODE,
            DWMWA_WINDOW_CORNER_PREFERENCE,
        },
        Gdi::*,
    },
    System::LibraryLoader::GetModuleHandleW,
    UI::{
        Controls::{DRAWITEMSTRUCT, ODS_DISABLED, ODS_FOCUS, ODS_SELECTED},
        HiDpi::GetDpiForWindow,
        Input::KeyboardAndMouse::{EnableWindow, IsWindowEnabled, SetFocus, VK_ESCAPE, VK_RETURN},
        WindowsAndMessaging::*,
    },
};

const APP_ICON_RESOURCE: usize = 101;
fn app_icon_id() -> *const u16 {
    APP_ICON_RESOURCE as *const u16
}
const STYLE: u32 = WS_OVERLAPPEDWINDOW & !WS_MAXIMIZEBOX;
const MIN_W: i32 = 644;
const MIN_H: i32 = 544;
const IDS: [usize; 8] = [101, 102, 103, 104, 105, 106, 107, 108];
const LABELS: [&str; 8] = [
    "Save replay",
    "Pause",
    "Open clips",
    "Connect Drive",
    "Select folder",
    "Last link",
    "Settings",
    "Reload",
];

#[derive(Clone)]
struct Model {
    status: String,
    destination: String,
    drive: String,
    hotkey: String,
    paused: bool,
    recording: bool,
    seconds: u32,
    target_seconds: u32,
}
impl Default for Model {
    fn default() -> Self {
        Self {
            status: "Starting replay buffer…".into(),
            destination: "Not selected".into(),
            drive: "Local only".into(),
            hotkey: "".into(),
            paused: false,
            recording: false,
            seconds: 0,
            target_seconds: 30,
        }
    }
}
struct State {
    actions: UnboundedSender<Action>,
    model: Model,
    buttons: [HWND; 8],
}
pub struct Dashboard {
    hwnd: HWND,
    state: Box<RefCell<State>>,
}

impl Dashboard {
    pub fn new(actions: UnboundedSender<Action>) -> Result<Self> {
        let class = w("RimfallClipDashboard_1");
        let title = w("RustyClip");
        let state = Box::new(RefCell::new(State {
            actions,
            model: Model::default(),
            buttons: [null_mut(); 8],
        }));
        unsafe {
            let instance = GetModuleHandleW(null());
            if instance.is_null() {
                return Err(anyhow!("could not load dashboard module"));
            }
            let wc = WNDCLASSW {
                lpfnWndProc: Some(wnd_proc),
                hInstance: instance,
                hCursor: LoadCursorW(null_mut(), IDC_ARROW),
                hIcon: LoadIconW(instance, app_icon_id()),
                lpszClassName: class.as_ptr(),
                ..zeroed()
            };
            if RegisterClassW(&wc) == 0 {
                let error = std::io::Error::last_os_error();
                if error.raw_os_error() != Some(1410) {
                    return Err(error.into());
                }
            }
            let hwnd = CreateWindowExW(
                WS_EX_APPWINDOW | WS_EX_CONTROLPARENT,
                class.as_ptr(),
                title.as_ptr(),
                STYLE,
                CW_USEDEFAULT,
                CW_USEDEFAULT,
                814,
                656,
                null_mut(),
                null_mut(),
                instance,
                (&*state as *const RefCell<State>).cast::<c_void>(),
            );
            if hwnd.is_null() {
                return Err(std::io::Error::last_os_error().into());
            }
            let dpi = GetDpiForWindow(hwnd).max(96);
            let small_size = (16 * dpi / 96) as i32;
            let small = LoadImageW(
                instance,
                app_icon_id(),
                IMAGE_ICON,
                small_size,
                small_size,
                LR_SHARED,
            );
            if !small.is_null() {
                SendMessageW(hwnd, WM_SETICON, ICON_SMALL as usize, small as LPARAM);
            }
            let dashboard = Self { hwnd, state };
            let class_button = w("BUTTON");
            let mut buttons = [null_mut(); 8];
            for (i, (id, label)) in IDS.into_iter().zip(LABELS).enumerate() {
                let label = w(label);
                buttons[i] = CreateWindowExW(
                    0,
                    class_button.as_ptr(),
                    label.as_ptr(),
                    WS_CHILD | WS_VISIBLE | WS_TABSTOP | BS_OWNERDRAW as u32,
                    0,
                    0,
                    0,
                    0,
                    hwnd,
                    id as HMENU,
                    instance,
                    null_mut(),
                );
                if buttons[i].is_null() {
                    return Err(std::io::Error::last_os_error().into());
                }
            }
            dashboard.state.borrow_mut().buttons = buttons;
            // Windows 11 uses a native dark border/caption and rounded window; older builds
            // simply decline unsupported attributes and keep the custom graphite finish.
            dim_attr(hwnd, DWMWA_USE_IMMERSIVE_DARK_MODE as u32, 1);
            dim_attr(hwnd, DWMWA_WINDOW_CORNER_PREFERENCE as u32, 2);
            dim_attr(hwnd, DWMWA_SYSTEMBACKDROP_TYPE as u32, 3);
            // Match title-bar color to the top of our double-buffered client.
            dim_attr(hwnd, 35, rgb(46, 50, 50)); // DWMWA_CAPTION_COLOR
            dim_attr(hwnd, 36, rgb(231, 235, 243)); // DWMWA_TEXT_COLOR
            arrange(hwnd, buttons);
            dashboard.update_buttons();
            Ok(dashboard)
        }
    }

    pub fn show(&self) {
        unsafe {
            if IsIconic(self.hwnd) != 0 {
                ShowWindow(self.hwnd, SW_RESTORE);
            } else {
                ShowWindow(self.hwnd, SW_SHOW);
            }
            SetForegroundWindow(self.hwnd);
            let btns = self.state.borrow().buttons;
            let model = self.state.borrow().model.clone();
            SetFocus(
                if model.recording && model.seconds >= model.target_seconds && !model.paused {
                    btns[0]
                } else {
                    btns[1]
                },
            );
        }
    }

    pub fn dialog_message(&self, msg: &MSG) -> bool {
        unsafe {
            if IsWindowVisible(self.hwnd) == 0
                || (msg.hwnd != self.hwnd && IsChild(self.hwnd, msg.hwnd) == 0)
            {
                return false;
            }
            if msg.message == WM_KEYDOWN && msg.wParam == VK_ESCAPE as usize {
                ShowWindow(self.hwnd, SW_HIDE);
                return true;
            }
            if msg.message == WM_KEYDOWN
                && msg.wParam == VK_RETURN as usize
                && msg.hwnd != self.hwnd
            {
                SendMessageW(msg.hwnd, BM_CLICK, 0, 0);
                return true;
            }
            IsDialogMessageW(self.hwnd, msg) != 0
        }
    }

    pub fn status(&self, s: &str) {
        self.modify(|m| {
            let v = clean(s, 180);
            if m.status == v {
                false
            } else {
                m.status = v;
                true
            }
        });
    }
    pub fn destination(&self, s: &str) {
        self.modify(|m| {
            let v = clean(s, 100);
            if m.destination == v {
                false
            } else {
                m.destination = v;
                true
            }
        });
    }
    pub fn drive(&self, s: &str) {
        self.modify(|m| {
            let v = clean(s, 75);
            if m.drive == v {
                false
            } else {
                m.drive = v;
                true
            }
        });
    }
    pub fn hotkey(&self, s: &str) {
        self.modify(|m| {
            let v = clean(s, 25);
            if m.hotkey == v {
                false
            } else {
                m.hotkey = v;
                true
            }
        });
    }
    pub fn paused(&self, v: bool) {
        self.modify(|m| {
            if m.paused == v {
                false
            } else {
                m.paused = v;
                true
            }
        });
    }
    pub fn buffer(&self, seconds: u32, target_seconds: u32, recording: bool) {
        self.modify(|m| {
            let target_seconds = target_seconds.max(1);
            let s = seconds.min(target_seconds);
            if m.seconds == s && m.target_seconds == target_seconds && m.recording == recording {
                false
            } else {
                m.seconds = s;
                m.target_seconds = target_seconds;
                m.recording = recording;
                true
            }
        });
    }
    fn modify(&self, with: impl FnOnce(&mut Model) -> bool) {
        let changed = with(&mut self.state.borrow_mut().model);
        if changed {
            self.update_buttons();
            unsafe {
                if IsWindowVisible(self.hwnd) != 0 {
                    InvalidateRect(self.hwnd, null(), 0);
                }
            }
        }
    }
    fn update_buttons(&self) {
        let (buttons, ready, paused) = {
            let s = self.state.borrow();
            (
                s.buttons,
                s.model.recording && s.model.seconds >= s.model.target_seconds && !s.model.paused,
                s.model.paused,
            )
        };
        unsafe {
            if !buttons[0].is_null() && (IsWindowEnabled(buttons[0]) != 0) != ready {
                EnableWindow(buttons[0], ready as i32);
            }
            if !buttons[1].is_null() {
                let state = w(if paused { "Resume" } else { "Pause" });
                let mut existing = [0u16; 20];
                let n = GetWindowTextW(buttons[1], existing.as_mut_ptr(), existing.len() as i32)
                    .max(0) as usize;
                if existing.get(..n) != state.get(..state.len().saturating_sub(1)) {
                    SetWindowTextW(buttons[1], state.as_ptr());
                }
            }
        }
    }
}

impl Drop for Dashboard {
    fn drop(&mut self) {
        unsafe {
            DestroyWindow(self.hwnd);
        }
    }
}

fn w(s: &str) -> Vec<u16> {
    s.encode_utf16().chain([0]).collect()
}
fn clean(s: &str, max: usize) -> String {
    s.chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .take(max)
        .collect()
}
const fn rgb(r: u8, g: u8, b: u8) -> u32 {
    r as u32 | ((g as u32) << 8) | ((b as u32) << 16)
}
fn rc(l: i32, t: i32, r: i32, b: i32) -> RECT {
    RECT {
        left: l,
        top: t,
        right: r,
        bottom: b,
    }
}

unsafe fn dim_attr(hwnd: HWND, attr: u32, value: u32) {
    let _ = DwmSetWindowAttribute(
        hwnd,
        attr,
        (&value as *const u32).cast::<c_void>(),
        size_of::<u32>() as u32,
    );
}

unsafe fn wnd_state<'a>(hwnd: HWND) -> Option<&'a RefCell<State>> {
    (GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const RefCell<State>).as_ref()
}

unsafe extern "system" fn wnd_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_NCCREATE => {
            let c = &*(lp as *const CREATESTRUCTW);
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, c.lpCreateParams as isize);
        }
        WM_NCDESTROY => {
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
        }
        WM_CLOSE => {
            ShowWindow(hwnd, SW_HIDE);
            return 0;
        }
        WM_ERASEBKGND => return 1,
        WM_GETMINMAXINFO => {
            let m = &mut *(lp as *mut MINMAXINFO);
            let d = GetDpiForWindow(hwnd).max(96) as i32;
            m.ptMinTrackSize.x = mul_dpi(MIN_W + 16, d);
            m.ptMinTrackSize.y = mul_dpi(MIN_H + 42, d);
            return 0;
        }
        WM_SIZE => {
            if let Some(state) = wnd_state(hwnd).and_then(|s| s.try_borrow().ok()) {
                let buttons = state.buttons;
                drop(state);
                arrange(hwnd, buttons);
            }
            InvalidateRect(hwnd, null(), 0);
            return 0;
        }
        WM_DPICHANGED => {
            let r = &*(lp as *const RECT);
            SetWindowPos(
                hwnd,
                null_mut(),
                r.left,
                r.top,
                r.right - r.left,
                r.bottom - r.top,
                SWP_NOZORDER | SWP_NOACTIVATE,
            );
            return 0;
        }
        WM_COMMAND => {
            if (wp >> 16) & 0xffff == BN_CLICKED as usize && lp != 0 {
                if let Some(state) = wnd_state(hwnd).and_then(|s| s.try_borrow().ok()) {
                    let action = match wp & 0xffff {
                        101 => Some(Action::Clip),
                        102 => Some(Action::TogglePause),
                        103 => Some(Action::OpenClips),
                        104 => Some(Action::ConnectDrive),
                        105 => Some(Action::PickFolder),
                        106 => Some(Action::OpenLastLink),
                        107 => Some(Action::OpenConfig),
                        108 => Some(Action::Reload),
                        _ => None,
                    };
                    if let Some(a) = action {
                        let _ = state.actions.send(a);
                        return 0;
                    }
                }
            }
        }
        WM_DRAWITEM => {
            if let Some(i) = (lp as *const DRAWITEMSTRUCT).as_ref() {
                if let Some(model) = wnd_state(hwnd)
                    .and_then(|s| s.try_borrow().ok())
                    .map(|s| s.model.clone())
                {
                    let i_id = i.CtlID as usize;
                    if IDS.contains(&i_id) {
                        draw_button(i, &model, GetDpiForWindow(hwnd).max(96) as i32);
                        return 1;
                    }
                }
            }
        }
        WM_PAINT => {
            let mut ps: PAINTSTRUCT = zeroed();
            let dc = BeginPaint(hwnd, &mut ps);
            if !dc.is_null() {
                let ui = layout(hwnd);
                let m = wnd_state(hwnd)
                    .and_then(|s| s.try_borrow().ok())
                    .map(|s| s.model.clone())
                    .unwrap_or_default();
                if ui.width > 1 && ui.height > 1 {
                    let memory = CreateCompatibleDC(dc);
                    if !memory.is_null() {
                        let bmp = CreateCompatibleBitmap(dc, ui.width, ui.height);
                        if !bmp.is_null() {
                            let old = SelectObject(memory, bmp);
                            paint(memory, ui, &m);
                            BitBlt(dc, 0, 0, ui.width, ui.height, memory, 0, 0, SRCCOPY);
                            SelectObject(memory, old);
                            DeleteObject(bmp);
                        } else {
                            paint(dc, ui, &m);
                        }
                        DeleteDC(memory);
                    } else {
                        paint(dc, ui, &m);
                    }
                }
            }
            EndPaint(hwnd, &ps);
            return 0;
        }
        _ => {}
    }
    DefWindowProcW(hwnd, msg, wp, lp)
}

fn mul_dpi(px: i32, dpi: i32) -> i32 {
    (px * dpi + 48) / 96
}
#[derive(Clone, Copy)]
struct Layout {
    width: i32,
    height: i32,
    dpi: i32,
    left: i32,
    right: i32,
}
impl Layout {
    fn p(self, n: i32) -> i32 {
        mul_dpi(n, self.dpi)
    }
    fn x(self, n: i32) -> i32 {
        self.left + self.p(n)
    }
    fn r(self, n: i32) -> i32 {
        self.right - self.p(n)
    }
    fn button(self, i: usize) -> RECT {
        let w = self.right - self.left;
        let mid = self.left + (w * 53) / 100;
        match i {
            0 => rc(self.r(218), self.p(156), self.r(25), self.p(208)),
            1 => rc(self.r(180), self.p(215), self.r(25), self.p(251)),
            2 => rc(self.r(198), self.p(328), self.r(17), self.p(370)),
            3 => rc(self.x(18), self.p(454), self.x(146), self.p(490)),
            4 => rc(self.x(154), self.p(454), self.x(277), self.p(490)),
            5 => rc(
                mid + self.p(14),
                self.p(454),
                mid + self.p(112),
                self.p(490),
            ),
            6 => rc(self.r(182), self.p(40), self.r(95), self.p(70)),
            _ => rc(self.r(86), self.p(40), self.right, self.p(70)),
        }
    }
}

unsafe fn layout(hwnd: HWND) -> Layout {
    let mut r: RECT = zeroed();
    GetClientRect(hwnd, &mut r);
    let dpi = GetDpiForWindow(hwnd).max(96) as i32;
    let width = r.right - r.left;
    let pad = mul_dpi(28, dpi).max((width - mul_dpi(850, dpi)) / 2);
    Layout {
        width,
        height: r.bottom - r.top,
        dpi,
        left: pad,
        right: width - pad,
    }
}
unsafe fn arrange(hwnd: HWND, btns: [HWND; 8]) {
    let l = layout(hwnd);
    for (i, b) in btns.into_iter().enumerate() {
        if b.is_null() {
            continue;
        }
        let r = l.button(i);
        MoveWindow(
            b,
            r.left,
            r.top,
            (r.right - r.left).max(1),
            (r.bottom - r.top).max(1),
            1,
        );
    }
}

const TEXT: u32 = rgb(240, 244, 251);
const MUTED: u32 = rgb(223, 223, 223);
const DIM: u32 = rgb(190, 190, 190);
const AQUA: u32 = rgb(172, 172, 172);
const COVER: u32 = rgb(56, 56, 56);

unsafe fn solid(dc: HDC, r: RECT, color: COLORREF) {
    let b = CreateSolidBrush(color);
    if !b.is_null() {
        FillRect(dc, &r, b);
        DeleteObject(b);
    }
}
unsafe fn grad(dc: HDC, r: RECT, a: COLORREF, b: COLORREF, horizontal: bool) {
    if r.right <= r.left || r.bottom <= r.top {
        return;
    }
    let v = |x: i32, y: i32, c: u32| TRIVERTEX {
        x,
        y,
        Red: ((c & 255) as u16) << 8,
        Green: (((c >> 8) & 255) as u16) << 8,
        Blue: (((c >> 16) & 255) as u16) << 8,
        Alpha: 0,
    };
    let v = [v(r.left, r.top, a), v(r.right, r.bottom, b)];
    let g = GRADIENT_RECT {
        UpperLeft: 0,
        LowerRight: 1,
    };
    GradientFill(
        dc,
        v.as_ptr(),
        2,
        (&g as *const GRADIENT_RECT).cast::<c_void>(),
        1,
        if horizontal {
            GRADIENT_FILL_RECT_H
        } else {
            GRADIENT_FILL_RECT_V
        },
    );
}
unsafe fn glass(dc: HDC, r: RECT, radius: i32, edge: (u32, u32), face: (u32, u32)) {
    let rr = CreateRoundRectRgn(r.left, r.top, r.right + 1, r.bottom + 1, radius, radius);
    if rr.is_null() {
        return;
    }
    let state = SaveDC(dc);
    if state != 0 {
        SelectClipRgn(dc, rr);
        grad(dc, r, edge.0, edge.1, false);
        RestoreDC(dc, state);
    }
    DeleteObject(rr);
    let inner = rc(r.left + 1, r.top + 1, r.right - 1, r.bottom - 1);
    let rr = CreateRoundRectRgn(
        inner.left,
        inner.top,
        inner.right + 1,
        inner.bottom + 1,
        (radius - 2).max(2),
        (radius - 2).max(2),
    );
    if rr.is_null() {
        return;
    }
    let state = SaveDC(dc);
    if state != 0 {
        SelectClipRgn(dc, rr);
        grad(dc, inner, face.0, face.1, false);
        RestoreDC(dc, state);
    }
    DeleteObject(rr);
}
unsafe fn dot(dc: HDC, x: i32, y: i32, r: i32, color: u32) {
    let state = SaveDC(dc);
    if state != 0 {
        let brush = CreateSolidBrush(color);
        if !brush.is_null() {
            SelectObject(dc, brush);
            SelectObject(dc, GetStockObject(NULL_PEN));
            Ellipse(dc, x - r, y - r, x + r + 1, y + r + 1);
            RestoreDC(dc, state);
            DeleteObject(brush);
        } else {
            RestoreDC(dc, state);
        }
    }
}
unsafe fn txt(
    dc: HDC,
    s: &str,
    mut r: RECT,
    dpi: i32,
    sz: i32,
    weight: i32,
    color: u32,
    options: u32,
) {
    if r.right <= r.left {
        return;
    }
    let face = w("Segoe UI");
    let font = CreateFontW(
        -mul_dpi(sz, dpi),
        0,
        0,
        0,
        weight,
        0,
        0,
        0,
        DEFAULT_CHARSET as u32,
        OUT_DEFAULT_PRECIS as u32,
        CLIP_DEFAULT_PRECIS as u32,
        CLEARTYPE_QUALITY as u32,
        DEFAULT_PITCH as u32,
        face.as_ptr(),
    );
    let old = if font.is_null() {
        null_mut()
    } else {
        SelectObject(dc, font)
    };
    let b = SetBkMode(dc, TRANSPARENT as i32);
    let c = SetTextColor(dc, color);
    let v = w(s);
    DrawTextW(
        dc,
        v.as_ptr(),
        (v.len() - 1) as i32,
        &mut r,
        options | DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX | DT_END_ELLIPSIS,
    );
    SetBkMode(dc, b);
    SetTextColor(dc, c);
    if !font.is_null() {
        if !old.is_null() {
            SelectObject(dc, old);
        }
        DeleteObject(font);
    }
}
unsafe fn paint(dc: HDC, g: Layout, m: &Model) {
    let p = |v| g.p(v);
    let xx = |v| g.x(v);
    let rr = |v| g.r(v);
    let left = g.left;
    let right = g.right;
    let t = |s, x, y, rx, h, sz, weight, col, flags| unsafe {
        txt(
            dc,
            s,
            rc(x, p(y), rx, p(y + h)),
            g.dpi,
            sz,
            weight,
            col,
            flags,
        );
    };
    grad(
        dc,
        rc(0, 0, g.width, g.height),
        rgb(46, 50, 50),
        rgb(34, 38, 38),
        false,
    );
    grad(
        dc,
        rc(left, p(94), right, p(95)),
        rgb(189, 189, 189),
        rgb(85, 85, 85),
        true,
    );
    let brand = LoadIconW(GetModuleHandleW(null()), app_icon_id());
    if !brand.is_null() {
        DrawIconEx(
            dc,
            xx(-1),
            p(27),
            brand,
            p(48),
            p(48),
            0,
            null_mut(),
            DI_NORMAL,
        );
    } else {
        dot(dc, xx(22), p(51), p(10), rgb(207, 207, 207));
        dot(dc, xx(22), p(51), p(8), rgb(61, 61, 61));
        dot(dc, xx(22), p(51), p(3), AQUA);
    }
    t(
        "RUSTYCLIP  /  CAPTURE",
        xx(59),
        25,
        rr(195),
        21,
        11,
        700,
        AQUA,
        DT_LEFT,
    );
    t(
        "Replay studio",
        xx(59),
        43,
        rr(195),
        32,
        26,
        650,
        TEXT,
        DT_LEFT,
    );

    glass(
        dc,
        rc(left, p(111), right, p(295)),
        p(40),
        (rgb(237, 237, 237), rgb(146, 146, 146)),
        (rgb(97, 97, 97), rgb(57, 57, 57)),
    );
    // Quiet edge reflection: small silver-to-graphite highlight, not a neon border.
    grad(
        dc,
        rc(xx(21), p(114), xx(181), p(115)),
        rgb(251, 251, 251),
        rgb(136, 136, 136),
        true,
    );
    t(
        "ROLLING REPLAY",
        xx(25),
        124,
        rr(245),
        24,
        11,
        700,
        MUTED,
        DT_LEFT,
    );
    let counter = format!("{:02}", m.seconds);
    t(&counter, xx(22), 146, xx(131), 78, 72, 600, TEXT, DT_LEFT);
    let retained = format!("/ {} s retained", m.target_seconds);
    t(
        &retained,
        xx(111),
        182,
        rr(238),
        30,
        16,
        500,
        MUTED,
        DT_LEFT,
    );
    let (bstate, bcol) = if m.paused {
        ("PAUSED", rgb(230, 189, 125))
    } else if m.recording && m.seconds >= m.target_seconds {
        ("READY", AQUA)
    } else if m.recording {
        ("FILLING", AQUA)
    } else {
        ("NOT RECORDING", DIM)
    };
    dot(dc, xx(29), p(238), p(3), bcol);
    t(bstate, xx(40), 225, rr(203), 27, 11, 700, bcol, DT_LEFT);
    let leftbar = xx(24);
    let rightbar = rr(24);
    let cells = (rightbar - leftbar) / 30;
    for i in 0..30 {
        let x = leftbar + (i * (rightbar - leftbar)) / 30;
        let ready = i < ((m.seconds * 30) / m.target_seconds.max(1)) as i32;
        let pair = if ready && m.paused {
            (rgb(173, 146, 101), rgb(116, 94, 58))
        } else if ready {
            (rgb(172, 172, 172), rgb(109, 109, 109))
        } else {
            (rgb(113, 113, 113), rgb(78, 78, 78))
        };
        grad(
            dc,
            rc(x, p(266), x + cells.max(4) - p(3), p(274)),
            pair.0,
            pair.1,
            false,
        );
    }

    glass(
        dc,
        rc(left, p(308), right, p(391)),
        p(38),
        (rgb(226, 226, 226), rgb(133, 133, 133)),
        (rgb(88, 88, 88), COVER),
    );
    t(
        "CAPTURE STATUS",
        xx(18),
        317,
        rr(209),
        22,
        11,
        700,
        DIM,
        DT_LEFT,
    );
    t(&m.status, xx(18), 344, rr(211), 29, 15, 500, TEXT, DT_LEFT);

    glass(
        dc,
        rc(left, p(405), right, p(502)),
        p(38),
        (rgb(226, 226, 226), rgb(133, 133, 133)),
        (rgb(88, 88, 88), COVER),
    );
    t(
        "GOOGLE DRIVE",
        xx(18),
        414,
        xx(154),
        23,
        11,
        700,
        DIM,
        DT_LEFT,
    );
    let destination =
        if m.destination.eq_ignore_ascii_case("not selected") || m.destination.trim().is_empty() {
            "No destination selected".to_string()
        } else {
            m.destination.clone()
        };
    t(
        &destination,
        xx(151),
        414,
        rr(156),
        23,
        14,
        600,
        TEXT,
        DT_LEFT,
    );
    t(&m.drive, rr(154), 414, rr(18), 23, 11, 700, AQUA, DT_RIGHT);
    let kb = if m.hotkey.is_empty() {
        "No global shortcut".into()
    } else {
        format!("{}  to save from any window", m.hotkey)
    };
    t(&kb, xx(2), 510, rr(155), 28, 12, 500, DIM, DT_LEFT);
    t(
        "Close window to keep recording",
        rr(254),
        510,
        rr(2),
        28,
        12,
        500,
        DIM,
        DT_RIGHT,
    );
}

unsafe fn draw_button(i: &DRAWITEMSTRUCT, m: &Model, d: i32) {
    let r = i.rcItem;
    let disabled = i.itemState & ODS_DISABLED != 0;
    let active = i.itemState & ODS_SELECTED != 0;
    let focus = i.itemState & ODS_FOCUS != 0;
    let label = match i.CtlID {
        101 => "Save replay",
        102 => {
            if m.paused {
                "Resume buffer"
            } else {
                "Pause buffer"
            }
        }
        103 => "Open clips",
        104 => "Connect Drive",
        105 => "Select folder",
        106 => "Last link",
        107 => "Settings",
        _ => "Reload",
    };
    let primary = i.CtlID == 101;
    let (edge, face, color) = if primary && !disabled {
        if active {
            (
                (rgb(175, 175, 175), rgb(123, 123, 123)),
                (rgb(159, 159, 159), rgb(113, 113, 113)),
                COVER,
            )
        } else {
            (
                (rgb(241, 241, 241), rgb(142, 142, 142)),
                (rgb(200, 200, 200), rgb(158, 158, 158)),
                rgb(23, 23, 23),
            )
        }
    } else if primary {
        (
            (rgb(186, 186, 186), rgb(115, 115, 115)),
            (rgb(105, 105, 105), rgb(73, 73, 73)),
            rgb(225, 225, 225),
        )
    } else {
        (
            (
                if focus { AQUA } else { rgb(225, 225, 225) },
                rgb(159, 159, 159),
            ),
            (
                if active {
                    rgb(107, 107, 107)
                } else {
                    rgb(95, 95, 95)
                },
                rgb(62, 62, 62),
            ),
            TEXT,
        )
    };
    // Parent-colored clean corners; no themed default-button chrome leaks through.
    solid(
        i.hDC,
        r,
        if primary || i.CtlID == 102 {
            rgb(65, 65, 65)
        } else if i.CtlID >= 107 {
            rgb(46, 50, 50)
        } else {
            rgb(61, 61, 61)
        },
    );
    glass(
        i.hDC,
        rc(r.left, r.top, r.right - 1, r.bottom - 1),
        (r.bottom - r.top).max(4) - 2,
        edge,
        face,
    );
    txt(
        i.hDC,
        label,
        r,
        d,
        if primary { 17 } else { 13 },
        if primary { 700 } else { 600 },
        color,
        DT_CENTER,
    );
    if focus && !disabled {
        let r = rc(r.left + 4, r.top + 4, r.right - 5, r.bottom - 5);
        let pen = CreatePen(PS_SOLID, 1, if primary { rgb(64, 64, 64) } else { AQUA });
        if !pen.is_null() {
            let prev = SelectObject(i.hDC, pen);
            let brush = SelectObject(i.hDC, GetStockObject(NULL_BRUSH));
            RoundRect(
                i.hDC,
                r.left,
                r.top,
                r.right,
                r.bottom,
                mul_dpi(9, d),
                mul_dpi(9, d),
            );
            SelectObject(i.hDC, brush);
            SelectObject(i.hDC, prev);
            DeleteObject(pen);
        }
    }
}

/// Silver, rounded native playback chrome. Video itself remains untouched.
pub(crate) unsafe fn style_player_window(hwnd: HWND) {
    dim_attr(hwnd, DWMWA_USE_IMMERSIVE_DARK_MODE as u32, 1);
    dim_attr(hwnd, DWMWA_WINDOW_CORNER_PREFERENCE as u32, 2);
    dim_attr(hwnd, 35, rgb(46, 50, 50));
    dim_attr(hwnd, 36, rgb(244, 244, 244));
}
pub(crate) unsafe fn draw_player_control(i: &DRAWITEMSTRUCT, label: &str, dpi: i32) {
    let r = i.rcItem;
    if r.right - r.left < 4 || r.bottom - r.top < 4 {
        return;
    }
    let focus = i.itemState & ODS_FOCUS != 0;
    let pressed = i.itemState & ODS_SELECTED != 0;
    let primary = i.CtlID == 1;
    let edge = (
        rgb(246, 246, 246),
        if focus { AQUA } else { rgb(151, 151, 151) },
    );
    let fill = if primary {
        if pressed {
            (rgb(146, 146, 146), rgb(104, 104, 104))
        } else {
            (rgb(200, 200, 200), rgb(153, 153, 153))
        }
    } else if pressed {
        (rgb(134, 134, 134), rgb(87, 87, 87))
    } else {
        (rgb(107, 107, 107), rgb(62, 62, 62))
    };
    solid(i.hDC, r, rgb(0, 0, 0));
    glass(
        i.hDC,
        rc(r.left + 1, r.top + 1, r.right - 1, r.bottom - 1),
        (r.bottom - r.top - 3).max(3),
        edge,
        fill,
    );
    let color = if primary { rgb(23, 23, 23) } else { TEXT };
    txt(i.hDC, label, r, dpi, 12, 600, color, DT_CENTER);
    if focus {
        DrawFocusRect(i.hDC, &rc(r.left + 5, r.top + 5, r.right - 5, r.bottom - 5));
    }
}
