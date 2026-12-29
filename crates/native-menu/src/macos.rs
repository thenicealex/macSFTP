// AppKit target/tracking pattern adapted from gpui-component 0.7.1
// src/native_menu/macos.rs (Apache-2.0; see ../LICENSE-APACHE).
// This adapter retains NSView and guards window/focus lifetime.

use std::{
    cell::{Cell, RefCell},
    collections::HashMap,
    io,
    path::{Path, PathBuf},
    sync::Mutex,
};

use block2::RcBlock;
use gpui_kit::base::input::{NativeMenu, NativeMenuItem};
use gpui_kit::{App, Pixels, Point, Window};
use objc2::{
    AnyThread, DefinedClass, MainThreadMarker, define_class, msg_send,
    rc::Retained,
    runtime::{AnyObject, NSObject},
    sel,
};
use objc2_app_kit::{
    NSImage, NSMenu, NSMenuItem, NSModalResponse, NSModalResponseOK, NSOpenPanel, NSView,
    NSWorkspace,
};
use objc2_foundation::{NSArray, NSPoint, NSSize, NSString, NSURL};
use objc2_uniform_type_identifiers::{UTType, UTTypeApplication};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};

use super::{PreparedRichMenu, PreparedRichMenuItem, RichMenu};

const MENU_ICON_SIZE_PT: f64 = 16.0;
const APP_ICON_CACHE_MAX_ENTRIES: usize = 256;

thread_local! {
    static APP_ICON_CACHE: RefCell<HashMap<PathBuf, Retained<NSImage>>> =
        RefCell::new(HashMap::new());
}

fn cached_app_icon(workspace: &NSWorkspace, app_path: &Path) -> Retained<NSImage> {
    APP_ICON_CACHE.with(|cache| {
        if let Some(icon) = cache.borrow().get(app_path) {
            return icon.clone();
        }
        let path_ns = NSString::from_str(&app_path.to_string_lossy());
        let icon = workspace.iconForFile(&path_ns);
        icon.setSize(NSSize::new(MENU_ICON_SIZE_PT, MENU_ICON_SIZE_PT));
        let mut map = cache.borrow_mut();
        if map.len() >= APP_ICON_CACHE_MAX_ENTRIES {
            map.clear();
        }
        map.insert(app_path.to_path_buf(), icon.clone());
        icon
    })
}

struct MenuTargetIvars {
    selected: Cell<isize>,
}

// SAFETY: this NSObject subclass is created and invoked only on the main thread.
// The selector has the AppKit action signature and records only the item's tag.
define_class!(
    #[unsafe(super(NSObject))]
    #[name = "MacSFTPNativeInputMenuTarget"]
    #[ivars = MenuTargetIvars]
    struct MenuTarget;
    impl MenuTarget {
        #[unsafe(method(menuItemClicked:))]
        fn menu_item_clicked(&self, sender: &NSMenuItem) {
            self.ivars().selected.set(sender.tag());
        }
    }
);

impl MenuTarget {
    fn new() -> Retained<Self> {
        let allocated = Self::alloc().set_ivars(MenuTargetIvars {
            selected: Cell::new(-1),
        });
        // SAFETY: allocated is our initialized NSObject subclass; init returns
        // ownership of that same class with the ivars established above.
        unsafe { msg_send![super(allocated), init] }
    }
}

fn retain_appkit_view(window: &Window) -> io::Result<(MainThreadMarker, Retained<NSView>)> {
    let marker = MainThreadMarker::new()
        .ok_or_else(|| io::Error::other("native menu must run on the main thread"))?;
    let handle = HasWindowHandle::window_handle(window)
        .map_err(|error| io::Error::other(error.to_string()))?;
    let RawWindowHandle::AppKit(handle) = handle.as_raw() else {
        return Err(io::Error::other("native menu requires an AppKit window"));
    };
    // SAFETY: GPUI's borrowed AppKit handle guarantees a live NSView. Retain it
    // before releasing the Window borrow so closing a window cannot leave the
    // scheduled task with a dangling pointer. Both uses stay on GPUI's
    // foreground/main-thread executor.
    let view = unsafe { Retained::<NSView>::retain(handle.ns_view.as_ptr().cast()) }
        .ok_or_else(|| io::Error::other("could not retain native menu view"))?;
    Ok((marker, view))
}

pub fn show(
    menu: NativeMenu,
    position: Point<Pixels>,
    window: &mut Window,
    cx: &mut App,
) -> io::Result<()> {
    if menu.items.is_empty() {
        return Ok(());
    }
    let (marker, view) = retain_appkit_view(window)?;
    let window_handle = Window::window_handle(window);
    let owner_focus = window.focused(cx);
    super::schedule_menu(window_handle, owner_focus, cx, move || {
        run_menu(&menu, &view, position, marker)
    });
    Ok(())
}

pub fn show_rich(
    menu: RichMenu,
    position: Point<Pixels>,
    window: &mut Window,
    cx: &mut App,
) -> io::Result<()> {
    if menu.items.is_empty() {
        return Ok(());
    }
    let (marker, view) = retain_appkit_view(window)?;
    let prepared = PreparedRichMenu::from_rich_menu(&menu);
    let window_handle = Window::window_handle(window);
    let owner_focus = window.focused(cx);
    super::schedule_menu(window_handle, owner_focus, cx, move || {
        run_rich_menu(&prepared, &view, position, marker)
    });
    Ok(())
}

pub fn pick_application(
    window: &mut Window,
    cx: &mut App,
    on_selected: impl FnOnce(Option<PathBuf>, &mut Window, &mut App) + 'static,
) -> io::Result<()> {
    let (marker, view) = retain_appkit_view(window)?;
    let window_handle = Window::window_handle(window);
    cx.spawn(async move |cx| {
        match cx.update(|app| window_handle.update(app, |_, _, _| ())) {
            Ok(()) => {}
            Err(error) => {
                tracing::debug!(%error, "application picker owner closed before presentation");
                return;
            }
        }

        let panel = NSOpenPanel::openPanel(marker);
        panel.setCanChooseFiles(true);
        panel.setCanChooseDirectories(false);
        panel.setAllowsMultipleSelection(false);
        panel.setTreatsFilePackagesAsDirectories(false);

        // SAFETY: UTTypeApplication is an Apple-exported immutable UTType constant
        // from UniformTypeIdentifiers.framework.
        let app_type: &UTType = unsafe { UTTypeApplication };
        let allowed_types = NSArray::from_slice(&[app_type]);
        panel.setAllowedContentTypes(&allowed_types);

        let applications_dir =
            NSURL::fileURLWithPath_isDirectory(&NSString::from_str("/Applications"), true);
        panel.setDirectoryURL(Some(&applications_dir));

        let (sender, receiver) = super::oneshot::<Option<PathBuf>>();
        let sender_slot = Mutex::new(Some(sender));
        let panel_for_block = panel.clone();
        let completion = RcBlock::new(move |response: NSModalResponse| {
            let selected = if response == NSModalResponseOK {
                panel_for_block
                    .URL()
                    .and_then(|url| url.path())
                    .map(|path| PathBuf::from(path.to_string()))
                    .filter(|path| !path.as_os_str().is_empty())
            } else {
                None
            };
            if let Ok(mut guard) = sender_slot.lock()
                && let Some(tx) = guard.take()
            {
                tx.send(selected);
            }
        });

        if let Some(ns_window) = view.window() {
            panel.beginSheetModalForWindow_completionHandler(&ns_window, &completion);
        } else {
            panel.beginWithCompletionHandler(&completion);
        }

        let selected = receiver.await.flatten();
        match cx.update(move |app| {
            window_handle.update(app, |_, window, app| {
                on_selected(selected, window, app);
                window.refresh();
            })
        }) {
            Ok(()) => {}
            Err(error) => {
                tracing::debug!(%error, "application picker owner closed during selection");
            }
        }
    })
    .detach();
    Ok(())
}

fn popup_point(view: &NSView, position: Point<Pixels>) -> NSPoint {
    let y = if view.isFlipped() {
        f32::from(position.y) as f64
    } else {
        view.bounds().size.height - f32::from(position.y) as f64
    };
    NSPoint::new(f32::from(position.x) as f64, y)
}

fn run_menu(
    menu: &NativeMenu,
    view: &NSView,
    position: Point<Pixels>,
    marker: MainThreadMarker,
) -> Option<Box<dyn gpui_kit::Action>> {
    let target = MenuTarget::new();
    let native = NSMenu::new(marker);
    native.setAutoenablesItems(false);
    for (index, item) in menu.items.iter().enumerate() {
        match item {
            NativeMenuItem::Separator => native.addItem(&NSMenuItem::separatorItem(marker)),
            NativeMenuItem::Action {
                label, disabled, ..
            } => {
                let tag = isize::try_from(index).ok()?;
                let native_item = NSMenuItem::new(marker);
                native_item.setTitle(&NSString::from_str(label));
                native_item.setEnabled(!*disabled);
                native_item.setTag(tag);
                if !disabled {
                    // SAFETY: target remains retained for the whole tracking
                    // call, and implements the exact one-argument action selector.
                    unsafe {
                        native_item.setTarget(Some(&target as &AnyObject));
                        native_item.setAction(Some(sel!(menuItemClicked:)));
                    }
                }
                native.addItem(&native_item);
            }
        }
    }
    native.popUpMenuPositioningItem_atLocation_inView(
        None,
        popup_point(view, position),
        Some(view),
    );
    super::selected_action(menu, target.ivars().selected.get())
}

fn populate_rich_menu(
    native: &NSMenu,
    items: &[PreparedRichMenuItem],
    target: &MenuTarget,
    workspace: &NSWorkspace,
    marker: MainThreadMarker,
) {
    for item in items {
        match item {
            PreparedRichMenuItem::Separator => native.addItem(&NSMenuItem::separatorItem(marker)),
            PreparedRichMenuItem::Action {
                label,
                disabled,
                icon_app_path,
                tag,
            } => {
                let native_item = NSMenuItem::new(marker);
                native_item.setTitle(&NSString::from_str(label));
                let enabled = !*disabled && tag.is_some();
                native_item.setEnabled(enabled);
                native_item.setTag(tag.unwrap_or(-1));
                if let Some(app_path) = icon_app_path {
                    let icon = cached_app_icon(workspace, app_path);
                    native_item.setImage(Some(&icon));
                }
                if enabled {
                    // SAFETY: target remains retained for the whole tracking
                    // call, and implements the exact one-argument action selector.
                    unsafe {
                        native_item.setTarget(Some(target as &AnyObject));
                        native_item.setAction(Some(sel!(menuItemClicked:)));
                    }
                }
                native.addItem(&native_item);
            }
            PreparedRichMenuItem::Submenu {
                label,
                disabled,
                items: children,
            } => {
                let native_item = NSMenuItem::new(marker);
                native_item.setTitle(&NSString::from_str(label));
                if *disabled || children.is_empty() {
                    native_item.setEnabled(false);
                } else {
                    native_item.setEnabled(true);
                    let submenu = NSMenu::new(marker);
                    submenu.setAutoenablesItems(false);
                    populate_rich_menu(&submenu, children, target, workspace, marker);
                    native_item.setSubmenu(Some(&submenu));
                }
                native.addItem(&native_item);
            }
        }
    }
}

fn run_rich_menu(
    prepared: &PreparedRichMenu,
    view: &NSView,
    position: Point<Pixels>,
    marker: MainThreadMarker,
) -> Option<Box<dyn gpui_kit::Action>> {
    let target = MenuTarget::new();
    let workspace = NSWorkspace::sharedWorkspace();
    let native = NSMenu::new(marker);
    native.setAutoenablesItems(false);
    populate_rich_menu(&native, &prepared.items, &target, &workspace, marker);
    native.popUpMenuPositioningItem_atLocation_inView(
        None,
        popup_point(view, position),
        Some(view),
    );
    prepared.selected_action(target.ivars().selected.get())
}
