use anyhow::{anyhow, bail, Result};
use std::{
    cell::RefCell,
    ffi::c_void,
    os::windows::ffi::OsStrExt,
    path::PathBuf,
    ptr::null_mut,
    sync::{
        atomic::{AtomicBool, Ordering},
        OnceLock,
    },
    time::{Duration, Instant},
};
use windows::Win32::{
    Media::MediaFoundation::{
        IMFPMediaPlayer, MFP_MEDIAPLAYER_STATE_EMPTY, MFP_MEDIAPLAYER_STATE_PLAYING,
        MFP_POSITIONTYPE_100NS,
    },
    System::{
        Com::{
            CoInitializeEx, CoUninitialize,
            StructuredStorage::{
                PropVariantClear, PropVariantToInt64, PROPVARIANT, PROPVARIANT_0_0,
            },
            COINIT_APARTMENTTHREADED,
        },
        Variant::VT_I8,
    },
};
use windows_sys::Win32::{
    Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM},
    Graphics::Gdi::{
        GetMonitorInfoW, GetStockObject, MonitorFromWindow, BLACK_BRUSH, MONITORINFO,
        MONITOR_DEFAULTTONEAREST,
    },
    System::LibraryLoader::{
        GetModuleHandleW, GetProcAddress, LoadLibraryExW, LOAD_LIBRARY_SEARCH_SYSTEM32,
    },
    UI::{
        Controls::{
            InitCommonControlsEx, ICC_BAR_CLASSES, INITCOMMONCONTROLSEX, TBM_SETPOS,
            TBM_SETRANGEMAX,
        },
        WindowsAndMessaging::*,
    },
};

static ACTIVE: AtomicBool = AtomicBool::new(false);

// Load only the OS copy, on demand. Windows editions without Media Foundation can
// still launch RustyClip and use the explicit external playback fallback.
type CreatePlayer =
    unsafe extern "system" fn(*const u16, i32, i32, *mut c_void, HWND, *mut *mut c_void) -> i32;
static CREATE: OnceLock<Option<CreatePlayer>> = OnceLock::new();
fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain([0]).collect()
}
fn factory() -> Result<CreatePlayer> {
    CREATE
        .get_or_init(|| unsafe {
            let library = LoadLibraryExW(
                wide("mfplay.dll").as_ptr(),
                null_mut(),
                LOAD_LIBRARY_SEARCH_SYSTEM32,
            );
            if library.is_null() {
                return None;
            }
            // Keep the DLL resident for this process: MF components may retain asynchronous work.
            let proc = GetProcAddress(library, b"MFPCreateMediaPlayer\0".as_ptr())?;
            Some(std::mem::transmute::<
                unsafe extern "system" fn() -> isize,
                CreatePlayer,
            >(proc))
        })
        .ok_or_else(|| anyhow!("Native media playback is unavailable on this Windows edition."))
}

pub fn launch(path: PathBuf, result: impl FnOnce(Result<()>) + Send + 'static) -> Result<()> {
    // The recorder already validated the stable catalog ID; recheck when opening in the
    // separate dashboard process. Do not accept URLs, devices, directories or symlinks.
    if !path.is_absolute()
        || !path
            .extension()
            .and_then(|v| v.to_str())
            .is_some_and(|ext| ext.eq_ignore_ascii_case("mp4"))
        || !path.symlink_metadata()?.file_type().is_file()
    {
        bail!("Invalid local recording.");
    }
    if ACTIVE.swap(true, Ordering::AcqRel) {
        bail!("The RustyClip player is already open.");
    }
    let spawn = std::thread::Builder::new()
        .name("rustyclip-native-player".into())
        .spawn(move || {
            struct Reset;
            impl Drop for Reset {
                fn drop(&mut self) {
                    ACTIVE.store(false, Ordering::Release);
                }
            }
            let _guard = Reset;
            result(run(path));
        });
    if spawn.is_err() {
        ACTIVE.store(false, Ordering::Release);
    }
    spawn.map(|_| ()).map_err(Into::into)
}

const PLAY: usize = 1;
const DOWN: usize = 2;
const UP: usize = 3;
const FULL: usize = 4;
const OUTSIDE: usize = 5;
const SEEK: usize = 6;
const TICK: usize = 1;
const GETPOS: u32 = WM_USER; // TBM_GETPOS
const THUMBTRACK: u16 = 5;

struct Window {
    video: HWND,
    play: HWND,
    down: HWND,
    up: HWND,
    full: HWND,
    outside: HWND,
    timeline: HWND,
    status: HWND,
    player: Option<IMFPMediaPlayer>,
    path: PathBuf,
    starting: Instant,
    scrubbing: bool,
    minimized: bool,
    restore: Option<RECT>,
}
thread_local! { static STATE: RefCell<Option<Window>> = const { RefCell::new(None) }; }
fn current() -> Option<IMFPMediaPlayer> {
    STATE.with(|slot| slot.borrow().as_ref().and_then(|w| w.player.clone()))
}
// SAFETY: this worker owns the COM apartment, media player and HWNDs. The message loop
// is the only accessor. No RefCell borrow is held while calling an external API.
fn run(path: PathBuf) -> Result<()> {
    let create = factory()?;
    unsafe {
        CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok()?;
        struct Com;
        impl Drop for Com {
            fn drop(&mut self) {
                unsafe { CoUninitialize() }
            }
        }
        let _com = Com;
        let instance = GetModuleHandleW(std::ptr::null());
        let class = wide("RustyClipNativePlayer");
        let mut wc: WNDCLASSW = std::mem::zeroed();
        wc.hInstance = instance;
        wc.lpfnWndProc = Some(wndproc);
        wc.lpszClassName = class.as_ptr();
        wc.hbrBackground = GetStockObject(BLACK_BRUSH) as _;
        // Register once (the process has at most one viewer at a time).
        RegisterClassW(&wc);
        let hwnd = CreateWindowExW(
            0,
            class.as_ptr(),
            wide("RustyClip Player").as_ptr(),
            WS_OVERLAPPEDWINDOW | WS_CLIPCHILDREN,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            960,
            620,
            null_mut(),
            null_mut(),
            instance,
            std::ptr::null(),
        );
        if hwnd.is_null() {
            bail!("Could not create the native playback window.");
        }
        let init = INITCOMMONCONTROLSEX {
            dwSize: std::mem::size_of::<INITCOMMONCONTROLSEX>() as u32,
            dwICC: ICC_BAR_CLASSES,
        };
        InitCommonControlsEx(&init);
        let child = |class: &str, label: &str, id: usize| {
            CreateWindowExW(
                0,
                wide(class).as_ptr(),
                wide(label).as_ptr(),
                WS_CHILD | WS_VISIBLE,
                0,
                0,
                20,
                20,
                hwnd,
                id as _,
                instance,
                std::ptr::null(),
            )
        };
        let video = child("STATIC", "", 0);
        let play = child("BUTTON", "Pause / Play", PLAY);
        let down = child("BUTTON", "Volume -", DOWN);
        let up = child("BUTTON", "Volume +", UP);
        let full = child("BUTTON", "Fullscreen", FULL);
        let outside = child("BUTTON", "Windows player", OUTSIDE);
        let timeline = child("msctls_trackbar32", "", SEEK);
        let status = child("STATIC", "Loading media...", 0);
        if [video, play, down, up, full, outside, timeline, status]
            .iter()
            .any(|w| w.is_null())
        {
            DestroyWindow(hwnd);
            bail!("Could not create native player controls.");
        }
        let source: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
        let mut raw = null_mut();
        let hr = create(source.as_ptr(), 1, 0, null_mut(), video, &mut raw);
        if hr < 0 || raw.is_null() {
            DestroyWindow(hwnd);
            bail!("Windows could not decode this recording.");
        }
        // COM returns one owned reference; this interface takes ownership and releases it.
        use windows::core::Interface;
        let player = IMFPMediaPlayer::from_raw(raw);
        STATE.with(|slot| {
            *slot.borrow_mut() = Some(Window {
                video,
                play,
                down,
                up,
                full,
                outside,
                timeline,
                status,
                player: Some(player),
                path,
                starting: Instant::now(),
                scrubbing: false,
                minimized: false,
                restore: None,
            })
        });
        SendMessageW(timeline, TBM_SETRANGEMAX, 1, 1000);
        layout(hwnd);
        ShowWindow(hwnd, SW_SHOW);
        SetTimer(hwnd, TICK, 180, None);
        let mut msg: MSG = std::mem::zeroed();
        while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        STATE.with(|slot| {
            if let Some(w) = slot.borrow_mut().take() {
                if let Some(player) = w.player {
                    let _ = player.Shutdown();
                }
            }
        });
        Ok(())
    }
}
unsafe fn layout(hwnd: HWND) {
    let Some((video, play, down, up, full, outside, timeline, status)) = STATE.with(|slot| {
        slot.borrow().as_ref().map(|w| {
            (
                w.video, w.play, w.down, w.up, w.full, w.outside, w.timeline, w.status,
            )
        })
    }) else {
        return;
    };
    let mut r: RECT = std::mem::zeroed();
    GetClientRect(hwnd, &mut r);
    let width = r.right.max(1);
    let height = r.bottom.max(1);
    MoveWindow(video, 0, 0, width, (height - 90).max(1), 1);
    MoveWindow(
        timeline,
        8,
        (height - 88).max(0),
        (width - 16).max(1),
        25,
        1,
    );
    let row = (height - 58).max(0);
    for (control, x, span) in [
        (play, 8, 105),
        (down, 120, 81),
        (up, 208, 81),
        (full, 296, 100),
        (outside, 404, 120),
    ] {
        MoveWindow(control, x, row, span, 27, 1);
    }
    MoveWindow(status, 8, (height - 26).max(0), (width - 16).max(1), 24, 1);
    if let Some(p) = current() {
        let _ = p.UpdateVideo();
    }
}
fn media_time(p: &IMFPMediaPlayer, duration: bool) -> Option<i64> {
    unsafe {
        let mut value = if duration {
            p.GetDuration(&MFP_POSITIONTYPE_100NS).ok()?
        } else {
            p.GetPosition(&MFP_POSITIONTYPE_100NS).ok()?
        };
        let result = PropVariantToInt64(&value).ok().filter(|v| *v >= 0);
        let _ = PropVariantClear(&mut value);
        result
    }
}
fn seek(p: &IMFPMediaPlayer, position: i64) {
    unsafe {
        // VT_I8 is a scalar, not a pointer/resource. Zero-initialize all reserved fields.
        let mut value = PROPVARIANT::default();
        let mut scalar = PROPVARIANT_0_0::default();
        scalar.vt = VT_I8;
        scalar.Anonymous.hVal = position;
        value.Anonymous.Anonymous = std::mem::ManuallyDrop::new(scalar);
        let _ = p.SetPosition(&MFP_POSITIONTYPE_100NS, &value);
    }
}
fn time_label(units: i64) -> String {
    let sec = units / 10_000_000;
    format!("{:02}:{:02}", sec / 60, sec % 60)
}
unsafe fn tick() {
    let Some(p) = current() else {
        return;
    };
    let Some((timeline, status, dragging, minimized, starting)) = STATE.with(|slot| {
        slot.borrow()
            .as_ref()
            .map(|w| (w.timeline, w.status, w.scrubbing, w.minimized, w.starting))
    }) else {
        return;
    };
    if minimized {
        return;
    }
    if let (Some(pos), Some(duration)) = (media_time(&p, false), media_time(&p, true)) {
        if duration > 0 && !dragging {
            SendMessageW(
                timeline,
                TBM_SETPOS,
                1,
                ((pos as f64 / duration as f64) * 1000.).clamp(0., 1000.) as isize,
            );
        }
        let volume = p.GetVolume().unwrap_or(1.);
        SetWindowTextW(
            status,
            wide(&format!(
                "{} / {}     Volume {:.0}%",
                time_label(pos),
                time_label(duration),
                volume * 100.
            ))
            .as_ptr(),
        );
    } else if starting.elapsed() >= Duration::from_secs(12)
        && p.GetState().is_ok_and(|s| s == MFP_MEDIAPLAYER_STATE_EMPTY)
    {
        SetWindowTextW(
            status,
            wide("Unable to load recording. Try Windows player.").as_ptr(),
        );
    }
}
unsafe fn toggle_full(hwnd: HWND) {
    let restore = STATE.with(|slot| slot.borrow().as_ref().and_then(|w| w.restore));
    if let Some(r) = restore {
        STATE.with(|slot| {
            if let Some(w) = slot.borrow_mut().as_mut() {
                w.restore = None;
            }
        });
        SetWindowLongPtrW(
            hwnd,
            GWL_STYLE,
            (WS_OVERLAPPEDWINDOW | WS_CLIPCHILDREN | WS_VISIBLE) as isize,
        );
        SetWindowPos(
            hwnd,
            null_mut(),
            r.left,
            r.top,
            r.right - r.left,
            r.bottom - r.top,
            SWP_FRAMECHANGED | SWP_NOZORDER,
        );
    } else {
        let mut r: RECT = std::mem::zeroed();
        let mut info: MONITORINFO = std::mem::zeroed();
        info.cbSize = std::mem::size_of::<MONITORINFO>() as u32;
        if GetWindowRect(hwnd, &mut r) == 0
            || GetMonitorInfoW(MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST), &mut info) == 0
        {
            return;
        }
        STATE.with(|slot| {
            if let Some(w) = slot.borrow_mut().as_mut() {
                w.restore = Some(r);
            }
        });
        SetWindowLongPtrW(
            hwnd,
            GWL_STYLE,
            (WS_POPUP | WS_CLIPCHILDREN | WS_VISIBLE) as isize,
        );
        let m = info.rcMonitor;
        SetWindowPos(
            hwnd,
            null_mut(),
            m.left,
            m.top,
            m.right - m.left,
            m.bottom - m.top,
            SWP_FRAMECHANGED | SWP_NOZORDER,
        );
    }
}
unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    match msg {
        WM_SIZE => {
            STATE.with(|slot| {
                if let Some(state) = slot.borrow_mut().as_mut() {
                    state.minimized = (w as u32) == SIZE_MINIMIZED;
                }
            });
            if w as u32 != SIZE_MINIMIZED {
                layout(hwnd);
            }
            0
        }
        WM_PAINT => {
            let result = DefWindowProcW(hwnd, msg, w, l);
            if let Some(p) = current() {
                let _ = p.UpdateVideo();
            }
            result
        }
        WM_TIMER => {
            tick();
            0
        }
        WM_HSCROLL => {
            let Some(p) = current() else {
                return 0;
            };
            let Some(timeline) = STATE.with(|slot| slot.borrow().as_ref().map(|s| s.timeline))
            else {
                return 0;
            };
            if l as HWND != timeline {
                return 0;
            }
            let code = (w & 0xffff) as u16;
            STATE.with(|slot| {
                if let Some(s) = slot.borrow_mut().as_mut() {
                    s.scrubbing = code == THUMBTRACK;
                }
            });
            // Seek after the slider is released, or a keyboard/page movement.
            if code != THUMBTRACK {
                if let Some(d) = media_time(&p, true) {
                    let fraction =
                        (SendMessageW(timeline, GETPOS, 0, 0) as f64 / 1000.).clamp(0., 1.);
                    seek(&p, (d as f64 * fraction) as i64);
                }
            }
            0
        }
        WM_COMMAND => {
            let id = w & 0xffff;
            if id == FULL {
                toggle_full(hwnd);
                return 0;
            }
            if id == OUTSIDE {
                if let Some(path) =
                    STATE.with(|slot| slot.borrow().as_ref().map(|s| s.path.clone()))
                {
                    if let Some(p) = current() {
                        let _ = p.Pause();
                    }
                    let _ = open::that_detached(path);
                }
                return 0;
            }
            if let Some(p) = current() {
                match id {
                    PLAY => {
                        if p.GetState()
                            .is_ok_and(|s| s == MFP_MEDIAPLAYER_STATE_PLAYING)
                        {
                            let _ = p.Pause();
                        } else {
                            let _ = p.Play();
                        }
                    }
                    DOWN | UP => {
                        if let Ok(v) = p.GetVolume() {
                            let _ =
                                p.SetVolume((v + if id == UP { 0.1 } else { -0.1 }).clamp(0., 1.));
                        }
                    }
                    _ => {}
                }
            }
            0
        }
        WM_CLOSE => {
            // Shutdown before destroying the destination video HWND.
            let p = STATE.with(|slot| slot.borrow_mut().as_mut().and_then(|s| s.player.take()));
            if let Some(p) = p {
                let _ = p.Shutdown();
            }
            KillTimer(hwnd, TICK);
            DestroyWindow(hwnd);
            0
        }
        WM_DESTROY => {
            PostQuitMessage(0);
            0
        }
        _ => DefWindowProcW(hwnd, msg, w, l),
    }
}
