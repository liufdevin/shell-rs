//! GPUI captures the mouse until button-up on Windows. Resolve the folder
//! under that release, then use the ordinary download confirmation. No
//! remote data, temporary file or clipboard payload is offered to other apps.

use super::ExplorerPanel;
use crate::{app::ExplorerCommand, host::ConnectionState, i18n::t};
use gpui_kit::{
    AppContext as _, Bounds, Context, KeyDownEvent, MouseUpEvent, Pixels, Point, Window,
    component::{WindowExt as _, notification::Notification},
};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use windows::Win32::{
    Foundation::{HWND, POINT},
    Graphics::Gdi::ClientToScreen,
    UI::WindowsAndMessaging::{GA_ROOT, GetAncestor, GetClassNameW, WindowFromPoint},
};

impl ExplorerPanel {
    pub(super) fn cancel_file_drag(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if event.keystroke.key == "escape"
            && self.remote().read(cx).outgoing.upgrade().is_some()
            && cx.stop_active_drag(window)
        {
            window.prevent_default();
            cx.stop_propagation();
        }
    }

    pub(super) fn drop_outside(
        &mut self,
        event: &MouseUpEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !cx.has_active_drag() || !outside(event.position, window) {
            return;
        }
        let Some(paths) = self.remote().read(cx).outgoing.upgrade() else {
            return;
        };
        cx.stop_active_drag(window);
        let Some(hit) = hit_test(event.position, window) else {
            return;
        };
        // Do not keep the drag alive across the shell lookup. A subsequent
        // mouse-up (e.g. from selecting text) must never re-use its paths.
        let paths = std::rc::Rc::unwrap_or_clone(paths);
        let generation = self.generation();
        cx.spawn_in(window, async move |this, cx| {
            let target = cx.background_spawn(async move { hit.directory() }).await;
            let _ = this.update_in(cx, |panel, window, cx| {
                if panel.generation() != generation
                    || panel.connection_state() != ConnectionState::Connected
                {
                    return;
                }
                if let Some(target) = target {
                    panel.sender().send(
                        ExplorerCommand::DownloadPaths { paths, target },
                        window,
                        cx,
                    );
                } else {
                    window
                        .push_notification(Notification::info(t!("explorer.drop.unavailable")), cx);
                }
            });
        })
        .detach();
    }
}

fn outside(position: Point<Pixels>, window: &Window) -> bool {
    !Bounds::new(Point::default(), window.viewport_size()).contains(&position)
}

pub(super) fn over_folder(position: Point<Pixels>, window: &Window) -> bool {
    outside(position, window) && hit_test(position, window).is_some()
}

/// Use the event coordinates, including negative offsets on other displays.
/// During a drag only inspect window classes. Shell COM can block and runs
/// exclusively on a background thread after release.
fn hit_test(position: Point<Pixels>, window: &Window) -> Option<Hit> {
    let RawWindowHandle::Win32(handle) = HasWindowHandle::window_handle(window).ok()?.as_raw()
    else {
        return None;
    };
    let scale = window.scale_factor();
    let mut point = POINT {
        x: (f32::from(position.x) * scale).round() as i32,
        y: (f32::from(position.y) * scale).round() as i32,
    };
    let mut class = [0u16; 64];
    // SAFETY: the handle is borrowed from this live window. All output
    // buffers are local; these queries fail harmlessly if the target closes.
    unsafe {
        ClientToScreen(HWND(handle.hwnd.get() as _), &mut point)
            .ok()
            .ok()?;
        let hit = WindowFromPoint(point);
        let root = GetAncestor(hit, GA_ROOT);
        let len = GetClassNameW(root, &mut class) as usize;
        Hit::from_class(&String::from_utf16_lossy(&class[..len]), hit.0 as isize)
    }
}

#[derive(Debug, PartialEq)]
enum Hit {
    Desktop,
    /// A borrowed window identifier, never dereferenced or destroyed here.
    Explorer(isize),
}

impl Hit {
    fn from_class(class: &str, hit: isize) -> Option<Self> {
        match class {
            "Progman" | "WorkerW" => Some(Self::Desktop),
            "CabinetWClass" | "ExploreWClass" => Some(Self::Explorer(hit)),
            _ => None,
        }
    }

    fn directory(self) -> Option<String> {
        let folder = match self {
            Self::Desktop => dirs::desktop_dir()?,
            Self::Explorer(hit) => shell::folder(HWND(hit as _))?,
        };
        if !folder.is_absolute() {
            return None;
        }
        folder.into_os_string().into_string().ok()
    }
}

mod shell {
    use std::path::PathBuf;
    use windows::{
        Win32::{
            Foundation::{HWND, RPC_E_CHANGED_MODE},
            System::Com::{
                CLSCTX_LOCAL_SERVER, COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE,
                CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, IServiceProvider,
            },
            UI::{
                Shell::{
                    GPFIDL_DEFAULT, IFolderView, IPersistFolder2, IShellBrowser, IShellWindows,
                    SHGetPathFromIDListEx, SID_STopLevelBrowser, ShellWindows,
                },
                WindowsAndMessaging::{IsChild, IsWindowVisible},
            },
        },
        core::Interface as _,
    };

    pub(super) fn folder(hit: HWND) -> Option<PathBuf> {
        // SAFETY: all COM objects are created and released inside lookup on
        // this thread, before balancing a successful initialization.
        unsafe {
            let started = CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE);
            if started.is_err() && started != RPC_E_CHANGED_MODE {
                return None;
            }
            let result = lookup(hit);
            if started.is_ok() {
                CoUninitialize();
            }
            result
        }
    }

    fn lookup(hit: HWND) -> Option<PathBuf> {
        // SAFETY: the caller initialized COM. Windows owns the HWNDs. The
        // folder PIDL belongs to us and is freed even on conversion failure.
        unsafe {
            let windows: IShellWindows =
                CoCreateInstance(&ShellWindows, None, CLSCTX_LOCAL_SERVER).ok()?;
            (0..windows.Count().ok()?).find_map(|index| {
                let item = windows.Item(&index.into()).ok()?;
                let provider: IServiceProvider = item.cast().ok()?;
                let browser: IShellBrowser = provider.QueryService(&SID_STopLevelBrowser).ok()?;
                let view = browser.QueryActiveShellView().ok()?;
                let handle = view.GetWindow().ok()?;
                // Tabs share the same top-level HWND. Only accept the
                // visible folder view containing the actual release point.
                if !IsWindowVisible(handle).as_bool()
                    || (handle != hit && !IsChild(handle, hit).as_bool())
                {
                    return None;
                }
                let folder: IPersistFolder2 = view.cast::<IFolderView>().ok()?.GetFolder().ok()?;
                let pidl = folder.GetCurFolder().ok()?;
                if pidl.is_null() {
                    return None;
                }
                let mut path = vec![0u16; 32768];
                let found = SHGetPathFromIDListEx(pidl, &mut path, GPFIDL_DEFAULT);
                CoTaskMemFree(Some(pidl.cast()));
                found.ok().ok()?;
                let len = path.iter().position(|&c| c == 0)?;
                String::from_utf16(&path[..len]).ok().map(PathBuf::from)
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::Hit;

    #[test]
    fn only_desktop_and_explorer_are_candidates_for_downloads() {
        for class in ["WorkerW", "Progman"] {
            assert_eq!(Hit::from_class(class, 7), Some(Hit::Desktop));
        }
        for class in ["CabinetWClass", "ExploreWClass"] {
            assert_eq!(Hit::from_class(class, 7), Some(Hit::Explorer(7)));
        }
        for class in ["", "Shell_TrayWnd", "Notepad", "Chrome_WidgetWin_1"] {
            assert_eq!(Hit::from_class(class, 7), None);
        }
    }
}
