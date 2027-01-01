//! The settings window: an ordinary window with a webview in it.
//!
//! The notch cannot be a webview, because a webview window cannot be
//! transparent ([0013](../docs/decisions/0013-the-orb-is-an-overlay-on-the-same-stream.md)).
//! Nothing about a settings window wants to be transparent, and the alternative
//! is drawing text fields and checkboxes with a rasteriser, which is building a
//! GUI toolkit to avoid a dependency.
//!
//! It brings no windowing crate with it. `WebViewBuilder::build` takes anything
//! implementing `HasWindowHandle`, and the notch's thread already has a message
//! loop -- so this is another `CreateWindowExW` on the same loop, and
//! [`Handle`] is the fifteen lines that let wry sit in it.

// The one settings window, kept alive as long as it is open. Dropping it closes
// the webview, so this is also how "already open" is answered.
thread_local! {
    static OPEN: std::cell::RefCell<Option<Settings>> = const { std::cell::RefCell::new(None) };
}

struct Settings {
    hwnd: windows_sys::Win32::Foundation::HWND,
    /// Dropped when the window closes, which is what tears the webview down.
    /// Never read; held.
    _webview: wry::WebView,
}

/// A window handle wry will accept, so no windowing crate is needed for one
/// window.
struct Handle(windows_sys::Win32::Foundation::HWND);

impl raw_window_handle::HasWindowHandle for Handle {
    fn window_handle(
        &self,
    ) -> std::result::Result<raw_window_handle::WindowHandle<'_>, raw_window_handle::HandleError>
    {
        let mut handle = raw_window_handle::Win32WindowHandle::new(
            std::num::NonZeroIsize::new(self.0 as isize)
                .ok_or(raw_window_handle::HandleError::Unavailable)?,
        );
        // SAFETY: the module instance for a window this process created.
        handle.hinstance = std::num::NonZeroIsize::new(unsafe {
            windows_sys::Win32::System::LibraryLoader::GetModuleHandleW(std::ptr::null()) as isize
        });
        let raw = raw_window_handle::RawWindowHandle::Win32(handle);
        // SAFETY: the HWND outlives this borrow -- `Settings` owns the window
        // and the webview together, and destroys neither before the other.
        Ok(unsafe { raw_window_handle::WindowHandle::borrow_raw(raw) })
    }
}

/// The settings window's class, separate from the notch's because it wants the
/// ordinary window procedure and a frame.
const SETTINGS_CLASS: &[u16] = &[
    b'I' as u16, b'R' as u16, b'A' as u16, b'S' as u16, b'e' as u16, b't' as u16, 0,
];
const SETTINGS_SIZE: (i32, i32) = (1000, 720);

/// Opens the settings window, or brings it forward if it is already open.
/// `scale` is the notch's: both are per-monitor aware, so sizes are real pixels.
///
/// Every failure here is logged and swallowed, on the same terms as the rest of
/// this module: no WebView2 runtime, no screen to point it at, a window that
/// will not open. None of them may stop IRA answering questions, and none of
/// them may take the notch down with them.
pub fn open(port: u16, scale: f32) {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        IsWindow, SetForegroundWindow, ShowWindow, SW_RESTORE,
    };

    // The handle is copied out and the borrow dropped before anything is done
    // with it: `SetForegroundWindow` dispatches messages, and so does dropping
    // a `WebView`.
    let open = OPEN.with(|cell| cell.borrow().as_ref().map(|s| s.hwnd));

    if let Some(hwnd) = open {
        // SAFETY: a handle this module created; `IsWindow` tolerates a stale one.
        unsafe {
            if IsWindow(hwnd) != 0 {
                ShowWindow(hwnd, SW_RESTORE);
                SetForegroundWindow(hwnd);
                return;
            }
        }
        // Closed behind our back. Take the stale one out and let it drop here,
        // outside the borrow, before building its replacement.
        let stale = OPEN.with(|cell| cell.borrow_mut().take());
        drop(stale);
    }

    match build_settings(port, scale) {
        // Stored after it is built, so nothing is borrowed while the window
        // being created is sending messages back here.
        Ok(settings) => OPEN.with(|cell| *cell.borrow_mut() = Some(settings)),
        Err(e) => tracing::error!("settings window would not open: {e}"),
    }
}

fn build_settings(port: u16, scale: f32) -> anyhow::Result<Settings> {
    use windows_sys::Win32::Foundation::HWND;
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, LoadCursorW, RegisterClassW, SetForegroundWindow,
        ShowWindow, CS_HREDRAW, CS_VREDRAW, CW_USEDEFAULT, IDC_ARROW, SW_SHOW, WNDCLASSW,
        WS_OVERLAPPEDWINDOW,
    };

    // SAFETY: a class registered with a static name and the default window
    // procedure, then a window created from it. The handle is checked.
    let hwnd: HWND = unsafe {
        let instance = GetModuleHandleW(std::ptr::null());
        let class = WNDCLASSW {
            style: CS_HREDRAW | CS_VREDRAW,
            lpfnWndProc: Some(settings_proc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: instance as _,
            hIcon: std::ptr::null_mut(),
            hCursor: LoadCursorW(std::ptr::null_mut(), IDC_ARROW),
            hbrBackground: std::ptr::null_mut(),
            lpszMenuName: std::ptr::null(),
            lpszClassName: SETTINGS_CLASS.as_ptr(),
        };
        RegisterClassW(&class);

        let title: Vec<u16> = "IRA — settings"
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        let hwnd = CreateWindowExW(
            0,
            SETTINGS_CLASS.as_ptr(),
            title.as_ptr(),
            WS_OVERLAPPEDWINDOW,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            (SETTINGS_SIZE.0 as f32 * scale) as i32,
            (SETTINGS_SIZE.1 as f32 * scale) as i32,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            instance as _,
            std::ptr::null_mut(),
        );
        if hwnd.is_null() {
            return Err(anyhow::anyhow!("CreateWindowEx failed"));
        }
        ShowWindow(hwnd, SW_SHOW);
        SetForegroundWindow(hwnd);
        hwnd
    };

    // WebView2 keeps a browser profile -- cache, cookies, local storage, a
    // crash handler -- and left to itself it puts it in a folder called
    // `ira.exe.WebView2` beside the executable. For an installed IRA that is
    // the install directory: a few megabytes of browser state written where the
    // program lives, outside the one directory the README promises holds
    // everything, and still there after an uninstall. Found by installing her.
    //
    // ponytail: leaked, because the builder wants a `&mut` that outlives the
    // webview and this is a window someone opens now and then. If settings ever
    // opens in a loop, make it a process-wide singleton.
    let context: &'static mut wry::WebContext = Box::leak(Box::new(wry::WebContext::new(Some(
        crate::paths::in_data("webview"),
    ))));

    // Same origin as the page, so the settings page's saves pass the
    // cross-site guard for the same reason the talk button's presses do.
    let window = hwnd as isize;
    let webview = wry::WebViewBuilder::new_with_web_context(context)
        .with_url(format!("http://127.0.0.1:{port}/settings"))
        // A right-click menu offering "View source" on a settings form is a way
        // to break it, not a feature.
        .with_devtools(false)
        // The page draws the title bar, so its buttons and its drag strip ask
        // the window to do what a title bar would. Nothing else is accepted.
        .with_ipc_handler(move |req| window_command(window as _, req.body()))
        .build(&Handle(hwnd))?;

    Ok(Settings { hwnd, _webview: webview })
}

/// What the settings page's own title bar asked for: minimise, close, a drag
/// from the strip, or a resize from its top edge.
///
/// Posted, not sent, and never done in place: this runs inside a WebView2
/// callback, and a move loop entered here -- or the webview torn down by a
/// close -- would happen under the webview's own feet. Dragging and resizing
/// are the window's own `WM_NCLBUTTONDOWN` handling, so snapping, the move
/// cursor and the resize outline are all Windows'.
fn window_command(hwnd: windows_sys::Win32::Foundation::HWND, what: &str) {
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::ReleaseCapture;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GetCursorPos, PostMessageW, ShowWindow, HTCAPTION, HTTOP, HTTOPLEFT, HTTOPRIGHT, SW_MINIMIZE,
        WM_CLOSE, WM_NCLBUTTONDOWN,
    };
    let hit = match what {
        "min" => {
            // SAFETY: the window this webview lives in.
            unsafe { ShowWindow(hwnd, SW_MINIMIZE) };
            return;
        }
        "close" => {
            // SAFETY: as above; the close is handled after this returns.
            unsafe { PostMessageW(hwnd, WM_CLOSE, 0, 0) };
            return;
        }
        "drag" => HTCAPTION,
        "n" => HTTOP,
        "nw" => HTTOPLEFT,
        "ne" => HTTOPRIGHT,
        _ => return,
    };
    // SAFETY: a POINT that outlives the call, and a window this module owns.
    // The webview holds the mouse after a press; the window cannot take a
    // drag until it lets go.
    unsafe {
        let mut at = std::mem::zeroed();
        GetCursorPos(&mut at);
        ReleaseCapture();
        let packed = ((at.y as u16 as isize) << 16) | at.x as u16 as isize;
        PostMessageW(hwnd, WM_NCLBUTTONDOWN, hit as usize, packed);
    }
}

/// Closing the settings window must not close IRA.
///
/// The notch's own procedure posts a quit message on `WM_DESTROY`, because the
/// notch going away means the process is going away. This window is the opposite:
/// it is opened and closed as often as you like, and the default handling --
/// destroy the window, leave the message loop alone -- is exactly right.
unsafe extern "system" fn settings_proc(
    hwnd: windows_sys::Win32::Foundation::HWND,
    msg: u32,
    wparam: windows_sys::Win32::Foundation::WPARAM,
    lparam: windows_sys::Win32::Foundation::LPARAM,
) -> windows_sys::Win32::Foundation::LRESULT {
    use windows_sys::Win32::UI::HiDpi::{GetDpiForWindow, GetSystemMetricsForDpi};
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        DefWindowProcW, GetClientRect, IsZoomed, SetWindowPos, NCCALCSIZE_PARAMS, SM_CXPADDEDBORDER,
        SM_CYFRAME, SWP_NOACTIVATE, SWP_NOZORDER, WM_DESTROY, WM_DPICHANGED, WM_NCCALCSIZE, WM_SIZE,
    };
    match msg {
        // No title bar: the page draws its own. Windows works out the frame as
        // usual and the top of it is given back to the page, so the sides and
        // bottom keep their invisible resize borders, and the window keeps its
        // shadow, rounded corners and snapping -- it is still a framed window,
        // only without a caption. The page's own strip does the top edge.
        WM_NCCALCSIZE if wparam != 0 => {
            // SAFETY: with wparam set, lparam is an NCCALCSIZE_PARAMS Windows
            // owns for the duration of the call.
            unsafe {
                let params = &mut *(lparam as *mut NCCALCSIZE_PARAMS);
                let top = params.rgrc[0].top;
                DefWindowProcW(hwnd, msg, wparam, lparam);
                params.rgrc[0].top = top;
                // Maximised, the frame hangs off the screen's edge; without it
                // the top of the page would too.
                if IsZoomed(hwnd) != 0 {
                    let dpi = GetDpiForWindow(hwnd);
                    params.rgrc[0].top +=
                        GetSystemMetricsForDpi(SM_CYFRAME, dpi) + GetSystemMetricsForDpi(SM_CXPADDEDBORDER, dpi);
                }
            }
            0
        }
        // Dragged to a monitor with another scale, or the scale changed: take
        // the size Windows suggests, which keeps the window the same physical
        // size. The webview follows through WM_SIZE below.
        WM_DPICHANGED => {
            // SAFETY: for this message `lparam` is a RECT Windows owns for the
            // duration of the call.
            unsafe {
                let r = &*(lparam as *const windows_sys::Win32::Foundation::RECT);
                SetWindowPos(
                    hwnd,
                    std::ptr::null_mut(),
                    r.left,
                    r.top,
                    r.right - r.left,
                    r.bottom - r.top,
                    SWP_NOZORDER | SWP_NOACTIVATE,
                );
            }
            0
        }
        // The webview is a child window and does not resize itself.
        //
        // Deliberately reads nothing shared: this arrives during
        // `CreateWindowExW`, before the window has been stored anywhere, and
        // everything it needs is the window it was sent to.
        WM_SIZE => {
            // SAFETY: a valid HWND and a RECT that outlives the call.
            unsafe {
                let mut rect = std::mem::zeroed();
                if GetClientRect(hwnd, &mut rect) != 0 {
                    resize_webview(hwnd, rect.right, rect.bottom);
                }
            }
            0
        }
        // Forget it, so the next press of Settings builds a new one rather than
        // trying to raise a window that is gone.
        WM_DESTROY => {
            // Taken out under the borrow and dropped after it: dropping a
            // `WebView` tears down a window, which dispatches messages.
            let gone = OPEN.with(|cell| {
                let mut open = cell.try_borrow_mut().ok()?;
                open.as_ref().is_some_and(|s| s.hwnd == hwnd).then(|| open.take()).flatten()
            });
            drop(gone);
            0
        }
        // SAFETY: forwarding the message exactly as it arrived.
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

/// Stretches the webview's child window over its parent's client area.
///
/// wry sets the bounds itself when it is built as a root webview, but nothing
/// tells it the window has been resized since.
fn resize_webview(parent: windows_sys::Win32::Foundation::HWND, w: i32, h: i32) {
    use windows_sys::Win32::UI::WindowsAndMessaging::{GetWindow, MoveWindow, GW_CHILD};
    // SAFETY: a valid parent handle; `GetWindow` returns null when it has no
    // child, and `MoveWindow` is not called on null.
    unsafe {
        let child = GetWindow(parent, GW_CHILD);
        if !child.is_null() {
            MoveWindow(child, 0, 0, w, h, 1);
        }
    }
}
