//! Narrow native presenter for macOS context menus and application picking.
//! GPUI actions and editing state remain outside the AppKit tracking loop.

use std::path::PathBuf;

#[cfg(target_os = "macos")]
#[allow(unsafe_code)]
mod macos;

#[cfg(target_os = "macos")]
pub use macos::{pick_application, show, show_rich};

/// Rich native context menu supporting nested submenus and macOS application icons.
#[derive(Default)]
pub struct RichMenu {
    pub items: Vec<RichMenuItem>,
}

impl RichMenu {
    pub fn new() -> Self {
        Self { items: Vec::new() }
    }

    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    pub fn push(&mut self, item: RichMenuItem) {
        self.items.push(item);
    }

    pub fn action(mut self, label: impl Into<String>, action: Box<dyn gpui_kit::Action>) -> Self {
        self.items.push(RichMenuItem::Action {
            label: label.into(),
            disabled: false,
            icon_app_path: None,
            action,
        });
        self
    }

    pub fn action_with_options(
        mut self,
        label: impl Into<String>,
        disabled: bool,
        icon_app_path: Option<PathBuf>,
        action: Box<dyn gpui_kit::Action>,
    ) -> Self {
        self.items.push(RichMenuItem::Action {
            label: label.into(),
            disabled,
            icon_app_path,
            action,
        });
        self
    }

    pub fn submenu(
        mut self,
        label: impl Into<String>,
        disabled: bool,
        items: Vec<RichMenuItem>,
    ) -> Self {
        self.items.push(RichMenuItem::Submenu {
            label: label.into(),
            disabled,
            items,
        });
        self
    }

    pub fn separator(mut self) -> Self {
        self.items.push(RichMenuItem::Separator);
        self
    }
}

pub enum RichMenuItem {
    Action {
        label: String,
        disabled: bool,
        icon_app_path: Option<PathBuf>,
        action: Box<dyn gpui_kit::Action>,
    },
    Submenu {
        label: String,
        disabled: bool,
        items: Vec<RichMenuItem>,
    },
    Separator,
}

#[cfg(not(target_os = "macos"))]
pub fn show(
    _menu: gpui_kit::base::input::NativeMenu,
    _position: gpui_kit::Point<gpui_kit::Pixels>,
    _window: &mut gpui_kit::Window,
    _cx: &mut gpui_kit::App,
) -> std::io::Result<()> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "native input menus require macOS",
    ))
}

#[cfg(not(target_os = "macos"))]
pub fn show_rich(
    _menu: RichMenu,
    _position: gpui_kit::Point<gpui_kit::Pixels>,
    _window: &mut gpui_kit::Window,
    _cx: &mut gpui_kit::App,
) -> std::io::Result<()> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "native rich menus require macOS",
    ))
}

#[cfg(not(target_os = "macos"))]
pub fn pick_application(
    window: &mut gpui_kit::Window,
    cx: &mut gpui_kit::App,
    on_selected: impl FnOnce(Option<PathBuf>, &mut gpui_kit::Window, &mut gpui_kit::App) + 'static,
) -> std::io::Result<()> {
    let window_handle = gpui_kit::Window::window_handle(window);
    cx.spawn(async move |cx| {
        if let Err(error) = cx.update(move |app| {
            window_handle.update(app, |_, window, app| {
                on_selected(None, window, app);
            })
        }) {
            tracing::debug!(%error, "application picker owner closed before stub callback");
        }
    })
    .detach();
    Ok(())
}

#[cfg(any(target_os = "macos", test))]
pub(crate) struct PreparedRichMenu {
    pub(crate) items: Vec<PreparedRichMenuItem>,
    actions: Vec<Box<dyn gpui_kit::Action>>,
}

#[cfg(any(target_os = "macos", test))]
pub(crate) enum PreparedRichMenuItem {
    Action {
        label: String,
        disabled: bool,
        icon_app_path: Option<PathBuf>,
        tag: Option<isize>,
    },
    Submenu {
        label: String,
        disabled: bool,
        items: Vec<PreparedRichMenuItem>,
    },
    Separator,
}

#[cfg(any(target_os = "macos", test))]
impl PreparedRichMenu {
    pub(crate) fn from_rich_menu(menu: &RichMenu) -> Self {
        let mut actions = Vec::new();
        let items = prepare_rich_items(&menu.items, false, &mut actions);
        Self { items, actions }
    }

    pub(crate) fn selected_action(&self, tag: isize) -> Option<Box<dyn gpui_kit::Action>> {
        let index = usize::try_from(tag).ok()?;
        self.actions.get(index).map(|action| action.boxed_clone())
    }
}

#[cfg(any(target_os = "macos", test))]
fn prepare_rich_items(
    items: &[RichMenuItem],
    parent_disabled: bool,
    actions: &mut Vec<Box<dyn gpui_kit::Action>>,
) -> Vec<PreparedRichMenuItem> {
    let mut prepared = Vec::with_capacity(items.len());
    for item in items {
        match item {
            RichMenuItem::Separator => prepared.push(PreparedRichMenuItem::Separator),
            RichMenuItem::Action {
                label,
                disabled,
                icon_app_path,
                action,
            } => {
                let effective_disabled = parent_disabled || *disabled;
                let tag = if effective_disabled {
                    None
                } else {
                    match isize::try_from(actions.len()) {
                        Ok(next_tag) => {
                            actions.push(action.boxed_clone());
                            Some(next_tag)
                        }
                        Err(_) => None,
                    }
                };
                prepared.push(PreparedRichMenuItem::Action {
                    label: label.clone(),
                    disabled: effective_disabled || tag.is_none(),
                    icon_app_path: icon_app_path.clone(),
                    tag,
                });
            }
            RichMenuItem::Submenu {
                label,
                disabled,
                items: children,
            } => {
                let effective_disabled = parent_disabled || *disabled || children.is_empty();
                let prepared_children = if effective_disabled {
                    Vec::new()
                } else {
                    prepare_rich_items(children, false, actions)
                };
                prepared.push(PreparedRichMenuItem::Submenu {
                    label: label.clone(),
                    disabled: effective_disabled,
                    items: prepared_children,
                });
            }
        }
    }
    prepared
}

#[cfg(any(target_os = "macos", test))]
struct OneshotState<T> {
    value: Option<T>,
    waker: Option<std::task::Waker>,
    closed: bool,
}

#[cfg(any(target_os = "macos", test))]
pub(crate) struct OneshotSender<T> {
    state: std::sync::Arc<std::sync::Mutex<OneshotState<T>>>,
}

#[cfg(any(target_os = "macos", test))]
pub(crate) struct OneshotReceiver<T> {
    state: std::sync::Arc<std::sync::Mutex<OneshotState<T>>>,
}

#[cfg(any(target_os = "macos", test))]
pub(crate) fn oneshot<T>() -> (OneshotSender<T>, OneshotReceiver<T>) {
    let state = std::sync::Arc::new(std::sync::Mutex::new(OneshotState {
        value: None,
        waker: None,
        closed: false,
    }));
    (
        OneshotSender {
            state: std::sync::Arc::clone(&state),
        },
        OneshotReceiver { state },
    )
}

#[cfg(any(target_os = "macos", test))]
impl<T> OneshotSender<T> {
    pub(crate) fn send(self, value: T) {
        let waker = match self.state.lock() {
            Ok(mut guard) => {
                guard.value = Some(value);
                guard.closed = true;
                guard.waker.take()
            }
            Err(_) => None,
        };
        if let Some(waker) = waker {
            waker.wake();
        }
    }
}

#[cfg(any(target_os = "macos", test))]
impl<T> Drop for OneshotSender<T> {
    fn drop(&mut self) {
        let waker = match self.state.lock() {
            Ok(mut guard) => {
                if guard.closed {
                    None
                } else {
                    guard.closed = true;
                    guard.waker.take()
                }
            }
            Err(_) => None,
        };
        if let Some(waker) = waker {
            waker.wake();
        }
    }
}

#[cfg(any(target_os = "macos", test))]
impl<T> std::future::Future for OneshotReceiver<T> {
    type Output = Option<T>;

    fn poll(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Self::Output> {
        let Ok(mut guard) = self.state.lock() else {
            return std::task::Poll::Ready(None);
        };
        if let Some(value) = guard.value.take() {
            return std::task::Poll::Ready(Some(value));
        }
        if guard.closed {
            return std::task::Poll::Ready(None);
        }
        guard.waker = Some(cx.waker().clone());
        std::task::Poll::Pending
    }
}

#[cfg(any(target_os = "macos", test))]
fn selected_action(
    menu: &gpui_kit::base::input::NativeMenu,
    tag: isize,
) -> Option<Box<dyn gpui_kit::Action>> {
    let index = usize::try_from(tag).ok()?;
    match menu.items.get(index)? {
        gpui_kit::base::input::NativeMenuItem::Action {
            action,
            disabled: false,
            ..
        } => Some(action.boxed_clone()),
        _ => None,
    }
}

// Kept outside AppKit so window/focus lifetime guards can be exercised with
// real GPUI window updates while a deterministic tracker replaces only the OS loop.
#[cfg(any(target_os = "macos", test))]
fn schedule_menu(
    window_handle: gpui_kit::AnyWindowHandle,
    owner_focus: Option<gpui_kit::FocusHandle>,
    cx: &gpui_kit::App,
    track: impl FnOnce() -> Option<Box<dyn gpui_kit::Action>> + 'static,
) {
    cx.spawn(async move |cx| {
        // Check the window still exists before entering AppKit; keep GPUI
        // entirely unborrowed while AppKit pumps its synchronous tracking loop.
        match cx.update(|app| {
            window_handle.update(app, |_, window, app| window.focused(app) == owner_focus)
        }) {
            Ok(true) => {}
            Ok(false) => return,
            Err(error) => {
                tracing::debug!(%error, "native menu owner closed before presentation");
                return;
            }
        }
        let action = track();
        match cx.update(move |app| {
            window_handle.update(app, |_, window, app| {
                if window.focused(app) == owner_focus
                    && let Some(action) = action
                {
                    window.dispatch_action(action, app);
                }
                // Repaint/re-register mouse handlers even after Escape or dismissal.
                window.refresh();
            })
        }) {
            Ok(()) => {}
            Err(error) => tracing::debug!(%error, "native menu owner closed during tracking"),
        }
    })
    .detach();
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui_kit::base::input::{Copy, Cut, NativeMenu, SelectAll};

    gpui_kit::actions!(menu_lifecycle, [Activate]);

    struct LifecycleView {
        first: gpui_kit::FocusHandle,
        second: gpui_kit::FocusHandle,
        activations: std::rc::Rc<std::cell::Cell<usize>>,
    }

    impl gpui_kit::Render for LifecycleView {
        fn render(
            &mut self,
            _: &mut gpui_kit::Window,
            cx: &mut gpui_kit::Context<Self>,
        ) -> impl gpui_kit::IntoElement {
            use gpui_kit::{InteractiveElement as _, ParentElement as _, Styled as _};
            gpui_kit::div()
                .track_focus(&self.first)
                .size_full()
                .on_action(cx.listener(|view, _: &Activate, _, _| {
                    view.activations.set(view.activations.get() + 1)
                }))
                .child(
                    gpui_kit::div()
                        .track_focus(&self.second)
                        .size(gpui_kit::px(20.0)),
                )
        }
    }

    fn lifecycle_window(
        cx: &mut gpui_kit::TestAppContext,
    ) -> (
        gpui_kit::WindowHandle<LifecycleView>,
        std::rc::Rc<std::cell::Cell<usize>>,
    ) {
        let activations = std::rc::Rc::new(std::cell::Cell::new(0));
        let handle = cx.add_window({
            let activations = activations.clone();
            move |window, cx| {
                let first = cx.focus_handle();
                first.focus(window, cx);
                LifecycleView {
                    first,
                    second: cx.focus_handle(),
                    activations,
                }
            }
        });
        (handle, activations)
    }

    #[gpui_kit::test]
    fn closed_window_before_presentation_never_enters_tracker(cx: &mut gpui_kit::TestAppContext) {
        let (handle, activations) = lifecycle_window(cx);
        let tracked = std::rc::Rc::new(std::cell::Cell::new(false));
        let captured = tracked.clone();
        let handle: gpui_kit::AnyWindowHandle = handle.into();
        handle
            .update(cx, |_, window, app| {
                schedule_menu(handle, window.focused(app), app, move || {
                    captured.set(true);
                    Some(Box::new(Activate))
                });
                window.remove_window();
            })
            .expect("the owner must exist when scheduling the menu");
        cx.run_until_parked();
        assert!(!tracked.get());
        assert_eq!(activations.get(), 0);
    }

    #[gpui_kit::test]
    fn window_closed_during_tracking_drops_selected_action(cx: &mut gpui_kit::TestAppContext) {
        let (handle, activations) = lifecycle_window(cx);
        let handle: gpui_kit::AnyWindowHandle = handle.into();
        let async_app = cx.to_async();
        handle.update(cx, |_, window, app| {
            schedule_menu(handle, window.focused(app), app, move || {
                async_app.update(|app| handle.update(app, |_, window, _| window.remove_window()))
                    .expect("the simulated tracking loop must close its live owner without a GPUI borrow");
                Some(Box::new(Activate))
            });
        }).expect("the owner must exist when scheduling the menu");
        cx.run_until_parked();
        assert_eq!(activations.get(), 0);
        assert!(
            handle.update(cx, |_, _, _| ()).is_err(),
            "the tracking loop must actually close the window"
        );
    }

    #[gpui_kit::test]
    fn changed_focus_during_tracking_drops_selected_action(cx: &mut gpui_kit::TestAppContext) {
        let (handle, activations) = lifecycle_window(cx);
        let second = handle
            .read_with(cx, |view, _| view.second.clone())
            .expect("live view must expose its second focus");
        let handle: gpui_kit::AnyWindowHandle = handle.into();
        let async_app = cx.to_async();
        handle
            .update(cx, |_, window, app| {
                schedule_menu(handle, window.focused(app), app, move || {
                    async_app
                        .update(|app| {
                            handle.update(app, |_, window, app| second.focus(window, app))
                        })
                        .expect(
                            "the simulated tracking loop must change focus without a GPUI borrow",
                        );
                    Some(Box::new(Activate))
                });
            })
            .expect("the owner must exist when scheduling the menu");
        cx.run_until_parked();
        assert_eq!(activations.get(), 0);
    }

    #[gpui_kit::test]
    fn repeated_cancellation_keeps_the_next_menu_dispatchable(cx: &mut gpui_kit::TestAppContext) {
        let (handle, activations) = lifecycle_window(cx);
        let handle: gpui_kit::AnyWindowHandle = handle.into();
        let tracked = std::rc::Rc::new(std::cell::Cell::new(0));
        for _ in 0..10 {
            let captured = tracked.clone();
            handle
                .update(cx, |_, window, app| {
                    schedule_menu(handle, window.focused(app), app, move || {
                        captured.set(captured.get() + 1);
                        None
                    })
                })
                .expect("cancelled menus must leave their owner available");
            cx.run_until_parked();
        }
        assert_eq!(tracked.get(), 10);
        assert_eq!(activations.get(), 0);
        handle
            .update(cx, |_, window, app| {
                schedule_menu(handle, window.focused(app), app, || {
                    Some(Box::new(Activate))
                })
            })
            .expect("the owner must accept another menu after cancellation");
        cx.run_until_parked();
        assert_eq!(
            activations.get(),
            1,
            "the next selected action must dispatch once"
        );
    }

    #[cfg(target_os = "macos")]
    #[gpui_kit::test]
    fn menu_requires_native_main_thread_window_and_empty_is_inert(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        struct Content;
        impl gpui_kit::Render for Content {
            fn render(
                &mut self,
                _: &mut gpui_kit::Window,
                _: &mut gpui_kit::Context<Self>,
            ) -> impl gpui_kit::IntoElement {
                gpui_kit::div()
            }
        }
        let (_, cx) = cx.add_window_view(|_, _| Content);
        cx.update(|window, cx| {
            let position = gpui_kit::point(gpui_kit::px(0.0), gpui_kit::px(0.0));
            assert!(show(NativeMenu::new(), position, window, cx).is_ok());
            assert!(
                show(
                    NativeMenu::new().menu("Copy", Box::new(Copy)),
                    position,
                    window,
                    cx
                )
                .is_err(),
                "a headless window must not enter AppKit or dispatch actions"
            );
        });
    }

    #[test]
    fn selection_uses_model_indices_and_rejects_disabled_or_stale_tags() {
        let menu = NativeMenu::new()
            .menu_with_disabled("Cut", true, Box::new(Cut))
            .separator()
            .menu("Copy", Box::new(Copy))
            .menu("Select All", Box::new(SelectAll));
        for tag in [-1, 0, 1, 4, isize::MAX] {
            assert!(selected_action(&menu, tag).is_none());
        }
        assert!(
            selected_action(&menu, 2)
                .expect("enabled Copy must resolve")
                .as_any()
                .is::<Copy>()
        );
        assert!(
            selected_action(&menu, 3)
                .expect("enabled Select All must resolve")
                .as_any()
                .is::<SelectAll>()
        );
    }

    #[test]
    fn rich_menu_flattens_nested_submenu_tags_depth_first_and_skips_disabled_items() {
        let menu = RichMenu::new()
            .action_with_options("Disabled Root", true, None, Box::new(Cut))
            .action("Copy Root", Box::new(Copy))
            .separator()
            .submenu(
                "Open With",
                false,
                vec![
                    RichMenuItem::Action {
                        label: "TextEdit".to_string(),
                        disabled: false,
                        icon_app_path: Some(PathBuf::from("/System/Applications/TextEdit.app")),
                        action: Box::new(Activate),
                    },
                    RichMenuItem::Separator,
                    RichMenuItem::Submenu {
                        label: "More".to_string(),
                        disabled: false,
                        items: vec![
                            RichMenuItem::Action {
                                label: "Nested Disabled".to_string(),
                                disabled: true,
                                icon_app_path: None,
                                action: Box::new(Cut),
                            },
                            RichMenuItem::Action {
                                label: "Nested Select All".to_string(),
                                disabled: false,
                                icon_app_path: None,
                                action: Box::new(SelectAll),
                            },
                        ],
                    },
                ],
            )
            .submenu(
                "Disabled Submenu",
                true,
                vec![RichMenuItem::Action {
                    label: "Unreachable".to_string(),
                    disabled: false,
                    icon_app_path: None,
                    action: Box::new(Cut),
                }],
            )
            .submenu("Empty Submenu", false, Vec::new());

        let prepared = PreparedRichMenu::from_rich_menu(&menu);

        // Only enabled leaf actions outside disabled submenus get tags:
        // 0 => Copy Root, 1 => TextEdit, 2 => Nested Select All
        assert!(prepared.selected_action(-1).is_none());
        assert!(prepared.selected_action(3).is_none());
        assert!(
            prepared
                .selected_action(0)
                .expect("tag 0 must resolve to Copy Root")
                .as_any()
                .is::<Copy>()
        );
        assert!(
            prepared
                .selected_action(1)
                .expect("tag 1 must resolve to TextEdit Activate")
                .as_any()
                .is::<Activate>()
        );
        assert!(
            prepared
                .selected_action(2)
                .expect("tag 2 must resolve to Nested Select All")
                .as_any()
                .is::<SelectAll>()
        );

        // Disabled and empty submenus must be marked disabled with no children.
        match &prepared.items[4] {
            PreparedRichMenuItem::Submenu {
                disabled, items, ..
            } => {
                assert!(*disabled);
                assert!(items.is_empty());
            }
            _ => panic!("expected Disabled Submenu at index 4"),
        }
        match &prepared.items[5] {
            PreparedRichMenuItem::Submenu {
                disabled, items, ..
            } => {
                assert!(*disabled);
                assert!(items.is_empty());
            }
            _ => panic!("expected Empty Submenu at index 5"),
        }
    }

    #[cfg(target_os = "macos")]
    #[gpui_kit::test]
    fn rich_menu_and_picker_require_native_window_and_empty_rich_menu_is_inert(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        struct Content;
        impl gpui_kit::Render for Content {
            fn render(
                &mut self,
                _: &mut gpui_kit::Window,
                _: &mut gpui_kit::Context<Self>,
            ) -> impl gpui_kit::IntoElement {
                gpui_kit::div()
            }
        }
        let (_, cx) = cx.add_window_view(|_, _| Content);
        cx.update(|window, cx| {
            let position = gpui_kit::point(gpui_kit::px(0.0), gpui_kit::px(0.0));
            assert!(show_rich(RichMenu::new(), position, window, cx).is_ok());
            assert!(
                show_rich(
                    RichMenu::new().action("Copy", Box::new(Copy)),
                    position,
                    window,
                    cx
                )
                .is_err(),
                "a headless window must not enter AppKit for rich menus"
            );
            assert!(
                pick_application(window, cx, |_, _, _| {}).is_err(),
                "a headless window must not open NSOpenPanel"
            );
        });
    }
}
