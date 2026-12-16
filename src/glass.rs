//! Frosted-glass window background on Windows 11: the desktop compositor draws its blurred
//! "acrylic" backdrop behind the see-through window, and the app paints its panels
//! semi-transparent so the blur shows.

#[cfg(windows)]
mod imp {
    use std::ffi::c_void;

    #[repr(C)]
    struct RectI {
        left: i32,
        top: i32,
        right: i32,
        bottom: i32,
    }

    #[link(name = "user32")]
    unsafe extern "system" {
        fn GetDC(hwnd: isize) -> isize;
        fn ReleaseDC(hwnd: isize, dc: isize) -> i32;
        fn GetClientRect(hwnd: isize, rect: *mut RectI) -> i32;
        fn FillRect(dc: isize, rect: *const RectI, brush: isize) -> i32;
    }

    #[link(name = "gdi32")]
    unsafe extern "system" {
        fn GetStockObject(i: i32) -> isize;
    }

    /// Paints the window's own (GDI) surface black. It sits under the GPU-drawn content and
    /// is never painted otherwise, so it shows as white where the app is see-through;
    /// black is what the compositor treats as "show the backdrop here".
    pub fn clear_surface(hwnd: isize) {
        const BLACK_BRUSH: i32 = 4;
        // SAFETY: plain Win32 calls on our own window; the DC is released.
        unsafe {
            let mut r = RectI {
                left: 0,
                top: 0,
                right: 0,
                bottom: 0,
            };
            if GetClientRect(hwnd, &mut r) == 0 {
                return;
            }
            let dc = GetDC(hwnd);
            if dc != 0 {
                FillRect(dc, &r, GetStockObject(BLACK_BRUSH));
                ReleaseDC(hwnd, dc);
            }
        }
    }

    #[link(name = "dwmapi")]
    unsafe extern "system" {
        fn DwmSetWindowAttribute(hwnd: isize, attr: u32, value: *const c_void, size: u32) -> i32;
    }

    const DWMWA_USE_IMMERSIVE_DARK_MODE: u32 = 20;

    fn set(hwnd: isize, attr: u32, value: u32) -> bool {
        // SAFETY: `value` outlives the call and the size matches.
        unsafe { DwmSetWindowAttribute(hwnd, attr, (&raw const value).cast(), 4) >= 0 }
    }

    const DWMWA_SYSTEMBACKDROP_TYPE: u32 = 38;
    const DWMSBT_NONE: u32 = 1;
    const DWMSBT_TRANSIENTWINDOW: u32 = 3;

    /// Turns the blurred "acrylic" backdrop on or off. The window's own surface has to be
    /// black for it to show (anything else there shows as white), hence `clear_surface`.
    /// Returns false where Windows has no such backdrop (Windows 10, early Windows 11).
    pub fn apply(hwnd: isize, on: bool) -> bool {
        set(hwnd, DWMWA_USE_IMMERSIVE_DARK_MODE, 1);
        if on {
            clear_surface(hwnd);
        }
        set(
            hwnd,
            DWMWA_SYSTEMBACKDROP_TYPE,
            if on {
                DWMSBT_TRANSIENTWINDOW
            } else {
                DWMSBT_NONE
            },
        )
    }
}

fn hwnd(handle: &impl eframe::wgpu::rwh::HasWindowHandle) -> Option<isize> {
    #[cfg(windows)]
    {
        use eframe::wgpu::rwh::RawWindowHandle;
        if let Ok(h) = handle.window_handle()
            && let RawWindowHandle::Win32(w) = h.as_raw()
        {
            return Some(w.hwnd.get());
        }
    }
    let _ = handle;
    None
}

/// Call after the window changed size while the glass look is on.
pub fn refresh(handle: &impl eframe::wgpu::rwh::HasWindowHandle) {
    #[cfg(windows)]
    if let Some(h) = hwnd(handle) {
        imp::clear_surface(h);
    }
}

/// Turns the frosted backdrop on or off for the window behind `handle`.
/// Returns whether the system supports it.
pub fn apply(handle: &impl eframe::wgpu::rwh::HasWindowHandle, on: bool) -> bool {
    #[cfg(windows)]
    if let Some(h) = hwnd(handle) {
        return imp::apply(h, on);
    }
    let _ = on;
    false
}
