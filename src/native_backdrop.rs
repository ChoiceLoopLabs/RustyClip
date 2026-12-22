//! Native Windows desktop acrylic background, no wallpaper sampling, screenshots,
//! private APIs or external dependencies. DWM owns the backdrop blur and tint.
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use std::mem::size_of;
use windows_sys::Win32::{
    Foundation::{ERROR_SUCCESS, HWND},
    Graphics::Dwm::{
        DwmExtendFrameIntoClientArea, DwmGetWindowAttribute, DwmIsCompositionEnabled,
        DwmSetWindowAttribute, DWMSBT_NONE, DWMSBT_TRANSIENTWINDOW, DWMWA_SYSTEMBACKDROP_TYPE,
        DWMWA_USE_IMMERSIVE_DARK_MODE,
    },
    System::Registry::{RegGetValueW, HKEY_CURRENT_USER, RRF_RT_REG_DWORD},
    UI::{
        Accessibility::{HCF_HIGHCONTRASTON, HIGHCONTRASTW},
        Controls::MARGINS,
        WindowsAndMessaging::{
            SystemParametersInfoW, SPI_GETCLIENTAREAANIMATION, SPI_GETDISABLEOVERLAPPEDCONTENT,
            SPI_GETHIGHCONTRAST,
        },
    },
};

/// Apply only on the owning eframe UI thread. Returns true if Windows accepted
/// the public Desktop Acrylic request, not a promise the effect is visible:
/// DWM itself may replace its blur with a solid backdrop when battery saver,
/// transparency preferences, or other system composition policies require it.
pub fn apply_theme(frame: &eframe::Frame, enabled: bool, light: bool) -> bool {
    let Ok(handle) = frame.window_handle() else {
        return false;
    };
    let RawWindowHandle::Win32(window) = handle.as_raw() else {
        return false;
    };
    let hwnd = window.hwnd.get() as HWND;
    // The raw window handle above is valid for this frame; it is not retained.
    // These functions are used synchronously with a borrowed, live HWND.
    let dark: i32 = if light { 0 } else { 1 };
    let _ = set_attribute(hwnd, DWMWA_USE_IMMERSIVE_DARK_MODE as u32, &dark);
    if !enabled || !system_allows_glass() {
        restore(hwnd);
        return false;
    }
    // Windows 11 build 22621+ exposes this supported DWM attribute.
    // Older versions return failure; leave the application's opaque theme intact.
    if !set_attribute(
        hwnd,
        DWMWA_SYSTEMBACKDROP_TYPE as u32,
        &DWMSBT_TRANSIENTWINDOW,
    ) {
        restore(hwnd);
        return false;
    }

    // Extend the window's native frame into its client area. The renderer must
    // also request an alpha-capable framebuffer and paint translucent fills.
    let full = MARGINS {
        cxLeftWidth: -1,
        cxRightWidth: -1,
        cyTopHeight: -1,
        cyBottomHeight: -1,
    };
    if unsafe { DwmExtendFrameIntoClientArea(hwnd, &full) } < 0 {
        restore(hwnd);
        return false;
    }
    let mut actual: i32 = 0;
    let verified = unsafe {
        DwmGetWindowAttribute(
            hwnd,
            DWMWA_SYSTEMBACKDROP_TYPE as u32,
            (&mut actual as *mut i32).cast(),
            size_of::<i32>() as u32,
        )
    } >= 0
        && actual == DWMSBT_TRANSIENTWINDOW;
    if !verified {
        restore(hwnd);
    }
    verified
}

fn set_attribute(hwnd: HWND, attr: u32, value: &i32) -> bool {
    (unsafe {
        DwmSetWindowAttribute(
            hwnd,
            attr,
            (value as *const i32).cast(),
            size_of::<i32>() as u32,
        )
    }) >= 0
}

fn restore(hwnd: HWND) {
    let _ = set_attribute(hwnd, DWMWA_SYSTEMBACKDROP_TYPE as u32, &DWMSBT_NONE);
    let zero = MARGINS {
        cxLeftWidth: 0,
        cxRightWidth: 0,
        cyTopHeight: 0,
        cyBottomHeight: 0,
    };
    let _ = unsafe { DwmExtendFrameIntoClientArea(hwnd, &zero) };
}

/// Windows documents these read-only personalization DWORD values:
/// https://learn.microsoft.com/windows/apps/develop/settings/settings-common#personalization---colors
fn personalization_value(name: &str) -> Option<u32> {
    let path = "Software\\Microsoft\\Windows\\CurrentVersion\\Themes\\Personalize"
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect::<Vec<_>>();
    let name = name
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect::<Vec<_>>();
    let mut value = 0u32;
    let mut length = size_of::<u32>() as u32;
    // RegGetValueW writes a DWORD into an initialized, exactly sized buffer.
    let result = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            path.as_ptr(),
            name.as_ptr(),
            RRF_RT_REG_DWORD,
            std::ptr::null_mut(),
            (&mut value as *mut u32).cast(),
            &mut length,
        )
    };
    (result == ERROR_SUCCESS && length == size_of::<u32>() as u32).then_some(value)
}

/// Honor the Windows "choose your default app mode" preference. Legacy or
/// inaccessible settings fall back to the existing dark application palette.
pub fn windows_light_theme() -> bool {
    personalization_value("AppsUseLightTheme") == Some(1)
}

/// Native accessibility preference; failure is treated conservatively as
/// reduced motion so visual animation never becomes mandatory.
pub fn system_reduced_motion() -> bool {
    let mut animations: i32 = 0;
    let result = unsafe {
        SystemParametersInfoW(
            SPI_GETCLIENTAREAANIMATION,
            0,
            (&mut animations as *mut i32).cast(),
            0,
        )
    };
    result == 0 || animations == 0
}

fn system_allows_glass() -> bool {
    if personalization_value("EnableTransparency") == Some(0) {
        return false;
    }
    // All output pointers refer to correctly-sized initialized Win32 structures.
    // Failure is treated as opaque to preserve legibility on unsupported systems.
    let mut contrast = HIGHCONTRASTW {
        cbSize: size_of::<HIGHCONTRASTW>() as u32,
        dwFlags: 0,
        lpszDefaultScheme: std::ptr::null_mut(),
    };
    if unsafe {
        SystemParametersInfoW(
            SPI_GETHIGHCONTRAST,
            contrast.cbSize,
            (&mut contrast as *mut HIGHCONTRASTW).cast(),
            0,
        )
    } == 0
        || contrast.dwFlags & HCF_HIGHCONTRASTON != 0
    {
        return false;
    }

    let mut disable_overlap: i32 = 0;
    if unsafe {
        SystemParametersInfoW(
            SPI_GETDISABLEOVERLAPPEDCONTENT,
            0,
            (&mut disable_overlap as *mut i32).cast(),
            0,
        )
    } == 0
        || disable_overlap != 0
    {
        return false;
    }
    let mut composition: i32 = 0;
    (unsafe { DwmIsCompositionEnabled(&mut composition) }) >= 0 && composition != 0
}
