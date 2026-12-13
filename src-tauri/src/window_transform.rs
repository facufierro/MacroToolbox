use winapi::shared::windef::{
    DPI_AWARENESS_CONTEXT, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, DPI_AWARENESS_SYSTEM_AWARE,
    DPI_AWARENESS_UNAWARE, HMONITOR, HWND, POINT, RECT,
};
use winapi::um::winuser::*;

mod presentation;

const FRAME_EX_STYLES: i32 =
    (WS_EX_WINDOWEDGE | WS_EX_CLIENTEDGE | WS_EX_DLGMODALFRAME | WS_EX_STATICEDGE) as i32;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Sizing {
    Original,
    Stretch,
    Fit,
}

#[derive(Clone, Copy)]
pub enum WindowTransform {
    Borderless,
    Stretch,
    Fit,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Mode {
    borderless: bool,
    sizing: Sizing,
}

impl Mode {
    fn toggled(self, transform: WindowTransform) -> Self {
        match transform {
            WindowTransform::Borderless => Self {
                borderless: !self.borderless,
                ..self
            },
            WindowTransform::Stretch | WindowTransform::Fit => {
                let sizing = match transform {
                    WindowTransform::Stretch => Sizing::Stretch,
                    _ => Sizing::Fit,
                };
                Self {
                    sizing: if self.sizing == sizing {
                        Sizing::Original
                    } else {
                        sizing
                    },
                    ..self
                }
            }
        }
    }

    fn enabled(self, transform: WindowTransform) -> bool {
        match transform {
            WindowTransform::Borderless => self.borderless,
            WindowTransform::Stretch => self.sizing == Sizing::Stretch,
            WindowTransform::Fit => self.sizing == Sizing::Fit,
        }
    }
}

pub struct WindowTransformState {
    hwnd: isize,
    process_id: u32,
    thread_id: u32,
    style: i32,
    ex_style: i32,
    placement: WINDOWPLACEMENT,
    original_client: RECT,
    mode: Mode,
    restore_pending: bool,
    presentation: Option<presentation::WindowView>,
}

impl WindowTransformState {
    pub fn capture(hwnd: HWND) -> Result<Self, String> {
        let _dpi = PhysicalCoordinates::enter()?;
        unsafe {
            let mut placement: WINDOWPLACEMENT = std::mem::zeroed();
            placement.length = std::mem::size_of::<WINDOWPLACEMENT>() as u32;
            if GetWindowPlacement(hwnd, &mut placement) == 0 {
                return Err(windows_error("read current window placement"));
            }
            let original_client = client_bounds(hwnd)?;
            if original_client.right <= original_client.left
                || original_client.bottom <= original_client.top
                || IsIconic(hwnd) != 0
            {
                return Err("Restore the target window before changing its size".into());
            }
            let mut process_id = 0;
            let thread_id = GetWindowThreadProcessId(hwnd, &mut process_id);
            Ok(Self {
                hwnd: hwnd as isize,
                process_id,
                thread_id,
                style: GetWindowLongW(hwnd, GWL_STYLE),
                ex_style: GetWindowLongW(hwnd, GWL_EXSTYLE),
                placement,
                original_client,
                mode: Mode {
                    borderless: false,
                    sizing: Sizing::Original,
                },
                restore_pending: false,
                presentation: None,
            })
        }
    }

    // A saved HWND may be recycled after its process exits. Never restore another app's window.
    pub fn is_current(&self) -> bool {
        unsafe {
            let mut process_id = 0;
            let thread_id = GetWindowThreadProcessId(self.hwnd as HWND, &mut process_id);
            thread_id != 0 && thread_id == self.thread_id && process_id == self.process_id
        }
    }

    pub fn needs_restore(&self) -> bool {
        self.restore_pending || self.mode.borderless || self.mode.sizing != Sizing::Original
    }

    pub fn toggle(&mut self, transform: WindowTransform) -> Result<bool, String> {
        let _dpi = PhysicalCoordinates::enter()?;
        if !self.is_current() {
            return Err("The target window has closed".into());
        }
        let previous = self.mode;
        self.mode = self.mode.toggled(transform);
        if let Err(error) = self.apply() {
            self.mode = previous;
            let restored = self.apply();
            self.restore_pending = restored.is_err();
            return match restored {
                Ok(()) => Err(error),
                Err(restore_error) => Err(format!(
                    "{error}; restoring the previous state also failed: {restore_error}"
                )),
            };
        }
        self.restore_pending = false;
        Ok(self.mode.enabled(transform))
    }

    pub fn restore(&mut self) -> Result<(), String> {
        self.presentation = None;
        if !self.is_current() {
            return Ok(());
        }
        let _dpi = PhysicalCoordinates::enter()?;
        self.mode = Mode {
            borderless: false,
            sizing: Sizing::Original,
        };
        self.apply()
    }

    fn apply(&mut self) -> Result<(), String> {
        // Stop presentation before touching its source or restoring another sizing mode.
        self.presentation = None;
        let native = self.apply_layout(self.mode);
        let needs_cover = self.mode.borderless && unsafe { has_native_frame(self.hwnd as HWND)? };
        if needs_cover {
            // The game maintained its own frame. Restore its native layout before masking the
            // decoration so its client and input coordinates remain under the game's control.
            self.apply_layout(Mode {
                borderless: false,
                ..self.mode
            })?;
        } else {
            native?;
        }
        let view = match (self.mode.sizing, needs_cover) {
            (Sizing::Fit, _) => Some(presentation::ViewMode::Fit),
            (_, true) => Some(presentation::ViewMode::CoverFrame),
            _ => None,
        };
        if let Some(view) = view {
            self.presentation = Some(presentation::WindowView::new(
                self.hwnd,
                self.process_id,
                self.thread_id,
                view,
            )?);
        }
        Ok(())
    }

    fn apply_layout(&self, mode: Mode) -> Result<(), String> {
        unsafe {
            let hwnd = self.hwnd as HWND;
            let style = if mode.borderless {
                self.style & !(WS_OVERLAPPEDWINDOW as i32)
            } else {
                self.style
            };
            let ex_style = if mode.borderless {
                self.ex_style & !FRAME_EX_STYLES
            } else {
                self.ex_style
            };
            // Visibility and minimize/maximize flags are live state, not frame configuration.
            let live_flags = (WS_VISIBLE | WS_MINIMIZE | WS_MAXIMIZE) as i32;
            let style = (style & !live_flags) | (GetWindowLongW(hwnd, GWL_STYLE) & live_flags);
            set_window_style(hwnd, GWL_STYLE, style)?;
            set_window_style(hwnd, GWL_EXSTYLE, ex_style)?;

            if mode.sizing == Sizing::Original && !mode.borderless {
                let mut placement = self.placement;
                placement.length = std::mem::size_of::<WINDOWPLACEMENT>() as u32;
                if SetWindowPlacement(hwnd, &placement) == 0 {
                    return Err(windows_error("restore previous window placement"));
                }
                if SetWindowPos(
                    hwnd,
                    std::ptr::null_mut(),
                    0,
                    0,
                    0,
                    0,
                    SWP_FRAMECHANGED | SWP_NOACTIVATE | SWP_NOZORDER | SWP_NOMOVE | SWP_NOSIZE,
                ) == 0
                {
                    return Err(windows_error("update the window frame"));
                }
                return Ok(());
            }

            let client = match mode.sizing {
                // Removing a frame must shrink the outer bounds, not enlarge the game's client.
                // Reusing the saved outer placement here would change the render resolution.
                Sizing::Original => self.original_client,
                Sizing::Fit => centered_client_bounds(
                    monitor_bounds(hwnd)?,
                    (
                        self.original_client.right - self.original_client.left,
                        self.original_client.bottom - self.original_client.top,
                    ),
                )?,
                Sizing::Stretch => monitor_bounds(hwnd)?,
            };
            if mode.sizing != Sizing::Original && (IsZoomed(hwnd) != 0 || IsIconic(hwnd) != 0) {
                let mut placement: WINDOWPLACEMENT = std::mem::zeroed();
                placement.length = std::mem::size_of::<WINDOWPLACEMENT>() as u32;
                if GetWindowPlacement(hwnd, &mut placement) == 0 {
                    return Err(windows_error("read window placement"));
                }
                placement.showCmd = SW_SHOWNOACTIVATE as u32;
                if SetWindowPlacement(hwnd, &placement) == 0 {
                    return Err(windows_error("restore the window for resizing"));
                }
            }
            let mut outer = client;
            if AdjustWindowRectExForDpi(
                &mut outer,
                style as u32,
                (!GetMenu(hwnd).is_null()) as i32,
                ex_style as u32,
                GetDpiForWindow(hwnd),
            ) == 0
            {
                return Err(windows_error("calculate the window frame"));
            }
            resize_client(hwnd, client, outer)
        }
    }
}

pub(super) struct PhysicalCoordinates(DPI_AWARENESS_CONTEXT);

impl PhysicalCoordinates {
    pub(super) fn enter() -> Result<Self, String> {
        Self::enter_context(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2)
    }

    fn enter_context(context: DPI_AWARENESS_CONTEXT) -> Result<Self, String> {
        let previous = unsafe { SetThreadDpiAwarenessContext(context) };
        if previous.is_null() {
            Err(windows_error("set the thread's DPI coordinate space"))
        } else {
            Ok(Self(previous))
        }
    }
}

impl Drop for PhysicalCoordinates {
    fn drop(&mut self) {
        unsafe {
            SetThreadDpiAwarenessContext(self.0);
        }
    }
}

fn windows_error(action: &str) -> String {
    format!("Failed to {action}: {}", std::io::Error::last_os_error())
}

unsafe fn has_native_frame(hwnd: HWND) -> Result<bool, String> {
    let mut info: WINDOWINFO = std::mem::zeroed();
    info.cbSize = std::mem::size_of::<WINDOWINFO>() as u32;
    if GetWindowInfo(hwnd, &mut info) == 0 {
        return Err(windows_error("verify the updated window frame"));
    }
    let has_frame_style = info.dwStyle & (WS_CAPTION | WS_THICKFRAME) != 0
        || info.dwExStyle & FRAME_EX_STYLES as u32 != 0;
    // Custom windows can keep frame styles while sizing the client to the full window.
    Ok(has_frame_style && EqualRect(&info.rcWindow, &info.rcClient) == 0)
}

unsafe fn set_window_style(hwnd: HWND, index: i32, value: i32) -> Result<(), String> {
    // Zero is also a successful previous style, so clear and inspect the last error.
    #[link(name = "kernel32")]
    extern "system" {
        fn SetLastError(error: u32);
    }
    SetLastError(0);
    if SetWindowLongW(hwnd, index, value) == 0
        && std::io::Error::last_os_error().raw_os_error() != Some(0)
    {
        return Err(windows_error(
            "change the window frame (check the target app's permissions)",
        ));
    }
    Ok(())
}

fn monitor_bounds(hwnd: HWND) -> Result<RECT, String> {
    unsafe { monitor_rect(MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST)) }
}

unsafe fn monitor_rect(monitor: HMONITOR) -> Result<RECT, String> {
    let mut info: MONITORINFO = std::mem::zeroed();
    info.cbSize = std::mem::size_of::<MONITORINFO>() as u32;
    if GetMonitorInfoW(monitor, &mut info) == 0 {
        return Err(windows_error("read monitor bounds"));
    }
    Ok(info.rcMonitor)
}

fn centered_client_bounds(monitor: RECT, (width, height): (i32, i32)) -> Result<RECT, String> {
    let available_width = monitor.right - monitor.left;
    let available_height = monitor.bottom - monitor.top;
    if width <= 0 || height <= 0 || available_width <= 0 || available_height <= 0 {
        return Err("Cannot center an empty window or monitor".into());
    }
    // This is the unscaled source. Presentation enlarges its pixels independently of the client
    // bounds, so the game does not receive a larger WM_SIZE and change its render resolution.
    let left = monitor.left + (available_width - width) / 2;
    let top = monitor.top + (available_height - height) / 2;
    Ok(RECT {
        left,
        top,
        right: left + width,
        bottom: top + height,
    })
}

fn fitted_image_bounds(monitor: RECT, (width, height): (i32, i32)) -> Result<RECT, String> {
    let available_width = monitor.right - monitor.left;
    let available_height = monitor.bottom - monitor.top;
    if width <= 0 || height <= 0 || available_width <= 0 || available_height <= 0 {
        return Err("Cannot fit an empty image or monitor".into());
    }
    let (fitted_width, fitted_height) = if i64::from(width) * i64::from(available_height)
        > i64::from(height) * i64::from(available_width)
    {
        (
            available_width,
            (i64::from(available_width) * i64::from(height) / i64::from(width)) as i32,
        )
    } else {
        (
            (i64::from(available_height) * i64::from(width) / i64::from(height)) as i32,
            available_height,
        )
    };
    if fitted_width == 0 || fitted_height == 0 {
        return Err("The fitted image would be empty".into());
    }
    let left = monitor.left + (available_width - fitted_width) / 2;
    let top = monitor.top + (available_height - fitted_height) / 2;
    Ok(RECT {
        left,
        top,
        right: left + fitted_width,
        bottom: top + fitted_height,
    })
}

unsafe fn client_bounds(hwnd: HWND) -> Result<RECT, String> {
    let mut rect: RECT = std::mem::zeroed();
    let mut origin = POINT { x: 0, y: 0 };
    if GetClientRect(hwnd, &mut rect) == 0 || ClientToScreen(hwnd, &mut origin) == 0 {
        return Err(windows_error("verify the resized client area"));
    }
    Ok(RECT {
        left: origin.x,
        top: origin.y,
        right: origin.x + rect.right,
        bottom: origin.y + rect.bottom,
    })
}

unsafe fn set_window_bounds(hwnd: HWND, outer: RECT) -> Result<(), String> {
    if SetWindowPos(
        hwnd,
        std::ptr::null_mut(),
        outer.left,
        outer.top,
        outer.right - outer.left,
        outer.bottom - outer.top,
        SWP_FRAMECHANGED | SWP_NOACTIVATE | SWP_NOZORDER | SWP_NOSENDCHANGING,
    ) == 0
    {
        return Err(windows_error("resize the target window"));
    }
    Ok(())
}

unsafe fn corrected_outer_bounds(
    hwnd: HWND,
    requested: RECT,
    actual: RECT,
) -> Result<RECT, String> {
    let mut frame: RECT = std::mem::zeroed();
    if GetWindowRect(hwnd, &mut frame) == 0 {
        return Err(windows_error("read the resized window frame"));
    }
    Ok(RECT {
        left: requested.left + (frame.left - actual.left),
        top: requested.top + (frame.top - actual.top),
        right: requested.right + (frame.right - actual.right),
        bottom: requested.bottom + (frame.bottom - actual.bottom),
    })
}

fn map_monitor_rect(rect: RECT, physical: RECT, logical: RECT) -> RECT {
    let scale_x =
        f64::from(logical.right - logical.left) / f64::from(physical.right - physical.left);
    let scale_y =
        f64::from(logical.bottom - logical.top) / f64::from(physical.bottom - physical.top);
    let x = |point| logical.left + (f64::from(point - physical.left) * scale_x).round() as i32;
    let y = |point| logical.top + (f64::from(point - physical.top) * scale_y).round() as i32;
    RECT {
        left: x(rect.left),
        top: y(rect.top),
        right: x(rect.right),
        bottom: y(rect.bottom),
    }
}

unsafe fn resize_client(hwnd: HWND, requested: RECT, outer: RECT) -> Result<(), String> {
    set_window_bounds(hwnd, outer)?;
    let actual = client_bounds(hwnd)?;
    if EqualRect(&requested, &actual) != 0 {
        return Ok(());
    }

    // Custom chrome, scrollbars and wrapped menus can have different insets from the style.
    set_window_bounds(hwnd, corrected_outer_bounds(hwnd, requested, actual)?)?;
    let mut actual = client_bounds(hwnd)?;
    if EqualRect(&requested, &actual) != 0 {
        return Ok(());
    }

    let context = GetWindowDpiAwarenessContext(hwnd);
    if matches!(
        GetAwarenessFromDpiAwarenessContext(context),
        DPI_AWARENESS_UNAWARE | DPI_AWARENESS_SYSTEM_AWARE
    ) {
        let outer = corrected_outer_bounds(hwnd, requested, actual)?;
        let monitor = MonitorFromRect(&requested, MONITOR_DEFAULTTONEAREST);
        let physical = monitor_rect(monitor)?;
        {
            // An unaware or system-aware window can acquire the neighboring monitor's scale
            // when only its frame crosses the seam. Map the entire frame using the client's
            // destination monitor and place it in the window's own DPI context.
            let _target_coordinates = PhysicalCoordinates::enter_context(context)?;
            let logical = monitor_rect(monitor)?;
            set_window_bounds(hwnd, map_monitor_rect(outer, physical, logical))?;
        }
        actual = client_bounds(hwnd)?;
        if EqualRect(&requested, &actual) != 0 {
            return Ok(());
        }
    }

    Err(format!("The target app refused the requested client bounds ({}x{}, got {}x{}). Use windowed mode and check whether the app supports resizing.",
        requested.right - requested.left, requested.bottom - requested.top,
        actual.right - actual.left, actual.bottom - actual.top))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rect(left: i32, top: i32, width: i32, height: i32) -> RECT {
        RECT {
            left,
            top,
            right: left + width,
            bottom: top + height,
        }
    }

    fn coordinates(rect: RECT) -> (i32, i32, i32, i32) {
        (rect.left, rect.top, rect.right, rect.bottom)
    }

    #[test]
    fn frame_edges_use_the_same_monitor_coordinate_space_as_the_client() {
        let primary = rect(0, 0, 1920, 1080);
        let frame = rect(-8, -31, 1936, 1119);
        assert_eq!(
            coordinates(map_monitor_rect(frame, primary, primary)),
            coordinates(frame)
        );

        let physical = rect(-2560, 0, 2560, 1600);
        let logical = rect(-2560, 0, 1707, 1067);
        let frame = rect(-2572, -48, 2584, 1660);
        assert_eq!(
            coordinates(map_monitor_rect(frame, physical, logical)),
            (-2568, -32, -845, 1075)
        );
    }

    #[test]
    fn fit_centers_the_client_without_changing_its_resolution() {
        for (monitor, source, expected) in [
            (rect(0, 0, 1920, 1080), (800, 600), rect(560, 240, 800, 600)),
            (rect(0, 0, 1920, 1080), (1920, 800), rect(0, 140, 1920, 800)),
            (rect(0, 0, 1080, 1920), (800, 600), rect(140, 660, 800, 600)),
            (rect(0, 0, 1920, 1080), (1920, 1080), rect(0, 0, 1920, 1080)),
            (
                rect(-1920, -200, 1920, 1080),
                (800, 600),
                rect(-1360, 40, 800, 600),
            ),
        ] {
            assert_eq!(
                coordinates(centered_client_bounds(monitor, source).unwrap()),
                coordinates(expected)
            );
        }
    }

    #[test]
    fn fit_keeps_the_client_size_for_odd_offsets_and_oversized_windows() {
        let fitted = centered_client_bounds(rect(7, 9, 1365, 767), (1280, 720)).unwrap();
        assert_eq!(coordinates(fitted), coordinates(rect(49, 32, 1280, 720)));
        let oversized = centered_client_bounds(rect(0, 0, 1920, 1080), (2560, 1440)).unwrap();
        assert_eq!(
            coordinates(oversized),
            coordinates(rect(-320, -180, 2560, 1440))
        );
    }

    #[test]
    fn fit_rejects_empty_bounds() {
        assert!(centered_client_bounds(rect(0, 0, 1920, 1080), (0, 600)).is_err());
        assert!(centered_client_bounds(rect(0, 0, 1920, 1080), (800, 0)).is_err());
        assert!(centered_client_bounds(rect(0, 0, 0, 1080), (800, 600)).is_err());
    }

    #[test]
    fn fitted_image_fills_the_monitor_without_changing_aspect_ratio() {
        for (monitor, source, expected) in [
            (rect(0, 0, 1920, 1080), (800, 600), rect(240, 0, 1440, 1080)),
            (rect(0, 0, 1920, 1080), (1280, 720), rect(0, 0, 1920, 1080)),
            (rect(0, 0, 1920, 1080), (1280, 800), rect(96, 0, 1728, 1080)),
            (rect(0, 0, 1920, 1080), (1920, 800), rect(0, 140, 1920, 800)),
            (
                rect(0, 0, 1280, 1024),
                (1920, 1080),
                rect(0, 152, 1280, 720),
            ),
            (
                rect(0, 0, 1080, 1920),
                (1920, 1080),
                rect(0, 656, 1080, 607),
            ),
            (
                rect(-1920, -200, 1920, 1080),
                (800, 600),
                rect(-1680, -200, 1440, 1080),
            ),
            (rect(7, 9, 1365, 767), (7680, 4320), rect(8, 9, 1363, 767)),
        ] {
            assert_eq!(
                coordinates(fitted_image_bounds(monitor, source).unwrap()),
                coordinates(expected)
            );
        }
        assert!(fitted_image_bounds(rect(0, 0, 1920, 1080), (0, 600)).is_err());
        assert!(fitted_image_bounds(rect(0, 0, 0, 1080), (800, 600)).is_err());
        assert!(fitted_image_bounds(rect(0, 0, 1, 1), (1, 10000)).is_err());
    }

    pub(super) struct TestWindow(pub(super) HWND);

    impl TestWindow {
        pub(super) fn new() -> Self {
            let class: Vec<u16> = "STATIC\0".encode_utf16().collect();
            let hwnd = unsafe {
                CreateWindowExW(
                    0,
                    class.as_ptr(),
                    std::ptr::null(),
                    WS_OVERLAPPEDWINDOW,
                    100,
                    100,
                    800,
                    600,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                )
            };
            assert!(
                !hwnd.is_null(),
                "Failed to create the hidden transform test window"
            );
            Self(hwnd)
        }

        fn capture_transform(&self) -> WindowTransformState {
            let mut saved = WindowTransformState::capture(self.0).unwrap();
            // Keep the fixture hidden when restoring its normal placement.
            saved.placement.showCmd = SW_HIDE as u32;
            saved
        }
    }

    impl Drop for TestWindow {
        fn drop(&mut self) {
            unsafe {
                DestroyWindow(self.0);
            }
        }
    }

    #[test]
    fn borderless_preserves_client_bounds_and_restores_the_original_frame() {
        let _dpi = PhysicalCoordinates::enter().unwrap();
        let window = TestWindow::new();
        let original = unsafe { client_bounds(window.0).unwrap() };
        let mut saved = window.capture_transform();
        let original_style = saved.style;

        assert!(saved.toggle(WindowTransform::Borderless).unwrap());
        assert!(saved.presentation.is_none());
        assert_eq!(
            coordinates(unsafe { client_bounds(window.0).unwrap() }),
            coordinates(original)
        );
        assert_eq!(
            unsafe { GetWindowLongW(window.0, GWL_STYLE) } & WS_CAPTION as i32,
            0
        );
        assert!(!saved.toggle(WindowTransform::Borderless).unwrap());
        assert_eq!(
            coordinates(unsafe { client_bounds(window.0).unwrap() }),
            coordinates(original)
        );
        assert_eq!(
            unsafe { GetWindowLongW(window.0, GWL_STYLE) },
            original_style
        );
    }

    #[test]
    fn borderless_covers_the_frame_when_the_app_puts_it_back() {
        unsafe extern "system" fn keep_frame(
            hwnd: HWND,
            message: u32,
            wparam: usize,
            lparam: isize,
        ) -> isize {
            if message == WM_WINDOWPOSCHANGED {
                let style = GetWindowLongW(hwnd, GWL_STYLE);
                if style & WS_CAPTION as i32 == 0 {
                    SetWindowLongW(hwnd, GWL_STYLE, style | WS_OVERLAPPEDWINDOW as i32);
                    SetWindowPos(
                        hwnd,
                        std::ptr::null_mut(),
                        0,
                        0,
                        0,
                        0,
                        SWP_FRAMECHANGED | SWP_NOACTIVATE | SWP_NOZORDER | SWP_NOMOVE | SWP_NOSIZE,
                    );
                }
            }
            DefWindowProcW(hwnd, message, wparam, lparam)
        }

        let _dpi = PhysicalCoordinates::enter().unwrap();
        let window = TestWindow::new();
        let original = unsafe { client_bounds(window.0).unwrap() };
        let mut saved = window.capture_transform();
        let previous_proc =
            unsafe { SetWindowLongPtrW(window.0, GWLP_WNDPROC, keep_frame as *const () as isize) };
        assert_ne!(previous_proc, 0);

        let result = saved.toggle(WindowTransform::Borderless);
        unsafe { SetWindowLongPtrW(window.0, GWLP_WNDPROC, previous_proc) };

        assert!(result.unwrap());
        assert!(saved.presentation.is_some());
        assert_eq!(
            coordinates(unsafe { client_bounds(window.0).unwrap() }),
            coordinates(original)
        );
        assert_eq!(unsafe { GetWindowLongW(window.0, GWL_STYLE) }, saved.style);
        assert_eq!(
            unsafe { GetWindowLongW(window.0, GWL_EXSTYLE) },
            saved.ex_style
        );

        assert!(!saved.toggle(WindowTransform::Borderless).unwrap());
        assert!(saved.presentation.is_none());
        assert!(!saved.needs_restore());
    }

    #[test]
    fn fit_and_borderless_preserve_resolution_in_both_orders_and_restore_position() {
        let _dpi = PhysicalCoordinates::enter().unwrap();
        for order in [
            [WindowTransform::Fit, WindowTransform::Borderless],
            [WindowTransform::Borderless, WindowTransform::Fit],
        ] {
            let window = TestWindow::new();
            let original = unsafe { client_bounds(window.0).unwrap() };
            let mut saved = window.capture_transform();
            let centered = centered_client_bounds(
                monitor_bounds(window.0).unwrap(),
                (
                    original.right - original.left,
                    original.bottom - original.top,
                ),
            )
            .unwrap();

            for transform in order {
                assert!(saved.toggle(transform).unwrap());
            }
            assert_eq!(
                coordinates(unsafe { client_bounds(window.0).unwrap() }),
                coordinates(centered)
            );
            assert!(!saved.toggle(WindowTransform::Fit).unwrap());
            assert_eq!(
                coordinates(unsafe { client_bounds(window.0).unwrap() }),
                coordinates(original)
            );
            assert!(!saved.toggle(WindowTransform::Borderless).unwrap());
            assert_eq!(
                coordinates(unsafe { client_bounds(window.0).unwrap() }),
                coordinates(original)
            );
            assert!(!saved.needs_restore());
        }
    }

    #[test]
    fn switching_from_stretch_to_fit_recovers_the_original_client_resolution() {
        let _dpi = PhysicalCoordinates::enter().unwrap();
        let window = TestWindow::new();
        let original = unsafe { client_bounds(window.0).unwrap() };
        let mut saved = window.capture_transform();
        let centered = centered_client_bounds(
            monitor_bounds(window.0).unwrap(),
            (
                original.right - original.left,
                original.bottom - original.top,
            ),
        )
        .unwrap();

        assert!(saved.toggle(WindowTransform::Stretch).unwrap());
        assert!(saved.toggle(WindowTransform::Fit).unwrap());
        assert_eq!(
            coordinates(unsafe { client_bounds(window.0).unwrap() }),
            coordinates(centered)
        );
        assert!(!saved.toggle(WindowTransform::Fit).unwrap());
        assert_eq!(
            coordinates(unsafe { client_bounds(window.0).unwrap() }),
            coordinates(original)
        );
    }

    #[test]
    fn stretch_fills_the_display_with_a_legacy_dpi_window() {
        use winapi::shared::windef::DPI_AWARENESS_CONTEXT_UNAWARE;

        let _dpi = PhysicalCoordinates::enter().unwrap();
        let window = {
            let _legacy =
                PhysicalCoordinates::enter_context(DPI_AWARENESS_CONTEXT_UNAWARE).unwrap();
            TestWindow::new()
        };
        let monitor = unsafe { MonitorFromWindow(window.0, MONITOR_DEFAULTTONEAREST) };
        let physical = unsafe { monitor_rect(monitor).unwrap() };
        let logical = {
            let _legacy =
                PhysicalCoordinates::enter_context(DPI_AWARENESS_CONTEXT_UNAWARE).unwrap();
            unsafe { monitor_rect(monitor).unwrap() }
        };
        // A DPI-scaled window may be unable to represent a display's exact pixel bounds.
        if coordinates(physical) != coordinates(logical) {
            return;
        }
        let original = unsafe { client_bounds(window.0).unwrap() };
        let mut saved = window.capture_transform();

        assert!(saved.toggle(WindowTransform::Stretch).unwrap());
        assert_eq!(
            coordinates(unsafe { client_bounds(window.0).unwrap() }),
            coordinates(physical)
        );
        assert!(!saved.toggle(WindowTransform::Stretch).unwrap());
        assert_eq!(
            coordinates(unsafe { client_bounds(window.0).unwrap() }),
            coordinates(original)
        );
    }

    #[test]
    fn sizing_modes_replace_each_other_and_toggle_back_to_original() {
        let original = Mode {
            borderless: false,
            sizing: Sizing::Original,
        };
        let fit = original.toggled(WindowTransform::Fit);
        assert_eq!(fit.sizing, Sizing::Fit);
        assert_eq!(fit.toggled(WindowTransform::Fit), original);
        let stretch = fit.toggled(WindowTransform::Stretch);
        assert_eq!(stretch.sizing, Sizing::Stretch);
        assert_eq!(stretch.toggled(WindowTransform::Stretch), original);
        assert_eq!(stretch.toggled(WindowTransform::Fit), fit);
    }

    #[test]
    fn borderless_stays_independent_of_sizing() {
        let original = Mode {
            borderless: false,
            sizing: Sizing::Original,
        };
        let borderless = original.toggled(WindowTransform::Borderless);
        let fit = borderless.toggled(WindowTransform::Fit);
        assert_eq!(fit.toggled(WindowTransform::Fit), borderless);
        assert_eq!(
            fit.toggled(WindowTransform::Borderless),
            original.toggled(WindowTransform::Fit)
        );
        assert_eq!(
            fit.toggled(WindowTransform::Stretch)
                .toggled(WindowTransform::Stretch),
            borderless
        );
    }
}
