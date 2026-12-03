//! Checks saved window positions before restoring them.
//!
//! eframe already places the window on-screen. The session can still refer
//! to a monitor that was unplugged, so check before moving the window there.

/// Why a Wayland window cannot be kept above others from the app, and what
/// to do instead.
pub fn on_top_unavailable(locale: crate::i18n::Locale) -> std::borrow::Cow<'static, str> {
    use crate::i18n::gettext;
    gettext(
        locale,
        "On Wayland, use your desktop's Keep Above shortcut or window rule.",
    )
}

/// The download guide, which documents the OpenGL 2.0 requirement and is
/// the help page the no-window dialog offers.
pub const DOWNLOAD_PAGE: &str = "https://github.com/ItsARCn/Resonix/releases";

/// The dialog fastframe-graphics shows when no window could open, in the
/// interface language: Windows on ARM is pointed at Microsoft's
/// compatibility pack, where its OpenGL comes from; anything else at the
/// graphics driver and the download guide.
pub fn no_window_dialog(
    locale: crate::i18n::Locale,
    trouble: &fastframe_graphics::Trouble<'_>,
) -> fastframe_graphics::Dialog {
    use crate::i18n::gettext;
    let english = fastframe_graphics::Dialog::english(trouble);
    fastframe_graphics::Dialog {
        title: gettext(locale, "Resonix cannot open its window").into_owned(),
        body: no_window_body(locale, trouble.cause, trouble.help_url)
            .unwrap_or_else(|| english.body.clone()),
        open_label: gettext(locale, "Open page").into_owned(),
        close_label: gettext(locale, "Close").into_owned(),
        ..english
    }
}

/// The dialog's explanation for `cause`, or `None` for a cause fastframe
/// added later, which keeps fastframe's English.
fn no_window_body(
    locale: crate::i18n::Locale,
    cause: fastframe_graphics::Cause,
    help_url: Option<&str>,
) -> Option<String> {
    use crate::i18n::gettext;
    Some(match cause {
        fastframe_graphics::Cause::WindowsOnArm => gettext(
            locale,
            "On Windows on ARM, the OpenGL that Resonix draws with comes from Microsoft's OpenCL, OpenGL & Vulkan Compatibility Pack. Open its Microsoft Store page to install or repair it?",
        )
        .into_owned(),
        fastframe_graphics::Cause::NoGraphicsDriver => gettext(
            locale,
            // Translators: Keep {url} exactly as written. It becomes the address
            // of the Resonix download page.
            "Resonix needs a graphics driver with OpenGL 2.0 or newer, and this PC or virtual machine does not provide one. Install the graphics driver, or turn on GPU acceleration for the virtual machine. Open {url} to read more?",
        )
        .replace("{url}", help_url.unwrap_or(DOWNLOAD_PAGE)),
        _ => return None,
    })
}

/// Minimize the active window without leaving egui's macOS viewport flag stale
/// when the user later restores it from the Dock.
pub fn minimize_window(ctx: &egui::Context) {
    #[cfg(target_os = "macos")]
    {
        use objc2::{MainThreadMarker, sel};
        use objc2_app_kit::NSApplication;
        use objc2_foundation::NSObjectNSDelayedPerforming;

        let Some(mtm) = MainThreadMarker::new() else {
            return;
        };
        let app = NSApplication::sharedApplication(mtm);
        let window = app.currentEvent().and_then(|event| event.window(mtm));
        if let Some(window) = window.or_else(|| app.keyWindow()) {
            // Let egui finish this frame before AppKit minimizes the window.
            // SAFETY: NSWindow's selector takes one optional sender argument.
            unsafe {
                window.performSelector_withObject_afterDelay(sel!(miniaturize:), None, 0.0);
            }
        }
    }
    #[cfg(not(target_os = "macos"))]
    ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(true));
    #[cfg(target_os = "macos")]
    let _ = ctx;
}

/// The active backend matters: a Wayland session can also host X11 windows.
/// winit's Wayland backend cannot change a window's stacking level.
pub fn supports_window_level(display: raw_window_handle::RawDisplayHandle) -> bool {
    !matches!(display, raw_window_handle::RawDisplayHandle::Wayland(_))
}

/// Whether the mini player can keep its window without a taskbar entry.
/// Windows and X11 can; Wayland has no protocol for it, and macOS has the
/// Dock instead of a taskbar.
pub fn supports_hiding_from_taskbar(display: raw_window_handle::RawDisplayHandle) -> bool {
    use raw_window_handle::RawDisplayHandle;
    matches!(
        display,
        RawDisplayHandle::Windows(_) | RawDisplayHandle::Xlib(_) | RawDisplayHandle::Xcb(_)
    )
}

/// Keeps an X11 window out of the taskbar with `_NET_WM_STATE_SKIP_TASKBAR`.
///
/// winit can only do this on Windows, so this asks the window manager
/// directly. A window that is not mapped yet carries the state in its
/// property, which the window manager reads when it maps the window; a
/// mapped one asks the window manager, as EWMH requires. Any other handle is
/// left alone.
#[cfg(target_os = "linux")]
pub fn skip_x11_taskbar(window: raw_window_handle::RawWindowHandle) {
    use raw_window_handle::RawWindowHandle;
    let window = match window {
        RawWindowHandle::Xlib(handle) => match u32::try_from(handle.window) {
            Ok(window) => window,
            Err(_) => return,
        },
        RawWindowHandle::Xcb(handle) => handle.window.get(),
        _ => return,
    };
    if let Err(error) = x11::skip_taskbar(window) {
        log::warn!("could not hide the mini player from the taskbar: {error}");
    }
}

#[cfg(target_os = "linux")]
mod x11 {
    use x11rb::connection::Connection;
    use x11rb::protocol::xproto::{
        AtomEnum, ClientMessageEvent, ConnectionExt as _, EventMask, MapState, PropMode,
    };
    use x11rb::wrapper::ConnectionExt as _;

    /// `_NET_WM_STATE_ADD` in a `_NET_WM_STATE` client message.
    const ADD: u32 = 1;
    /// The request comes from an ordinary application.
    const FROM_APPLICATION: u32 = 1;

    pub(super) fn skip_taskbar(window: u32) -> Result<(), Box<dyn std::error::Error>> {
        let (connection, screen) = x11rb::connect(None)?;
        let root = connection.setup().roots[screen].root;
        let state = connection
            .intern_atom(false, b"_NET_WM_STATE")?
            .reply()?
            .atom;
        let skip = connection
            .intern_atom(false, b"_NET_WM_STATE_SKIP_TASKBAR")?
            .reply()?
            .atom;
        let mapped =
            connection.get_window_attributes(window)?.reply()?.map_state != MapState::UNMAPPED;
        if mapped {
            let event = ClientMessageEvent::new(32, window, state, message_data(skip));
            connection.send_event(
                false,
                root,
                EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY,
                event,
            )?;
        } else {
            connection.change_property32(
                PropMode::APPEND,
                window,
                state,
                AtomEnum::ATOM,
                &[skip],
            )?;
        }
        connection.flush()?;
        Ok(())
    }

    /// The `_NET_WM_STATE` request that adds one state.
    pub(super) fn message_data(atom: u32) -> [u32; 5] {
        [ADD, atom, 0, FROM_APPLICATION, 0]
    }
}

/// The main window's smallest size with no side panel open. The page and
/// its top bar fit beside the narrowest sidebar from here.
pub const MAIN_MIN_SIZE: [f32; 2] = [760.0, 520.0];

/// A remembered main window size to open at, or `None` for the default. Under
/// the minimum is not a size anyone chose, since the window cannot be dragged
/// that small, and opening at it leaves a window too small to find (#704).
pub fn usable_size(size: Option<[f32; 2]>) -> Option<[f32; 2]> {
    size.filter(|size| size[0] >= MAIN_MIN_SIZE[0] && size[1] >= MAIN_MIN_SIZE[1])
}

static FIXED_SIZE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Whether the main window keeps one size it was given, as demo shots ask,
/// so the interface must not raise its minimum.
pub fn fixed_size() -> bool {
    FIXED_SIZE.load(std::sync::atomic::Ordering::Relaxed)
}

/// Pins the main window to the size it is created with.
pub fn set_fixed_size(on: bool) {
    FIXED_SIZE.store(on, std::sync::atomic::Ordering::Relaxed);
}

/// Computes a clamped physical size and position so an unmaximized window
/// stays within `work`, returning `None` for each axis that already fits.
fn clamped_window_bounds(
    outer: egui::Rect,
    work: egui::Rect,
    min_size: egui::Vec2,
) -> (Option<egui::Vec2>, Option<egui::Pos2>) {
    if !work.is_positive() || !outer.is_positive() {
        return (None, None);
    }
    let min_w = min_size.x.min(work.width()).max(1.0);
    let min_h = min_size.y.min(work.height()).max(1.0);
    let target_w = outer.width().clamp(min_w, work.width()).round();
    let target_h = outer.height().clamp(min_h, work.height()).round();
    let size_changed =
        (target_w - outer.width()).abs() > 0.5 || (target_h - outer.height()).abs() > 0.5;
    let target_x = outer
        .left()
        .min(work.right() - target_w)
        .max(work.left())
        .round();
    let target_y = outer
        .top()
        .min(work.bottom() - target_h)
        .max(work.top())
        .round();
    let pos_changed = (target_x - outer.left()).abs() > 0.5 || (target_y - outer.top()).abs() > 0.5;
    (
        size_changed.then_some(egui::vec2(target_w, target_h)),
        pos_changed.then_some(egui::pos2(target_x, target_y)),
    )
}

/// Keeps an unmaximized window inside its current monitor's usable work area
/// on startup (for example when the default size exceeds a 768p display).
pub fn fit_to_monitor(ctx: &egui::Context, frame: &eframe::Frame) {
    let Some(window) = frame.winit_window() else {
        return;
    };
    if window.fullscreen().is_some() || window.is_maximized() || window.is_minimized() == Some(true)
    {
        return;
    }
    let Ok(pos) = window.outer_position() else {
        return;
    };
    let outer_size = window.outer_size();
    let inner_size = window.inner_size();
    let ok_work = {
        #[cfg(windows)]
        {
            use raw_window_handle::{HasWindowHandle, RawWindowHandle};
            window
                .window_handle()
                .ok()
                .and_then(|handle| match handle.as_raw() {
                    RawWindowHandle::Win32(win32) => win_frame::monitor_work_rect(win32.hwnd.get()),
                    _ => None,
                })
        }
        #[cfg(not(windows))]
        {
            None::<egui::Rect>
        }
    };
    let work = ok_work.or_else(|| {
        let monitor = window.current_monitor()?;
        let pos = monitor.position();
        let size = monitor.size();
        Some(egui::Rect::from_min_size(
            egui::pos2(pos.x as f32, pos.y as f32),
            egui::vec2(size.width as f32, size.height as f32),
        ))
    });
    let Some(work) = work else {
        return;
    };
    let pixels_per_point = ctx.input(|input| input.pixels_per_point).max(0.1);
    let outer = egui::Rect::from_min_size(
        egui::pos2(pos.x as f32, pos.y as f32),
        egui::vec2(outer_size.width as f32, outer_size.height as f32),
    );
    let chrome_x = (outer_size.width as f32 - inner_size.width as f32).max(0.0);
    let chrome_y = (outer_size.height as f32 - inner_size.height as f32).max(0.0);
    let scale = window.scale_factor() as f32;
    let min_outer = egui::vec2(
        MAIN_MIN_SIZE[0] * scale + chrome_x,
        MAIN_MIN_SIZE[1] * scale + chrome_y,
    );
    let (new_outer_size, new_pos) = clamped_window_bounds(outer, work, min_outer);
    if let Some(size) = new_outer_size {
        let inner_w = (size.x - chrome_x).max(1.0);
        let inner_h = (size.y - chrome_y).max(1.0);
        ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(
            egui::vec2(inner_w, inner_h) / pixels_per_point,
        ));
    }
    if let Some(target_pos) = new_pos {
        ctx.send_viewport_cmd(egui::ViewportCommand::OuterPosition(
            target_pos / pixels_per_point,
        ));
    }
}

/// Attaches the Win32 borderless-frame fix so custom-titlebar windows keep
/// their maximized bounds aligned to the monitor work area without `WS_CAPTION`
/// causing OpenGL drivers to offset the surface downward under the taskbar.
///
/// # Safety
/// `window` must be a live Win32 handle owned by the calling UI thread.
#[cfg(windows)]
pub unsafe fn attach_undecorated_frame(window: raw_window_handle::RawWindowHandle) {
    if let raw_window_handle::RawWindowHandle::Win32(handle) = window {
        unsafe { win_frame::attach(handle.hwnd.get()) };
    }
}

#[cfg(windows)]
mod win_frame {
    use std::cell::Cell;
    use std::ffi::c_void;
    use std::mem;

    use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM};
    use windows_sys::Win32::Graphics::Gdi::{
        GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromRect, MonitorFromWindow,
    };
    use windows_sys::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CallWindowProcW, DefWindowProcW, GWL_STYLE, GWLP_WNDPROC, GetPropW, GetWindowLongW,
        IsZoomed, MINMAXINFO, NCCALCSIZE_PARAMS, RemovePropW, STYLESTRUCT, SWP_FRAMECHANGED,
        SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER, SetPropW, SetWindowLongPtrW,
        SetWindowLongW, SetWindowPos, WM_GETMINMAXINFO, WM_NCCALCSIZE, WM_NCDESTROY,
        WM_STYLECHANGING, WNDPROC, WS_CAPTION, WS_THICKFRAME,
    };
    use windows_sys::core::{HRESULT, PCWSTR};

    #[repr(C)]
    struct Margins {
        cx_left_width: i32,
        cx_right_width: i32,
        cy_top_height: i32,
        cy_bottom_height: i32,
    }

    struct Hook {
        previous: Cell<isize>,
    }

    fn property() -> PCWSTR {
        const NAME: &[u16] = &[
            b'R' as u16,
            b'e' as u16,
            b's' as u16,
            b'o' as u16,
            b'n' as u16,
            b'i' as u16,
            b'x' as u16,
            b'F' as u16,
            b'r' as u16,
            b'a' as u16,
            b'm' as u16,
            b'e' as u16,
            0,
        ];
        NAME.as_ptr()
    }

    pub(super) fn monitor_work_rect(hwnd: isize) -> Option<egui::Rect> {
        let monitor = unsafe { MonitorFromWindow(hwnd as HWND, MONITOR_DEFAULTTONEAREST) };
        if monitor.is_null() {
            return None;
        }
        let mut info = MONITORINFO {
            cbSize: mem::size_of::<MONITORINFO>() as u32,
            rcMonitor: RECT {
                left: 0,
                top: 0,
                right: 0,
                bottom: 0,
            },
            rcWork: RECT {
                left: 0,
                top: 0,
                right: 0,
                bottom: 0,
            },
            dwFlags: 0,
        };
        if unsafe { GetMonitorInfoW(monitor, &mut info) } == 0 {
            return None;
        }
        let r = info.rcWork;
        Some(egui::Rect::from_min_max(
            egui::pos2(r.left as f32, r.top as f32),
            egui::pos2(r.right as f32, r.bottom as f32),
        ))
    }

    unsafe fn monitor_info_from_rect(rect: &RECT) -> Option<MONITORINFO> {
        let monitor = unsafe { MonitorFromRect(rect, MONITOR_DEFAULTTONEAREST) };
        if monitor.is_null() {
            return None;
        }
        let mut info: MONITORINFO = unsafe { mem::zeroed() };
        info.cbSize = mem::size_of::<MONITORINFO>() as u32;
        if unsafe { GetMonitorInfoW(monitor, &mut info) } != 0 {
            Some(info)
        } else {
            None
        }
    }

    unsafe fn monitor_info_from_window(hwnd: HWND) -> Option<MONITORINFO> {
        let monitor = unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) };
        if monitor.is_null() {
            return None;
        }
        let mut info: MONITORINFO = unsafe { mem::zeroed() };
        info.cbSize = mem::size_of::<MONITORINFO>() as u32;
        if unsafe { GetMonitorInfoW(monitor, &mut info) } != 0 {
            Some(info)
        } else {
            None
        }
    }

    unsafe fn extend_dwm_frame(hwnd: HWND) {
        const DWMAPI: &[u16] = &[
            b'd' as u16,
            b'w' as u16,
            b'm' as u16,
            b'a' as u16,
            b'p' as u16,
            b'i' as u16,
            b'.' as u16,
            b'd' as u16,
            b'l' as u16,
            b'l' as u16,
            0,
        ];
        type DwmExtendFn = unsafe extern "system" fn(HWND, *const Margins) -> HRESULT;
        let module = unsafe { LoadLibraryW(DWMAPI.as_ptr()) };
        if module.is_null() {
            return;
        }
        let proc =
            unsafe { GetProcAddress(module, c"DwmExtendFrameIntoClientArea".as_ptr().cast()) };
        if let Some(proc) = proc {
            let extend: DwmExtendFn = unsafe { mem::transmute(proc) };
            let margins = Margins {
                cx_left_width: 1,
                cx_right_width: 1,
                cy_top_height: 1,
                cy_bottom_height: 1,
            };
            unsafe {
                let _ = extend(hwnd, &margins);
            }
        }
    }

    pub(super) unsafe fn attach(hwnd: isize) {
        if hwnd == 0 {
            return;
        }
        let hwnd = hwnd as HWND;
        if !unsafe { GetPropW(hwnd, property()) }.is_null() {
            return;
        }
        let hook = Box::into_raw(Box::new(Hook {
            previous: Cell::new(0),
        }));
        if unsafe { SetPropW(hwnd, property(), hook.cast::<c_void>()) } == 0 {
            drop(unsafe { Box::from_raw(hook) });
            return;
        }
        let ours: WNDPROC = Some(procedure);
        let previous = unsafe {
            SetWindowLongPtrW(hwnd, GWLP_WNDPROC, mem::transmute::<WNDPROC, isize>(ours))
        };
        if previous == 0 {
            unsafe {
                RemovePropW(hwnd, property());
                drop(Box::from_raw(hook));
            }
            return;
        }
        unsafe { (*hook).previous.set(previous) };

        let style = unsafe { GetWindowLongW(hwnd, GWL_STYLE) } as u32;
        if (style & WS_THICKFRAME) != 0 {
            if (style & WS_CAPTION) != 0 {
                unsafe {
                    SetWindowLongW(hwnd, GWL_STYLE, (style & !WS_CAPTION) as i32);
                }
            }
            unsafe { extend_dwm_frame(hwnd) };
            unsafe {
                SetWindowPos(
                    hwnd,
                    std::ptr::null_mut(),
                    0,
                    0,
                    0,
                    0,
                    SWP_NOZORDER | SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_FRAMECHANGED,
                );
            }
        }
    }

    unsafe extern "system" fn procedure(
        hwnd: HWND,
        message: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        let hook = unsafe { GetPropW(hwnd, property()) }.cast::<Hook>();
        if hook.is_null() {
            return unsafe { DefWindowProcW(hwnd, message, wparam, lparam) };
        }
        if message == WM_NCDESTROY {
            unsafe {
                RemovePropW(hwnd, property());
                let hook = Box::from_raw(hook);
                let previous = hook.previous.get();
                SetWindowLongPtrW(hwnd, GWLP_WNDPROC, previous);
                return forward(previous, hwnd, message, wparam, lparam);
            }
        }
        let previous = unsafe { (*hook).previous.get() };

        if message == WM_STYLECHANGING && wparam == GWL_STYLE as WPARAM && lparam != 0 {
            let styles = unsafe { &mut *(lparam as *mut STYLESTRUCT) };
            if (styles.styleNew & WS_THICKFRAME) != 0 {
                styles.styleNew &= !WS_CAPTION;
            }
        }

        if message == WM_NCCALCSIZE {
            let style = unsafe { GetWindowLongW(hwnd, GWL_STYLE) } as u32;
            if (style & WS_THICKFRAME) != 0 {
                if wparam != 0 && lparam != 0 && unsafe { IsZoomed(hwnd) } != 0 {
                    let params = unsafe { &mut *(lparam as *mut NCCALCSIZE_PARAMS) };
                    if let Some(info) = unsafe { monitor_info_from_rect(&params.rgrc[0]) } {
                        params.rgrc[0] = info.rcWork;
                    }
                }
                return 0;
            }
        }

        if message == WM_GETMINMAXINFO && lparam != 0 {
            let result = unsafe { forward(previous, hwnd, message, wparam, lparam) };
            let style = unsafe { GetWindowLongW(hwnd, GWL_STYLE) } as u32;
            if (style & WS_THICKFRAME) != 0
                && let Some(info) = unsafe { monitor_info_from_window(hwnd) }
            {
                let mmi = unsafe { &mut *(lparam as *mut MINMAXINFO) };
                let max_w = (info.rcWork.right - info.rcWork.left).max(1);
                let max_h = (info.rcWork.bottom - info.rcWork.top).max(1);
                mmi.ptMaxPosition.x = info.rcWork.left - info.rcMonitor.left;
                mmi.ptMaxPosition.y = info.rcWork.top - info.rcMonitor.top;
                mmi.ptMaxSize.x = max_w;
                mmi.ptMaxSize.y = max_h;
                if mmi.ptMinTrackSize.x > max_w {
                    mmi.ptMinTrackSize.x = max_w;
                }
                if mmi.ptMinTrackSize.y > max_h {
                    mmi.ptMinTrackSize.y = max_h;
                }
            }
            return result;
        }

        unsafe { forward(previous, hwnd, message, wparam, lparam) }
    }

    unsafe fn forward(
        previous: isize,
        hwnd: HWND,
        message: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        let procedure: WNDPROC = unsafe { mem::transmute(previous) };
        unsafe { CallWindowProcW(procedure, hwnd, message, wparam, lparam) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_window_points_arm_at_the_store_pack_and_others_at_the_guide() {
        use fastframe_graphics::{Cause, Trouble};
        let english = crate::i18n::Locale::English;
        let details = "egui_glow requires opengl 2.0+";
        let arm = no_window_dialog(
            english,
            &Trouble::new("Resonix", Cause::WindowsOnArm, details, Some(DOWNLOAD_PAGE)),
        );
        assert!(arm.body.contains("Compatibility Pack"));
        assert!(
            arm.link
                .as_deref()
                .is_some_and(|link| link.starts_with("ms-windows-store:"))
        );

        let x64 = no_window_dialog(
            english,
            &Trouble::new(
                "Resonix",
                Cause::NoGraphicsDriver,
                details,
                Some(DOWNLOAD_PAGE),
            ),
        );
        assert_eq!(x64.title, "Resonix cannot open its window");
        assert_eq!(x64.link.as_deref(), Some(DOWNLOAD_PAGE));
        assert!(x64.body.contains("OpenGL 2.0"));
        assert!(x64.body.contains("virtual machine"));
        assert!(x64.body.contains(DOWNLOAD_PAGE));
        assert!(!x64.body.contains("{url}"));
        assert_eq!(
            (x64.open_label.as_str(), x64.close_label.as_str()),
            ("Open page", "Close")
        );
    }

    #[test]
    fn only_the_wayland_backend_lacks_window_level_control() {
        use raw_window_handle::{
            RawDisplayHandle, WaylandDisplayHandle, XcbDisplayHandle, XlibDisplayHandle,
        };
        let wayland = WaylandDisplayHandle::new(std::ptr::NonNull::dangling());
        assert!(!supports_window_level(RawDisplayHandle::Wayland(wayland)));
        assert!(supports_window_level(RawDisplayHandle::Xlib(
            XlibDisplayHandle::new(None, 0)
        )));
        assert!(supports_window_level(RawDisplayHandle::Xcb(
            XcbDisplayHandle::new(None, 0)
        )));
    }

    #[test]
    fn only_windows_and_x11_can_hide_the_mini_player_from_the_taskbar() {
        use raw_window_handle::{
            AppKitDisplayHandle, RawDisplayHandle, WaylandDisplayHandle, WindowsDisplayHandle,
            XcbDisplayHandle, XlibDisplayHandle,
        };
        let wayland = WaylandDisplayHandle::new(std::ptr::NonNull::dangling());
        assert!(!supports_hiding_from_taskbar(RawDisplayHandle::Wayland(
            wayland
        )));
        assert!(!supports_hiding_from_taskbar(RawDisplayHandle::AppKit(
            AppKitDisplayHandle::new()
        )));
        assert!(supports_hiding_from_taskbar(RawDisplayHandle::Windows(
            WindowsDisplayHandle::new()
        )));
        assert!(supports_hiding_from_taskbar(RawDisplayHandle::Xlib(
            XlibDisplayHandle::new(None, 0)
        )));
        assert!(supports_hiding_from_taskbar(RawDisplayHandle::Xcb(
            XcbDisplayHandle::new(None, 0)
        )));
    }

    /// EWMH's layout: add, the state, no second state, from an application.
    #[cfg(target_os = "linux")]
    #[test]
    fn the_skip_taskbar_request_adds_one_state_as_an_application() {
        assert_eq!(x11::message_data(42), [1, 42, 0, 1, 0]);
    }

    /// Needs an X server (`DISPLAY`), so it is not part of the ordinary
    /// suite. The window is never mapped, so nothing appears on screen.
    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "needs an X server"]
    fn an_unmapped_x11_window_keeps_its_states_and_skips_the_taskbar() {
        use x11rb::connection::Connection;
        use x11rb::protocol::xproto::{AtomEnum, ConnectionExt as _, CreateWindowAux, WindowClass};
        use x11rb::wrapper::ConnectionExt as _;

        let (connection, screen) = x11rb::connect(None).expect("an X server");
        let root = connection.setup().roots[screen].root;
        let window = connection.generate_id().unwrap();
        connection
            .create_window(
                0,
                window,
                root,
                0,
                0,
                1,
                1,
                0,
                WindowClass::INPUT_OUTPUT,
                0,
                &CreateWindowAux::new(),
            )
            .unwrap();
        let atom = |name: &[u8]| {
            connection
                .intern_atom(false, name)
                .unwrap()
                .reply()
                .unwrap()
                .atom
        };
        let state = atom(b"_NET_WM_STATE");
        let above = atom(b"_NET_WM_STATE_ABOVE");
        let skip = atom(b"_NET_WM_STATE_SKIP_TASKBAR");
        connection
            .change_property32(
                x11rb::protocol::xproto::PropMode::REPLACE,
                window,
                state,
                AtomEnum::ATOM,
                &[above],
            )
            .unwrap();
        connection.flush().unwrap();

        x11::skip_taskbar(window).unwrap();

        let states: Vec<u32> = connection
            .get_property(false, window, state, AtomEnum::ATOM, 0, 16)
            .unwrap()
            .reply()
            .unwrap()
            .value32()
            .unwrap()
            .collect();
        connection.destroy_window(window).unwrap();
        connection.flush().unwrap();
        assert_eq!(states, vec![above, skip]);
    }

    /// A remembered size under the minimum is not one anyone chose, since the
    /// window cannot be dragged that small. It is not restored, so the window
    /// opens at its default size instead.
    #[test]
    fn a_remembered_size_below_the_minimum_is_not_restored() {
        assert_eq!(usable_size(Some([64.0, 64.0])), None);
        assert_eq!(usable_size(Some([MAIN_MIN_SIZE[0] - 1.0, 800.0])), None);
        assert_eq!(usable_size(Some([1240.0, MAIN_MIN_SIZE[1] - 1.0])), None);
        assert_eq!(usable_size(None), None);
        for size in [MAIN_MIN_SIZE, [1240.0, 800.0], [1920.0, 1129.0]] {
            assert_eq!(usable_size(Some(size)), Some(size));
        }
    }

    #[test]
    fn oversized_unmaximized_window_is_clamped_into_monitor_work_area() {
        let work = egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1366.0, 738.0));
        let outer = egui::Rect::from_min_size(egui::pos2(63.0, 0.0), egui::vec2(1240.0, 800.0));
        let (size, pos) =
            clamped_window_bounds(outer, work, egui::vec2(MAIN_MIN_SIZE[0], MAIN_MIN_SIZE[1]));
        assert_eq!(size, Some(egui::vec2(1240.0, 738.0)));
        assert_eq!(pos, None);

        // A window pushed partly under the taskbar shifts back into work area.
        let shifted = egui::Rect::from_min_size(egui::pos2(63.0, 40.0), egui::vec2(1240.0, 738.0));
        let (size, pos) = clamped_window_bounds(
            shifted,
            work,
            egui::vec2(MAIN_MIN_SIZE[0], MAIN_MIN_SIZE[1]),
        );
        assert_eq!(size, None);
        assert_eq!(pos, Some(egui::pos2(63.0, 0.0)));

        // A window that already fits inside work area is left untouched.
        let fitting = egui::Rect::from_min_size(egui::pos2(80.0, 40.0), egui::vec2(1100.0, 680.0));
        assert_eq!(
            clamped_window_bounds(
                fitting,
                work,
                egui::vec2(MAIN_MIN_SIZE[0], MAIN_MIN_SIZE[1])
            ),
            (None, None)
        );
    }
}
