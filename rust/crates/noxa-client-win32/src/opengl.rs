//! Asks for an OpenGL pixel format the way `eframe` does. `eframe` panics when there is none,
//! and `winit` cannot open another window after a panic.

/// Whether the OpenGL driver has a pixel format for a window. Other problems count as yes:
/// `eframe` reports them as errors.
#[must_use]
pub fn opengl_has_pixel_format() -> bool {
    #[cfg(target_os = "windows")]
    {
        win32_impl::has_pixel_format(win32_impl::like_eframe())
    }
    #[cfg(not(target_os = "windows"))]
    {
        true
    }
}

#[cfg(target_os = "windows")]
#[allow(unsafe_code)]
mod win32_impl {
    use std::num::NonZeroIsize;
    use std::ptr;

    use glutin::config::ConfigTemplateBuilder;
    use glutin::display::{Display, DisplayApiPreference, GlDisplay};
    use raw_window_handle::{
        RawDisplayHandle, RawWindowHandle, Win32WindowHandle, WindowsDisplayHandle,
    };
    use windows_sys::Win32::Foundation::HWND;
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DestroyWindow, RegisterClassW, WNDCLASSW, WS_POPUP,
    };
    use windows_sys::w;

    /// A hidden window, only to ask the driver. Its class keeps it out of every window list.
    struct Probe(HWND);

    impl Probe {
        fn open() -> Option<(Self, RawWindowHandle)> {
            let class = w!("NoXaOpenGlProbe");
            // SAFETY: all pointers are static strings or outlive the calls. Registering the
            // class again fails harmlessly.
            let (instance, hwnd) = unsafe {
                let instance = GetModuleHandleW(ptr::null());
                RegisterClassW(&WNDCLASSW {
                    lpfnWndProc: Some(DefWindowProcW),
                    hInstance: instance,
                    lpszClassName: class,
                    ..Default::default()
                });
                let hwnd = CreateWindowExW(
                    0,
                    class,
                    ptr::null(),
                    WS_POPUP,
                    0,
                    0,
                    1,
                    1,
                    ptr::null_mut(),
                    ptr::null_mut(),
                    instance,
                    ptr::null(),
                );
                (instance, hwnd)
            };
            let mut handle = Win32WindowHandle::new(NonZeroIsize::new(hwnd as isize)?);
            // `glutin` panics without it.
            handle.hinstance = Some(NonZeroIsize::new(instance as isize)?);
            Some((Self(hwnd), RawWindowHandle::Win32(handle)))
        }
    }

    impl Drop for Probe {
        fn drop(&mut self) {
            // SAFETY: our own window, opened on this thread.
            unsafe { DestroyWindow(self.0) };
        }
    }

    /// What `eframe` asks for with the options of our window.
    pub(super) fn like_eframe() -> ConfigTemplateBuilder {
        ConfigTemplateBuilder::new()
            .with_depth_size(0)
            .with_stencil_size(0)
    }

    /// Only an empty list says no: `eframe` handles errors itself.
    fn can_draw<T, E>(found: Result<impl Iterator<Item = T>, E>) -> bool {
        found.map_or(true, |mut formats| formats.next().is_some())
    }

    pub(super) fn has_pixel_format(template: ConfigTemplateBuilder) -> bool {
        let Some((_probe, window)) = Probe::open() else {
            return true;
        };
        let display = RawDisplayHandle::Windows(WindowsDisplayHandle::new());
        let template = template.compatible_with_native_window(window).build();
        // SAFETY: the window lives until the end of this function, longer than the display
        // and its configurations.
        unsafe {
            let Ok(display) = Display::new(display, DisplayApiPreference::WglThenEgl(Some(window)))
            else {
                return true;
            };
            can_draw(display.find_configs(template))
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn only_an_empty_list_says_no() {
            assert!(can_draw(Ok::<_, ()>([1].into_iter())));
            assert!(!can_draw(Ok::<_, ()>([0; 0].into_iter())));
            assert!(can_draw(Err::<std::iter::Empty<i32>, _>("no driver")));
        }

        /// The answer depends on the driver of this computer; asking must never panic.
        #[test]
        fn the_real_driver_can_be_asked() {
            has_pixel_format(like_eframe());
        }
    }
}
