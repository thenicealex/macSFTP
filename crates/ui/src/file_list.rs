use std::rc::Rc;
use std::time::UNIX_EPOCH;

use gpui_kit::base::{ObservedElement, TestSupportExt as _};
use gpui_kit::{
    App, Div, ElementId, FontWeight, IntoElement, ParentElement, Pixels, Role, SharedString,
    Stateful, Styled, Window, div, prelude::*, px,
};
use macsftp_core::{FileKind, FileSort, FileSortField, SortDirection, Timestamp};

use crate::components::text_tooltip;
use crate::icon::{ICON_SIZE, IconName, icon, icon_with_size};
use crate::theme::{ActiveTheme, TextRoleExt};

/// Fixed trailing column widths shared by the header and every row so
/// the table stays aligned. The name column takes the remaining space.
pub const SIZE_COLUMN_WIDTH: Pixels = px(80.0);
pub const MODIFIED_COLUMN_WIDTH: Pixels = px(130.0);
pub const MODIFIED_COLUMN_COMPACT_WIDTH: Pixels = px(88.0);
pub const NAME_COLUMN_MIN_WIDTH: Pixels = px(96.0);

/// Which trailing columns a pane can still show without crushing the name.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FileListColumns {
    pub show_size: bool,
    pub show_modified: bool,
    pub compact_modified: bool,
}

impl FileListColumns {
    pub const FULL: Self = Self {
        show_size: true,
        show_modified: true,
        compact_modified: false,
    };

    pub fn for_pane_width(width: Pixels) -> Self {
        if width < px(260.0) {
            Self {
                show_size: false,
                show_modified: false,
                compact_modified: false,
            }
        } else if width < px(320.0) {
            Self {
                show_size: true,
                show_modified: false,
                compact_modified: false,
            }
        } else if width < px(420.0) {
            Self {
                show_size: true,
                show_modified: true,
                compact_modified: true,
            }
        } else {
            Self::FULL
        }
    }

    pub fn modified_width(self) -> Pixels {
        if self.compact_modified {
            MODIFIED_COLUMN_COMPACT_WIDTH
        } else {
            MODIFIED_COLUMN_WIDTH
        }
    }
}

/// Presentational data for one file row. Derived from a
/// `LocalEntry`/`RemoteEntry` snapshot by the caller.
pub struct FileRowModel {
    pub name: SharedString,
    pub kind: FileKind,
    pub is_hidden: bool,
    pub selected: bool,
    pub size_label: SharedString,
    pub modified_label: SharedString,
}

/// Table header with the current sort state on the matching column.
/// Column labels are clickable; `on_field` receives the field that was clicked.
pub fn file_table_header(
    id_scope: impl Into<ElementId>,
    sort: &FileSort,
    columns: FileListColumns,
    cx: &App,
    on_field: impl Fn(FileSortField, &mut Window, &mut App) + 'static,
) -> impl IntoElement {
    let id_scope = std::sync::Arc::new(id_scope.into());
    let control_id = |name: &'static str| ElementId::NamedChild(id_scope.clone(), name.into());
    let theme = cx.theme();
    let sort_icon = match sort.direction {
        SortDirection::Ascending => IconName::ArrowUp,
        SortDirection::Descending => IconName::ArrowDown,
    };
    let active_field = sort.field;
    let column_label = |label: &'static str, field: FileSortField| {
        let active = active_field == field;
        div()
            .flex()
            .items_center()
            .gap_1()
            .when(active, |column| column.font_weight(FontWeight::SEMIBOLD))
            .text_color(if active {
                theme.colors.text
            } else {
                theme.colors.text_muted
            })
            .child(label)
            .when(active, |column| {
                column.child(icon_with_size(sort_icon, theme.colors.accent, px(10.0)))
            })
    };
    let a11y_label = |label: &str, field: FileSortField| -> SharedString {
        let direction = match sort.direction {
            SortDirection::Ascending => "ascending",
            SortDirection::Descending => "descending",
        };
        if active_field == field {
            format!("Sort by {label}, currently {direction}").into()
        } else {
            format!("Sort by {label}").into()
        }
    };
    let on_field = Rc::new(on_field);
    let hover_background = theme.colors.element_hover;

    let name_handler = on_field.clone();
    let size_handler = on_field.clone();
    let modified_handler = on_field;

    div()
        .flex()
        .items_center()
        .flex_none()
        .h(theme.sizes.table_header_height)
        .px(px(10.0))
        .gap_2()
        .bg(theme.colors.surface)
        .border_b_1()
        .border_color(theme.colors.border)
        .text_role(theme, theme.typography.label)
        .text_color(theme.colors.text_muted)
        .child(
            div()
                .id(control_id("sort-name"))
                .debug_selector({
                    let selector_scope = id_scope.clone();
                    move || format!("file-header-sort-name-{}", selector_scope)
                })
                .flex_1()
                .min_w(NAME_COLUMN_MIN_WIDTH)
                .pl(ICON_SIZE + px(10.0))
                .py(px(2.0))
                .rounded(theme.sizes.button_radius)
                .cursor_pointer()
                .hover(move |style| style.bg(hover_background).text_color(theme.colors.text))
                .on_click(move |_event, window, cx| {
                    name_handler(FileSortField::Name, window, cx);
                })
                .child(column_label("Name", FileSortField::Name))
                .role(Role::Button)
                .aria_label(a11y_label("Name", FileSortField::Name))
                .test_support(),
        )
        .when(columns.show_size, |header| {
            header.child(
                div()
                    .id(control_id("sort-size"))
                    .debug_selector({
                        let selector_scope = id_scope.clone();
                        move || format!("file-header-sort-size-{}", selector_scope)
                    })
                    .w(SIZE_COLUMN_WIDTH)
                    .flex_none()
                    .flex()
                    .justify_end()
                    .py(px(2.0))
                    .rounded(theme.sizes.button_radius)
                    .cursor_pointer()
                    .hover(move |style| style.bg(hover_background).text_color(theme.colors.text))
                    .on_click(move |_event, window, cx| {
                        size_handler(FileSortField::Size, window, cx);
                    })
                    .child(
                        column_label("Size", FileSortField::Size)
                            .debug_selector(|| "file-header-sort-size-label".into()),
                    )
                    .role(Role::Button)
                    .aria_label(a11y_label("Size", FileSortField::Size))
                    .test_support(),
            )
        })
        .when(columns.show_modified, |header| {
            header.child(
                div()
                    .id(control_id("sort-modified"))
                    .debug_selector({
                        let selector_scope = id_scope.clone();
                        move || format!("file-header-sort-modified-{}", selector_scope)
                    })
                    .w(columns.modified_width())
                    .flex_none()
                    .py(px(2.0))
                    .rounded(theme.sizes.button_radius)
                    .cursor_pointer()
                    .hover(move |style| style.bg(hover_background).text_color(theme.colors.text))
                    .on_click(move |_event, window, cx| {
                        modified_handler(FileSortField::ModifiedAt, window, cx);
                    })
                    .child(column_label(
                        if columns.compact_modified {
                            "Modified"
                        } else {
                            "Last Modified"
                        },
                        FileSortField::ModifiedAt,
                    ))
                    .role(Role::Button)
                    .aria_label(a11y_label("Last Modified", FileSortField::ModifiedAt))
                    .test_support(),
            )
        })
}

/// VoiceOver summary for one row: name, kind, then the columns that exist.
/// Blank columns (a folder has no size) and em-dash placeholders stay silent
/// instead of reading punctuation aloud.
pub fn file_row_accessibility_label(model: &FileRowModel) -> String {
    let mut label = model.name.to_string();
    label.push_str(match model.kind {
        FileKind::Directory => ", folder",
        FileKind::Symlink => ", symlink",
        FileKind::File => ", file",
        FileKind::Other | FileKind::Unknown => ", item",
    });
    if model.is_hidden {
        label.push_str(", hidden");
    }
    if let Some(size) = readable_column(&model.size_label) {
        label.push_str(", ");
        label.push_str(size);
    }
    if let Some(modified) = readable_column(&model.modified_label) {
        label.push_str(", modified ");
        label.push_str(modified);
    }
    label
}

/// Column text worth speaking: non-empty and not the em-dash placeholder.
fn readable_column(value: &SharedString) -> Option<&str> {
    let value = value.as_ref();
    if value.is_empty() || value == "—" {
        None
    } else {
        Some(value)
    }
}

/// One virtualized file row. The caller attaches click handlers.
pub fn file_row(
    id: impl Into<ElementId>,
    model: FileRowModel,
    columns: FileListColumns,
    cx: &App,
) -> ObservedElement<Stateful<Div>> {
    let theme = cx.theme();
    let (kind_icon, icon_color) = match model.kind {
        FileKind::Directory => (IconName::Folder, theme.colors.accent),
        FileKind::Symlink => (IconName::Symlink, theme.colors.info),
        FileKind::File | FileKind::Other | FileKind::Unknown => {
            (IconName::File, theme.colors.text_muted)
        }
    };
    let name_color = if model.is_hidden && !model.selected {
        theme.colors.text_muted
    } else {
        theme.colors.text
    };
    let hover_background = theme.colors.element_hover;
    let secondary_color = if model.selected {
        theme.colors.text
    } else {
        theme.colors.text_muted
    };
    let accessibility_label = file_row_accessibility_label(&model);

    div()
        .id(id.into())
        .flex()
        .items_center()
        .w_full()
        .h(theme.sizes.file_row_height)
        .px(px(8.0))
        .gap_2()
        .border_l_2()
        .border_color(if model.selected {
            theme.colors.accent
        } else {
            gpui_kit::hsla(0.0, 0.0, 0.0, 0.0)
        })
        .rounded(theme.sizes.button_radius)
        .text_role(theme, theme.typography.body)
        .tooltip(text_tooltip(model.name.clone()))
        .when(model.selected, |row| row.bg(theme.colors.element_selected))
        .when(!model.selected, |row| {
            row.hover(move |style| style.bg(hover_background))
        })
        .child(icon(kind_icon, icon_color))
        .child(
            div()
                .flex_1()
                .min_w(NAME_COLUMN_MIN_WIDTH)
                .truncate()
                .text_role(
                    theme,
                    if model.selected {
                        theme.typography.body_medium
                    } else {
                        theme.typography.body
                    },
                )
                .text_color(name_color)
                .child(model.name),
        )
        .when(columns.show_size, |row| {
            row.child(
                div()
                    .w(SIZE_COLUMN_WIDTH)
                    .flex_none()
                    .text_right()
                    .text_role(theme, theme.typography.mono)
                    .text_color(secondary_color)
                    .child(model.size_label),
            )
        })
        .when(columns.show_modified, |row| {
            row.child(
                div()
                    .w(columns.modified_width())
                    .flex_none()
                    .truncate()
                    .text_role(theme, theme.typography.mono)
                    .text_color(secondary_color)
                    .child(model.modified_label),
            )
        })
        .role(Role::ListItem)
        .aria_label(accessibility_label)
        .aria_selected(model.selected)
        .test_support()
}

/// Human-readable size, Finder-style decimal units. `None` renders as
/// an em dash (directories, unknown sizes).
pub fn format_size(size: Option<u64>) -> SharedString {
    let Some(size) = size else {
        return "—".into();
    };
    if size < 1000 {
        return format!("{size} B").into();
    }

    let units = ["KB", "MB", "GB", "TB", "PB"];
    let mut value = size as f64 / 1000.0;
    let mut unit_index = 0;
    while value >= 1000.0 && unit_index < units.len() - 1 {
        value /= 1000.0;
        unit_index += 1;
    }
    if value < 10.0 {
        format!("{value:.1} {}", units[unit_index]).into()
    } else {
        format!("{value:.0} {}", units[unit_index]).into()
    }
}

/// Size column text for a file-list row.
///
/// Directories render blank: their aggregate size is meaningless at browse
/// time, and a full column of dashes reads as visual noise. Only files with
/// an unknown size show the em dash.
pub fn format_size_label(kind: FileKind, size: Option<u64>) -> SharedString {
    match kind {
        FileKind::Directory => SharedString::default(),
        _ => format_size(size),
    }
}

/// UTC `YYYY-MM-DD` label for a compact modified column.
pub fn format_timestamp_date(timestamp: Option<Timestamp>) -> SharedString {
    let full = format_timestamp(timestamp);
    if full.as_ref() == "—" {
        full
    } else {
        full.as_ref()
            .get(..10)
            .unwrap_or(full.as_ref())
            .to_string()
            .into()
    }
}

/// UTC `YYYY-MM-DD HH:MM` label. `None` renders as an em dash.
pub fn format_timestamp(timestamp: Option<Timestamp>) -> SharedString {
    let Some(timestamp) = timestamp else {
        return "—".into();
    };
    let Ok(elapsed) = timestamp.0.duration_since(UNIX_EPOCH) else {
        return "—".into();
    };

    let total_seconds = elapsed.as_secs();
    let days = (total_seconds / 86_400) as i64;
    let seconds_of_day = total_seconds % 86_400;
    let (year, month, day) = civil_from_days(days);
    let hour = seconds_of_day / 3600;
    let minute = (seconds_of_day % 3600) / 60;

    format!("{year:04}-{month:02}-{day:02} {hour:02}:{minute:02}").into()
}

/// Days-since-epoch to civil date (Howard Hinnant's algorithm).
fn civil_from_days(days_since_epoch: i64) -> (i64, u32, u32) {
    let shifted = days_since_epoch + 719_468;
    let era = if shifted >= 0 {
        shifted
    } else {
        shifted - 146_096
    } / 146_097;
    let day_of_era = (shifted - era * 146_097) as u64;
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let year = year_of_era as i64 + era * 400;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_index = (5 * day_of_year + 2) / 153;
    let day = (day_of_year - (153 * month_index + 2) / 5 + 1) as u32;
    let month = if month_index < 10 {
        month_index + 3
    } else {
        month_index - 9
    } as u32;
    let year = if month <= 2 { year + 1 } else { year };
    (year, month, day)
}

#[cfg(test)]
mod tests {
    use macsftp_core::Timestamp;

    use super::{
        FileListColumns, FileRowModel, file_row_accessibility_label, file_table_header,
        format_size, format_size_label, format_timestamp, format_timestamp_date,
    };
    use gpui_kit::{IntoElement as _, ParentElement as _};
    use macsftp_core::FileKind;

    struct HeaderHarness {
        sort: macsftp_core::FileSort,
    }

    struct DualHeaderHarness;

    impl gpui_kit::Render for DualHeaderHarness {
        fn render(
            &mut self,
            _window: &mut gpui_kit::Window,
            cx: &mut gpui_kit::Context<Self>,
        ) -> impl gpui_kit::IntoElement {
            gpui_kit::div().children([
                file_table_header(
                    "left",
                    &macsftp_core::FileSort::default(),
                    FileListColumns::FULL,
                    cx,
                    |_, _, _| {},
                )
                .into_any_element(),
                file_table_header(
                    "right",
                    &macsftp_core::FileSort::default(),
                    FileListColumns::FULL,
                    cx,
                    |_, _, _| {},
                )
                .into_any_element(),
            ])
        }
    }

    impl gpui_kit::Render for HeaderHarness {
        fn render(
            &mut self,
            _window: &mut gpui_kit::Window,
            cx: &mut gpui_kit::Context<Self>,
        ) -> impl gpui_kit::IntoElement {
            file_table_header(
                "header-harness",
                &self.sort,
                FileListColumns::FULL,
                cx,
                |_, _, _| {},
            )
        }
    }

    #[gpui_kit::test]
    fn two_headers_have_distinct_sort_control_ids(cx: &mut gpui_kit::TestAppContext) {
        cx.update(|cx| crate::theme::Theme::one_light().install(cx));
        let (_view, cx) = cx.add_window_view(|_window, _cx| DualHeaderHarness);
        cx.simulate_resize(gpui_kit::size(gpui_kit::px(800.0), gpui_kit::px(100.0)));
        cx.run_until_parked();

        let left = cx.debug_bounds("file-header-sort-size-left");
        let right = cx.debug_bounds("file-header-sort-size-right");
        assert!(left.is_some(), "left sort control must remain addressable");
        assert!(
            right.is_some(),
            "right sort control must remain addressable"
        );
        assert_ne!(left, right, "pane sort controls must have distinct bounds");
    }

    #[gpui_kit::test]
    fn size_header_label_is_flush_right_with_its_column(cx: &mut gpui_kit::TestAppContext) {
        cx.update(|cx| crate::theme::Theme::one_light().install(cx));
        let (_view, cx) = cx.add_window_view(|_, _| HeaderHarness {
            sort: macsftp_core::FileSort::default(),
        });
        cx.simulate_resize(gpui_kit::size(gpui_kit::px(480.0), gpui_kit::px(80.0)));
        cx.run_until_parked();
        let column = cx
            .debug_bounds("file-header-sort-size-header-harness")
            .expect("size column must render");
        let label = cx
            .debug_bounds("file-header-sort-size-label")
            .expect("size label must render");
        assert_eq!(
            label.right(),
            column.right(),
            "the Size header must align with its right-aligned values"
        );
    }

    #[test]
    fn size_labels_use_decimal_units() {
        assert_eq!(format_size(None).as_ref(), "—");

        // Directories render blank; the em dash is reserved for unknown file sizes.
        assert_eq!(format_size_label(FileKind::Directory, None).as_ref(), "");
        assert_eq!(
            format_size_label(FileKind::Directory, Some(4096)).as_ref(),
            ""
        );
        assert_eq!(format_size_label(FileKind::File, None).as_ref(), "—");
        assert_eq!(
            format_size_label(FileKind::File, Some(999)).as_ref(),
            "999 B"
        );
        assert_eq!(format_size_label(FileKind::Symlink, None).as_ref(), "—");
        assert_eq!(format_size(Some(0)).as_ref(), "0 B");
        assert_eq!(format_size(Some(999)).as_ref(), "999 B");
        assert_eq!(format_size(Some(1_500)).as_ref(), "1.5 KB");
        assert_eq!(format_size(Some(45_000_000)).as_ref(), "45 MB");
        assert_eq!(format_size(Some(2_300_000_000)).as_ref(), "2.3 GB");
    }

    #[test]
    fn timestamp_labels_render_utc_civil_dates() {
        assert_eq!(format_timestamp(None).as_ref(), "—");
        assert_eq!(
            format_timestamp(Some(Timestamp::from_secs_since_epoch(0))).as_ref(),
            "1970-01-01 00:00"
        );
        // 2026-07-01 12:30:00 UTC
        assert_eq!(
            format_timestamp(Some(Timestamp::from_secs_since_epoch(1_782_909_000))).as_ref(),
            "2026-07-01 12:30"
        );
        assert_eq!(
            format_timestamp_date(Some(Timestamp::from_secs_since_epoch(1_782_909_000))).as_ref(),
            "2026-07-01"
        );
    }

    #[test]
    fn narrow_panes_drop_date_then_columns_before_the_name() {
        assert_eq!(
            FileListColumns::for_pane_width(gpui_kit::px(480.0)),
            FileListColumns::FULL
        );
        assert!(FileListColumns::for_pane_width(gpui_kit::px(360.0)).compact_modified);
        assert!(!FileListColumns::for_pane_width(gpui_kit::px(300.0)).show_modified);
        assert!(!FileListColumns::for_pane_width(gpui_kit::px(240.0)).show_size);
    }

    fn row(
        name: &str,
        kind: FileKind,
        is_hidden: bool,
        size: &str,
        modified: &str,
    ) -> FileRowModel {
        FileRowModel {
            name: name.into(),
            kind,
            is_hidden,
            selected: false,
            size_label: size.into(),
            modified_label: modified.into(),
        }
    }

    #[test]
    fn row_labels_speak_name_kind_and_present_columns() {
        let file = row(
            "report.pdf",
            FileKind::File,
            false,
            "1.2 KB",
            "2026-10-16 14:30",
        );
        assert_eq!(
            file_row_accessibility_label(&file),
            "report.pdf, file, 1.2 KB, modified 2026-10-16 14:30"
        );

        // A folder has no size column; the blank cell must not read as a pause.
        let folder = row("src", FileKind::Directory, false, "", "2026-10-16 14:30");
        assert_eq!(
            file_row_accessibility_label(&folder),
            "src, folder, modified 2026-10-16 14:30"
        );
    }

    #[test]
    fn row_labels_mark_hidden_entries_and_drop_em_dash_columns() {
        let hidden = row(".env", FileKind::File, true, "512 B", "—");
        assert_eq!(
            file_row_accessibility_label(&hidden),
            ".env, file, hidden, 512 B"
        );

        let symlink = row("latest", FileKind::Symlink, false, "—", "—");
        assert_eq!(file_row_accessibility_label(&symlink), "latest, symlink");
    }
}
