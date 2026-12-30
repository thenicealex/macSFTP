use gpui_kit::base::TestSupportExt as _;
use gpui_kit::base::motion::{Transition, transition};
use gpui_kit::{
    AppContext, Context, CursorStyle, DragMoveEvent, ElementId, FontWeight, Hsla, IntoElement,
    MouseButton, MouseDownEvent, ParentElement, Pixels, Role, SharedString, Styled, Window, div,
    prelude::*, px,
};
use macsftp_core::{EditPhase, PaneTarget, TransferId, TransferJob, TransferState};
use macsftp_ui::{
    ActiveTheme, IconName, TextRoleExt, connection_status, format_size, icon, icon_button,
    section_header_static, text_tooltip, transfer_row, transfer_title,
};

use crate::palette_commands::labeled_shortcut;
use crate::resources::{ActiveResources, ActiveTransfers};

/// How long the progress bar takes to ease toward a newly reported fraction.
/// Chunk updates arrive far faster than the eye can resolve, so the bar chases
/// the real value instead of stepping with it; the percentage label beside it
/// stays exact, so a stall is still visible immediately.
pub(crate) const PROGRESS_SMOOTHING: std::time::Duration = std::time::Duration::from_millis(200);

/// The fraction the bar paints for one job: the reported fraction, eased.
/// The id is keyed per job so concurrent transfers each chase their own value,
/// and the text beside the bar keeps printing the reported one.
pub(crate) fn painted_progress(
    job_id: TransferId,
    reported: f32,
    window: &mut Window,
    cx: &mut gpui_kit::App,
) -> f32 {
    transition(
        ElementId::from(("transfer-progress", job_id.0)),
        reported,
        Transition::new(PROGRESS_SMOOTHING),
        window,
        cx,
    )
}

impl crate::workspace::Workspace {
    /// `animated_height` is the open/close spring sampled by `Render::render`.
    /// Content decisions still read the stored height, so nothing changes
    /// while the drawer is in flight.
    pub(crate) fn render_transfer_drawer(
        &mut self,
        animated_height: Pixels,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        use crate::workspace::drawer_height::{
            RESIZE_HANDLE_HEIGHT, ResizeDragGhost, TransferDrawerResize,
        };

        // Reclamp after window shrink so stored height never exceeds max.
        self.reclamp_drawer_height(window.viewport_size().height);

        use crate::workspace::view_state::TransferSection;

        let theme = cx.theme().clone();
        let workspace_entity = cx.entity();

        struct DrawerSection {
            total: usize,
            rendered: Vec<TransferJob>,
        }

        let max_in_progress = self
            .transfer_drawer
            .visible_rows(TransferSection::InProgress, usize::MAX)
            .0;
        let max_waiting = self
            .transfer_drawer
            .visible_rows(TransferSection::Waiting, usize::MAX)
            .0;
        let max_completed = self
            .transfer_drawer
            .visible_rows(TransferSection::Completed, usize::MAX)
            .0;
        let max_failed = self
            .transfer_drawer
            .visible_rows(TransferSection::Failed, usize::MAX)
            .0;

        let mut in_progress = DrawerSection {
            total: 0,
            rendered: Vec::new(),
        };
        let mut waiting = DrawerSection {
            total: 0,
            rendered: Vec::new(),
        };
        let mut completed = DrawerSection {
            total: 0,
            rendered: Vec::new(),
        };
        let mut failed = DrawerSection {
            total: 0,
            rendered: Vec::new(),
        };
        let mut running = Vec::new();
        let mut paused_total = 0usize;
        let mut pausable_total = 0usize;
        let mut has_retryable_failed = false;

        let mut total_visible_jobs = 0usize;

        cx.transfers().for_each_visible_job(|job| {
            total_visible_jobs += 1;
            match &job.state {
                TransferState::Running {
                    bytes_done,
                    bytes_total,
                    ..
                } => {
                    running.push((job.id, *bytes_done, *bytes_total));
                    pausable_total += 1;
                    in_progress.total += 1;
                    if in_progress.rendered.len() < max_in_progress {
                        in_progress.rendered.push(job.clone());
                    }
                }
                TransferState::Planning => {
                    pausable_total += 1;
                    in_progress.total += 1;
                    if in_progress.rendered.len() < max_in_progress {
                        in_progress.rendered.push(job.clone());
                    }
                }
                TransferState::Paused { .. } => {
                    paused_total += 1;
                    in_progress.total += 1;
                    if in_progress.rendered.len() < max_in_progress {
                        in_progress.rendered.push(job.clone());
                    }
                }
                TransferState::Cancelling | TransferState::WaitingForConflictDecision { .. } => {
                    in_progress.total += 1;
                    if in_progress.rendered.len() < max_in_progress {
                        in_progress.rendered.push(job.clone());
                    }
                }
                TransferState::Queued => {
                    pausable_total += 1;
                    waiting.total += 1;
                    if waiting.rendered.len() < max_waiting {
                        waiting.rendered.push(job.clone());
                    }
                }
                TransferState::Completed | TransferState::Skipped => {
                    completed.total += 1;
                    if completed.rendered.len() < max_completed {
                        completed.rendered.push(job.clone());
                    }
                }
                TransferState::Failed { .. } => {
                    if job.is_retryable() {
                        has_retryable_failed = true;
                    }
                    failed.total += 1;
                    if failed.rendered.len() < max_failed {
                        failed.rendered.push(job.clone());
                    }
                }
            }
        });

        let now = std::time::Instant::now();
        let agg = cx.rates().aggregate(&running, now);

        let bandwidth_limits = cx.resources().config.config().transfer_bandwidth_limits;
        let limit_badge_label = format_bandwidth_limit_badge(bandwidth_limits);

        // Drawer chrome: counts plus aggregate speed/ETA for running jobs.
        let agg_label = {
            let mut s = if paused_total > 0 {
                format!(
                    "{} active · {} paused · {} queued · {} done · {} failed",
                    in_progress.total.saturating_sub(paused_total),
                    paused_total,
                    waiting.total,
                    completed.total,
                    failed.total
                )
            } else {
                format!(
                    "{} active · {} queued · {} done · {} failed",
                    in_progress.total, waiting.total, completed.total, failed.total
                )
            };
            if let Some(bps) = agg.speed_bps {
                s.push_str(&format!(
                    " · {}",
                    crate::rate_sampler::format_speed(Some(bps))
                ));
            }
            if let Some(eta) = agg.eta_secs {
                s.push_str(&format!(
                    " · ETA {}",
                    crate::rate_sampler::format_eta(Some(eta))
                ));
            }
            s
        };

        // The stored height is clamped to the minimum at every write, so the
        // container carries no min of its own: it must be free to reach zero,
        // or a closing drawer would unmount from 40px with a visible jump.
        let mut drawer = div()
            .id("transfer-drawer")
            .debug_selector(|| "transfer-drawer".into())
            .flex()
            .flex_col()
            .flex_none()
            .h(animated_height)
            .bg(theme.colors.surface)
            .border_t_1()
            .border_color(theme.colors.border);

        // Resize handle: drag to change height; double-click resets to default.
        // Never auto-closes the drawer when clamped to min height.
        let hover_background = theme.colors.element_hover;
        drawer = drawer.child(
            div()
                .id("transfer-drawer-resize-handle")
                .flex_none()
                .flex()
                .items_center()
                .justify_center()
                .w_full()
                .h(RESIZE_HANDLE_HEIGHT)
                .cursor_row_resize()
                .bg(theme.colors.surface)
                .hover(|style| style.bg(hover_background))
                .tooltip(text_tooltip("Drag to resize. Double-click to reset."))
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|workspace, event: &MouseDownEvent, window, cx| {
                        // Prefer mouse_down double-click so drag threshold
                        // does not steal the reset gesture.
                        if event.click_count >= 2 {
                            workspace.reset_drawer_height(window.viewport_size().height);
                            workspace.transfer_drawer.resize = None;
                            cx.notify();
                        }
                    }),
                )
                .on_drag(
                    TransferDrawerResize {
                        start_height: self.transfer_drawer.height,
                        start_y: px(0.0),
                    },
                    {
                        let workspace_entity = workspace_entity.clone();
                        move |_value, _cursor_offset, window, cx| {
                            let start_y = window.mouse_position().y;
                            workspace_entity.update(cx, |workspace, cx| {
                                workspace.transfer_drawer.resize = Some(TransferDrawerResize {
                                    start_height: workspace.transfer_drawer.height,
                                    start_y,
                                });
                                cx.notify();
                            });
                            cx.new(|_| ResizeDragGhost)
                        }
                    },
                )
                .on_drag_move(cx.listener(
                    |workspace, event: &DragMoveEvent<TransferDrawerResize>, window, cx| {
                        let Some(start) = workspace.transfer_drawer.resize.clone() else {
                            return;
                        };
                        let current_y = event.event.position.y;
                        let new_height = start.start_height + (start.start_y - current_y);
                        workspace.set_drawer_height(new_height, window.viewport_size().height);
                        cx.set_active_drag_cursor_style(CursorStyle::ResizeRow, window);
                        cx.notify();
                    },
                ))
                .child(
                    div()
                        .w(px(36.0))
                        .h(px(2.0))
                        .rounded_full()
                        .bg(theme.colors.text_disabled),
                ),
        );

        drawer = drawer.child(
            div()
                .flex()
                .flex_none()
                .items_center()
                .gap_2()
                .h(px(28.0))
                .px_2()
                .min_w_0()
                .text_role(&theme, theme.typography.label)
                .text_color(theme.colors.text_muted)
                .child(icon(IconName::Transfers, theme.colors.text))
                .child(
                    div()
                        .flex_none()
                        .text_role(&theme, theme.typography.heading)
                        .text_color(theme.colors.text)
                        .child("Transfers"),
                )
                .when(pausable_total > 0, |header| {
                    let workspace = workspace_entity.clone();
                    header.child(
                        icon_button(
                            "pause-all-transfers",
                            IconName::Pause,
                            "Pause All Transfers",
                        )
                        .on_click(move |_event, _window, cx| {
                            workspace.update(cx, |workspace, cx| {
                                workspace.pause_all_transfers(cx);
                            });
                        }),
                    )
                })
                .when(paused_total > 0, |header| {
                    let workspace = workspace_entity.clone();
                    header.child(
                        icon_button(
                            "resume-all-transfers",
                            IconName::Play,
                            "Resume All Transfers",
                        )
                        .icon_color(theme.colors.accent)
                        .on_click(move |_event, _window, cx| {
                            workspace.update(cx, |workspace, cx| {
                                workspace.resume_all_transfers(cx);
                            });
                        }),
                    )
                })
                .when(in_progress.total + waiting.total > 0, |header| {
                    let workspace = workspace_entity.clone();
                    header.child(
                        icon_button(
                            "cancel-all-transfers",
                            IconName::Close,
                            labeled_shortcut("Cancel All Transfers", "CancelAllTransfers"),
                        )
                        .icon_color(theme.colors.warning)
                        .on_click(move |_event, _window, cx| {
                            workspace.update(cx, |workspace, cx| {
                                workspace.cancel_all_transfers(cx);
                            });
                        }),
                    )
                })
                .when_some(limit_badge_label, |header, label| {
                    header.child(
                        div()
                            .id("transfer-bandwidth-badge")
                            .flex_none()
                            .px(px(6.0))
                            .py(px(2.0))
                            .rounded(px(4.0))
                            .bg(theme.colors.elevated_surface)
                            .text_role(&theme, theme.typography.label)
                            .text_color(theme.colors.accent)
                            .cursor_pointer()
                            .tooltip(text_tooltip(
                                "Transfer speed limit (click to configure in Settings)",
                            ))
                            .on_click(move |_event, window, cx| {
                                window.dispatch_action(
                                    Box::new(crate::app_actions::OpenSettings),
                                    cx,
                                );
                            })
                            .child(label),
                    )
                })
                .when(has_retryable_failed, |header| {
                    let workspace = workspace_entity.clone();
                    header.child(
                        icon_button("retry-failed-transfers", IconName::Refresh, "Retry Failed")
                            .icon_color(theme.colors.accent)
                            .on_click(move |_event, _window, cx| {
                                workspace.update(cx, |workspace, cx| {
                                    workspace.retry_failed_transfers(cx);
                                });
                            }),
                    )
                })
                .when(completed.total + failed.total > 0, |header| {
                    let workspace = workspace_entity.clone();
                    header.child(
                        icon_button("clear-transfer-records", IconName::Trash, "Clear History")
                            .on_click(move |_event, _window, cx| {
                                workspace.update(cx, |workspace, cx| {
                                    workspace.clear_transfer_records(cx);
                                });
                            }),
                    )
                })
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .text_right()
                        .child(agg_label),
                )
                .child(
                    div()
                        .debug_selector(|| "hide-transfer-drawer".into())
                        .child(
                            icon_button(
                                "hide-transfer-drawer",
                                IconName::ChevronDown,
                                labeled_shortcut("Hide Transfers", "ShowTransferDrawer"),
                            )
                            .on_click(cx.listener(
                                |workspace, _, _, cx| {
                                    workspace.transfer_drawer.open = false;
                                    workspace.transfer_drawer.resize = None;
                                    cx.notify();
                                },
                            )),
                        ),
                ),
        );

        let mut content = div().flex().flex_col();

        if total_visible_jobs == 0 {
            return drawer.child(
                div()
                    .debug_selector(|| "empty-transfer-queue".into())
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_h_0()
                    .overflow_hidden()
                    .items_center()
                    .justify_center()
                    .gap_1()
                    .child(
                        div()
                            .text_role(&theme, theme.typography.body_medium)
                            .text_color(theme.colors.text)
                            .child("No transfers yet"),
                    )
                    .when(self.transfer_drawer.height >= px(90.0), |empty| {
                        empty.child(
                            div()
                                .text_role(&theme, theme.typography.secondary)
                                .text_color(theme.colors.text_muted)
                                .child("Select files to upload or download."),
                        )
                    }),
            );
        }

        // One row per transfer, and a mass download or upload has one per file.
        // The drawer is not virtualized, so each row is laid out on every
        // frame: a section therefore renders a bounded page of rows and offers
        // the rest behind a control rather than building hundreds of rows that
        // are mostly scrolled out of sight.
        for section in TransferSection::ALL {
            let (label, section_data, collapsible, toggle_id) = match section {
                TransferSection::InProgress => {
                    ("In Progress", &mut in_progress, false, "toggle-in-progress")
                }
                TransferSection::Waiting => ("Waiting", &mut waiting, false, "toggle-waiting"),
                TransferSection::Completed => {
                    ("Complete", &mut completed, true, "toggle-completed")
                }
                TransferSection::Failed => ("Failed", &mut failed, true, "toggle-failed"),
            };
            if section_data.total == 0 {
                continue;
            }
            let expanded = self.transfer_drawer.is_expanded(section);
            if collapsible {
                content = content.child(
                    div()
                        .id(toggle_id)
                        .debug_selector(move || toggle_id.into())
                        .flex()
                        .flex_none()
                        .items_center()
                        .justify_between()
                        .gap(px(8.0))
                        .h(px(24.0))
                        .px(px(12.0))
                        .rounded(theme.sizes.button_radius)
                        .cursor_pointer()
                        .hover(|style| style.bg(theme.colors.element_hover))
                        .on_click(cx.listener(move |workspace, _event, _window, cx| {
                            let next = !workspace.transfer_drawer.is_expanded(section);
                            workspace.transfer_drawer.set_expanded(section, next);
                            cx.notify();
                        }))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(6.0))
                                .text_role(&theme, theme.typography.label)
                                .text_color(theme.colors.text_muted)
                                .child(icon(
                                    if expanded {
                                        IconName::ChevronDown
                                    } else {
                                        IconName::ChevronRight
                                    },
                                    theme.colors.text_muted,
                                ))
                                .child(label),
                        )
                        .child(
                            div()
                                .flex_none()
                                .text_role(&theme, theme.typography.mono)
                                .text_color(theme.colors.text_muted)
                                .child(section_data.total.to_string()),
                        ),
                );
                if !expanded {
                    continue;
                }
            } else {
                content = content.child(section_header_static(label, section_data.total, &theme));
            }

            let (visible, hidden) = self
                .transfer_drawer
                .visible_rows(section, section_data.total);
            let rendered = std::mem::take(&mut section_data.rendered);
            content = content.children(rendered.into_iter().take(visible).map(|job| {
                // An id per row lets a test see what the section actually
                // built, which is the point of the page size.
                {
                    let job_id = job.id;
                    let waiting =
                        matches!(job.state, TransferState::WaitingForConflictDecision { .. });
                    let request_id = match job.state {
                        TransferState::WaitingForConflictDecision { request_id, .. } => {
                            Some(request_id)
                        }
                        _ => None,
                    };
                    div()
                        .id(("transfer-row", job.id.0))
                        .debug_selector(move || format!("transfer-state-{}", job_id.0))
                        .test_support()
                        .when(waiting, |row| {
                            row.cursor_pointer().on_click(cx.listener(
                                move |workspace, _event, window, cx| {
                                    if let Some(request_id) = request_id {
                                        workspace.reopen_transfer_conflict(request_id, window, cx);
                                    }
                                },
                            ))
                        })
                        .child(self.render_transfer_job(&job, window, cx))
                }
            }));
            if hidden > 0 {
                content = content.child(
                    div()
                        .id(toggle_id)
                        .debug_selector(move || format!("{toggle_id}-more"))
                        .flex()
                        .flex_none()
                        .items_center()
                        .gap_1()
                        .h(px(24.0))
                        .px_2()
                        .text_role(&theme, theme.typography.label)
                        .text_color(theme.colors.accent)
                        .cursor_pointer()
                        .hover(|style| style.bg(theme.colors.element_hover))
                        .on_click(cx.listener(move |workspace, _event, _window, cx| {
                            workspace.transfer_drawer.set_showing_all(section, true);
                            cx.notify();
                        }))
                        .child(format!("Show {hidden} more")),
                );
            }
        }

        let body = macsftp_ui::scroll_area(
            "transfer-drawer-body",
            content,
            self.transfer_scroll(),
            self.transfer_scrollbar(),
            window,
            cx,
        );
        drawer.child(body)
    }
    pub(crate) fn render_transfer_job(
        &self,
        job: &TransferJob,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> macsftp_ui::TransferRow {
        let theme = cx.theme().clone();
        let job_id = job.id;
        let full_title = transfer_title(job);
        let source_path = match &job.source {
            macsftp_core::TransferEndpoint::Local(path) => path.as_str(),
            macsftp_core::TransferEndpoint::Remote(path) => path.as_str(),
        };
        let display_title = source_path
            .trim_end_matches('/')
            .rsplit('/')
            .next()
            .filter(|name| !name.is_empty())
            .unwrap_or(source_path)
            .to_string();

        let (state_label, state_color): (SharedString, Hsla) = match &job.state {
            TransferState::Queued => ("Waiting".into(), theme.colors.text_muted),
            TransferState::Planning => ("Preparing…".into(), theme.colors.info),
            TransferState::WaitingForConflictDecision { .. } => {
                ("Needs Your Choice".into(), theme.colors.warning)
            }
            TransferState::Running {
                bytes_done,
                bytes_total,
                ..
            } => {
                let label = match bytes_total {
                    Some(total) if *total > 0 => {
                        format!("{}%", bytes_done * 100 / total)
                    }
                    _ if job.direction == macsftp_core::TransferDirection::LocalCopy => {
                        "Copying…".to_string()
                    }
                    _ => "Transferring…".to_string(),
                };
                (label.into(), theme.colors.accent)
            }
            TransferState::Paused { .. } => ("Paused".into(), theme.colors.warning),
            TransferState::Cancelling => ("Cancelling…".into(), theme.colors.warning),
            TransferState::Completed => ("Complete".into(), theme.colors.success),
            TransferState::Skipped => (
                transfer_job_status_label(job, cx.transfers()).into(),
                theme.colors.text_muted,
            ),
            TransferState::Failed { .. } => ("Failed".into(), theme.colors.error),
        };

        let detail: SharedString = match &job.state {
            TransferState::Planning => cx
                .transfers()
                .plans
                .iter()
                .find(|plan| plan.root_job_id == job.id)
                .map(|plan| {
                    format!(
                        "{} items found · {}",
                        plan.planned_count,
                        format_size(plan.total_bytes)
                    )
                })
                .unwrap_or_else(|| "Preparing…".to_string())
                .into(),
            TransferState::Running {
                bytes_done,
                bytes_total,
                ..
            } => {
                let snap = cx.rates().snapshot(
                    job_id,
                    *bytes_done,
                    *bytes_total,
                    std::time::Instant::now(),
                );
                crate::rate_sampler::format_running_detail(*bytes_done, *bytes_total, &snap).into()
            }
            TransferState::Paused {
                bytes_done,
                bytes_total,
            } => {
                // Intentionally omit speed and ETA while paused so stale rates never display.
                match bytes_total {
                    Some(total) if *total > 0 => format!(
                        "{} / {}",
                        format_size(Some(*bytes_done)),
                        format_size(Some(*total))
                    )
                    .into(),
                    _ if *bytes_done > 0 => format_size(Some(*bytes_done)),
                    _ => "Paused".into(),
                }
            }
            TransferState::Completed if !job.warnings.is_empty() => job
                .warnings
                .last()
                .map(|warning| warning.message.clone().into())
                .unwrap_or_else(|| "Complete with a warning".into()),
            TransferState::Failed { error, .. } if !job.warnings.is_empty() => {
                let warning = job
                    .warnings
                    .last()
                    .map(|warning| warning.message.as_str())
                    .unwrap_or("Transfer warning");
                format!("{} · {warning}", error.message).into()
            }
            TransferState::Skipped if !job.warnings.is_empty() => job
                .warnings
                .last()
                .map(|warning| warning.message.clone().into())
                .unwrap_or_else(|| transfer_job_status_label(job, cx.transfers()).into()),
            TransferState::Failed { error, .. } => error.message.clone().into(),
            _ => "".into(),
        };

        let mut row = transfer_row(
            ("transfer", job_id.0),
            job.direction,
            display_title,
            state_label,
            state_color,
        )
        .title_tooltip(full_title)
        .detail(detail);

        row = match &job.state {
            TransferState::Running {
                bytes_done,
                bytes_total,
                ..
            } => {
                let fraction = bytes_total
                    .filter(|total| *total > 0)
                    .map(|total| *bytes_done as f32 / total as f32)
                    .unwrap_or(0.0);
                let shown = painted_progress(job_id, fraction, window, cx);
                row.progress(shown, theme.colors.accent)
            }
            TransferState::Paused {
                bytes_done,
                bytes_total,
            } => {
                let fraction = bytes_total
                    .filter(|total| *total > 0)
                    .map(|total| *bytes_done as f32 / total as f32)
                    .unwrap_or(0.0);
                row.progress(fraction, theme.colors.warning)
            }
            TransferState::Completed => row.progress(1.0, theme.colors.success),
            _ => row,
        };

        let is_plan_root = cx
            .transfers()
            .plans
            .iter()
            .any(|plan| plan.root_job_id == job_id);
        let workspace = cx.entity();
        if matches!(
            job.state,
            TransferState::Planning | TransferState::Queued | TransferState::Running { .. }
        ) {
            let workspace = workspace.clone();
            row = row.on_pause(move |_event, _window, cx| {
                workspace.update(cx, |workspace, cx| {
                    workspace.pause_transfer_job(job_id, cx);
                });
            });
        }
        if matches!(job.state, TransferState::Paused { .. }) {
            let workspace = workspace.clone();
            row = row.on_resume(move |_event, _window, cx| {
                workspace.update(cx, |workspace, cx| {
                    workspace.resume_transfer_job(job_id, cx);
                });
            });
        }
        if matches!(job.state, TransferState::Planning)
            || (!is_plan_root
                && matches!(
                    job.state,
                    TransferState::Queued
                        | TransferState::Running { .. }
                        | TransferState::Paused { .. }
                ))
        {
            let workspace = workspace.clone();
            row = row.on_cancel(move |_event, _window, cx| {
                workspace.update(cx, |workspace, cx| {
                    workspace.cancel_transfer(job_id, cx);
                });
            });
        }
        if job.is_retryable() {
            let workspace = workspace.clone();
            row = row.on_retry(move |_event, _window, cx| {
                workspace.update(cx, |workspace, cx| {
                    workspace.retry_transfer(job_id, cx);
                });
            });
        }
        // Reveal needs a local destination to point at. A completed upload's
        // destination lives on the server, where Finder cannot go, so the
        // control is absent instead of reporting that it cannot help; a failed
        // or cancelled row may have no file at all.
        let revealable = matches!(job.state, TransferState::Completed)
            && matches!(job.destination, macsftp_core::TransferEndpoint::Local(_));
        if revealable {
            row = row.on_reveal(move |_event, _window, cx| {
                workspace.update(cx, |workspace, cx| {
                    workspace.reveal_transfer_destination(job_id, cx);
                });
            });
        }

        row
    }

    /// Reveal a finished download's destination in Finder.
    ///
    /// Only local destinations are revealable, and the row only offers the
    /// control for those (see `render_transfer_job`); a remote path is reported
    /// rather than opened, so a caller that gets here with one is told why
    /// nothing happened.
    pub(crate) fn reveal_transfer_destination(
        &mut self,
        transfer_id: macsftp_core::TransferId,
        cx: &mut Context<Self>,
    ) {
        let Some(job) = cx.transfers().find_job(transfer_id) else {
            return;
        };
        match &job.destination {
            macsftp_core::TransferEndpoint::Local(path) => {
                crate::workspace::reveal_local_path(cx, std::path::Path::new(path.as_str()));
            }
            macsftp_core::TransferEndpoint::Remote(_) => {
                self.show_status(
                    crate::workspace::view_state::StatusLine::from("This file is on the server."),
                    cx,
                );
            }
        }
    }
    /// Count of selected paths on the focused pane's active tab.
    pub(crate) fn focused_selection_count(&self) -> usize {
        self.focused_tab()
            .map(|tab| tab.selection.selected_paths.len())
            .unwrap_or(0)
    }

    pub(crate) fn render_status_bar(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let theme = cx.theme().clone();

        let (status_color, status_text) = match self.focused_tab() {
            Some(tab) => match &tab.target {
                PaneTarget::Empty => (theme.colors.text_disabled, SharedString::from("New Tab")),
                PaneTarget::Local(_) => (theme.colors.text_muted, SharedString::from("Local")),
                PaneTarget::Remote(remote) => connection_status(&remote.connection, &theme),
            },
            None => (
                theme.colors.text_disabled,
                SharedString::from("Not Connected"),
            ),
        };

        let selected_count = self.focused_selection_count();

        let summary = cx.transfers().summary_counts();
        let active_count = summary.active;
        let failed_count = summary.failed;
        let selected_edit = self.selected_edit_session(cx);
        let sibling_editing = selected_edit.is_none() && self.selected_sibling_edit_session(cx);

        // One spoken summary for the whole bar: the dot is decorative, and the
        // trailing counts would otherwise read as separate fragments.
        let mut spoken = status_text.to_string();
        if selected_count > 0 {
            spoken.push_str(&format!(", {selected_count} selected"));
        }
        if sibling_editing {
            spoken.push_str(", Editing in another tab");
        }
        if let Some(line) = &self.status_message {
            spoken.push_str(&format!(", {}", line.message));
        }

        div()
            .flex()
            .flex_none()
            .items_center()
            .justify_between()
            .h(theme.sizes.status_bar_height)
            .px_3()
            .bg(theme.colors.surface)
            .border_t_1()
            .border_color(theme.colors.border)
            .text_role(&theme, theme.typography.label)
            .text_color(theme.colors.text_muted)
            .id("status-bar")
            .role(Role::Status)
            .aria_label(spoken)
            .test_support()
            .child(
                div()
                    .flex()
                    .flex_1()
                    .items_center()
                    .gap_2()
                    .min_w_0()
                    .child(
                        div()
                            .size(px(7.0))
                            .flex_none()
                            .rounded_full()
                            .bg(status_color),
                    )
                    .child(div().min_w_0().truncate().child(status_text))
                    .when(selected_count > 0, |row| {
                        row.child(
                            div()
                                .flex_none()
                                .w(px(1.0))
                                .h(px(10.0))
                                .bg(theme.colors.border),
                        )
                        .child(
                            div()
                                .flex_none()
                                .text_color(theme.colors.text_muted)
                                .child(format!("{selected_count} selected")),
                        )
                    })
                    .children(self.status_message.clone().map(|line| {
                        div()
                            .min_w_0()
                            .truncate()
                            .text_color(theme.colors.text)
                            .child(format!("· {}", line.message))
                    })),
            )
            .child(
                div()
                    .flex()
                    .flex_none()
                    .items_center()
                    .gap_1()
                    .when_some(selected_edit, |row, (session_id, phase)| {
                        row.child(match phase {
                            EditPhase::Editing => {
                                let is_modified = cx
                                    .resources()
                                    .edit_sessions
                                    .session(session_id)
                                    .is_some_and(|s| s.local_modified);
                                div()
                                    .id("upload-modified-file")
                                    .debug_selector(|| "upload-modified-file".into())
                                    .flex()
                                    .items_center()
                                    .h(px(18.0))
                                    .px_2()
                                    .rounded(theme.sizes.button_radius)
                                    .border_1()
                                    .border_color(if is_modified {
                                        theme.colors.accent
                                    } else {
                                        theme.colors.border
                                    })
                                    .bg(if is_modified {
                                        theme.colors.element_selected
                                    } else {
                                        theme.colors.surface
                                    })
                                    .text_role(&theme, theme.typography.control)
                                    .text_color(if is_modified {
                                        theme.colors.accent
                                    } else {
                                        theme.colors.text
                                    })
                                    .cursor_pointer()
                                    .hover(|style| style.bg(theme.colors.element_hover))
                                    .active(|style| style.bg(theme.colors.element_active))
                                    .on_click(cx.listener(|workspace, _event, _window, cx| {
                                        workspace.upload_selected_edit(cx);
                                    }))
                                    .child("Upload Changes")
                                    .into_any_element()
                            }
                            EditPhase::Downloading => div()
                                .text_color(theme.colors.text_muted)
                                .child("Downloading Copy…")
                                .into_any_element(),
                            EditPhase::CheckingRemote => div()
                                .text_color(theme.colors.text_muted)
                                .child("Checking Server File…")
                                .into_any_element(),
                            EditPhase::UploadingBack => div()
                                .text_color(theme.colors.text_muted)
                                .child("Uploading Changes…")
                                .into_any_element(),
                            EditPhase::RemoteConflict => div()
                                .text_color(theme.colors.error)
                                .child("Review Changes")
                                .into_any_element(),
                        })
                    })
                    .when(sibling_editing, |row| {
                        row.child(
                            div()
                                .id("editing-in-another-tab")
                                .debug_selector(|| "editing-in-another-tab".into())
                                .flex()
                                .flex_none()
                                .items_center()
                                .h(px(18.0))
                                .px_2()
                                .rounded(theme.sizes.button_radius)
                                .border_1()
                                .border_color(theme.colors.border)
                                .bg(theme.colors.surface)
                                .text_role(&theme, theme.typography.label)
                                .text_color(theme.colors.text_muted)
                                .tooltip(text_tooltip(
                                    "This file is open for editing in another tab. Switch to that tab to upload changes.",
                                ))
                                .child("Editing in another tab"),
                        )
                    })
                    .child(
                        div()
                            .id("status-transfers")
                            .debug_selector(|| "status-transfers".into())
                            .flex()
                            .flex_none()
                            .items_center()
                            .gap_1()
                            .px_2()
                            .py_0p5()
                            .rounded(theme.sizes.button_radius)
                            .cursor_pointer()
                            .when(self.transfer_drawer.open, |btn| {
                                btn.bg(theme.colors.element_selected)
                                    .text_color(theme.colors.accent)
                            })
                            .when(!self.transfer_drawer.open, |btn| {
                                btn.hover(|style| style.bg(theme.colors.element_hover))
                            })
                            .tooltip(text_tooltip(labeled_shortcut(
                                if self.transfer_drawer.open {
                                    "Hide Transfers"
                                } else {
                                    "Show Transfers"
                                },
                                "ShowTransferDrawer",
                            )))
                            .on_click(cx.listener(|workspace, _event, _window, cx| {
                                workspace.transfer_drawer.open = !workspace.transfer_drawer.open;
                                cx.notify();
                            }))
                            .child(icon(
                                IconName::Transfers,
                                if failed_count > 0 {
                                    theme.colors.error
                                } else if active_count > 0 || self.transfer_drawer.open {
                                    theme.colors.accent
                                } else {
                                    theme.colors.text_muted
                                },
                            ))
                            .child(
                                div()
                                    .font_weight(if self.transfer_drawer.open {
                                        FontWeight::MEDIUM
                                    } else {
                                        FontWeight::NORMAL
                                    })
                                    .child("Transfers"),
                            )
                            .when(!self.transfer_drawer.open, |btn| {
                                btn.when_some(
                                    collapsed_transfer_summary(
                                        cx.transfers().pending_conflicts.len(),
                                        failed_count,
                                        active_count,
                                        summary.paused,
                                        summary.queued,
                                    ),
                                    |btn, summary_label| {
                                        btn.child(
                                            div()
                                                .debug_selector(|| {
                                                    "status-transfers-summary".into()
                                                })
                                                .text_color(if failed_count > 0 {
                                                    theme.colors.error
                                                } else if !cx
                                                    .transfers()
                                                    .pending_conflicts
                                                    .is_empty()
                                                {
                                                    theme.colors.warning
                                                } else {
                                                    theme.colors.text_muted
                                                })
                                                .child(summary_label),
                                        )
                                    },
                                )
                            }),
                    ),
            )
    }
}

/// Status text for a transfer row. Cancelled plans mark unfinished jobs
/// `Skipped` in the store; the drawer still has to say Cancelled so a user
/// cancel is not confused with a conflict skip.
pub(crate) fn transfer_job_status_label(
    job: &TransferJob,
    transfers: &macsftp_core::TransferStore,
) -> &'static str {
    match &job.state {
        TransferState::Queued => "Waiting",
        TransferState::Planning => "Preparing…",
        TransferState::WaitingForConflictDecision { .. } => "Needs Your Choice",
        TransferState::Paused { .. } => "Paused",
        TransferState::Cancelling => "Cancelling…",
        TransferState::Completed => "Complete",
        TransferState::Skipped => {
            let cancelled = transfers
                .plan_id_for_job(job.id)
                .and_then(|plan_id| transfers.find_plan(plan_id))
                .is_some_and(|plan| {
                    matches!(plan.state, macsftp_core::TransferPlanState::Cancelled)
                });
            if cancelled { "Cancelled" } else { "Skipped" }
        }
        TransferState::Failed { .. } => "Failed",
        TransferState::Running { .. } => "Transferring…",
    }
}

/// Compact text for the collapsed drawer: waiting choices first, then
/// failures, then live work. Color is never the only signal.
pub(crate) fn collapsed_transfer_summary(
    waiting_count: usize,
    failed_count: usize,
    active_count: usize,
    paused_count: usize,
    queued_count: usize,
) -> Option<SharedString> {
    if waiting_count > 0 {
        return Some(if waiting_count == 1 {
            "Needs choice".into()
        } else {
            format!("{waiting_count} need choice").into()
        });
    }
    let active_without_waiting = active_count.saturating_sub(waiting_count);
    if failed_count > 0 && active_without_waiting > 0 {
        return Some(format!("{active_without_waiting} active · {failed_count} failed").into());
    }
    if failed_count > 0 {
        return Some(format!("{failed_count} failed").into());
    }
    if active_without_waiting > 0 {
        return Some(format!("{active_without_waiting} active").into());
    }
    if paused_count > 0 {
        return Some(format!("{paused_count} paused").into());
    }
    if queued_count > 0 {
        return Some(format!("{queued_count} queued").into());
    }
    None
}

fn format_kbps_short(kbps: u64) -> String {
    if kbps >= 1024 {
        let mb = kbps as f64 / 1024.0;
        if (mb - mb.round()).abs() < 0.05 {
            format!("{} MB/s", mb.round() as u64)
        } else {
            format!("{mb:.1} MB/s")
        }
    } else {
        format!("{kbps} KB/s")
    }
}

pub(crate) fn format_bandwidth_limit_badge(
    limits: macsftp_core::TransferBandwidthLimitConfig,
) -> Option<SharedString> {
    let up = limits.upload_kbps.filter(|&v| v > 0);
    let down = limits.download_kbps.filter(|&v| v > 0);
    match (up, down) {
        (None, None) => None,
        (Some(u), None) => Some(format!("↑ {}", format_kbps_short(u)).into()),
        (None, Some(d)) => Some(format!("↓ {}", format_kbps_short(d)).into()),
        (Some(u), Some(d)) => {
            Some(format!("↑ {} · ↓ {}", format_kbps_short(u), format_kbps_short(d)).into())
        }
    }
}

#[cfg(test)]
mod tests {
    use macsftp_core::{
        ConflictPolicy, ErrorCode, LocalPath, MetadataPolicy, RemotePath, Timestamp,
        TransferDirection, TransferEndpoint, TransferId, TransferJob, TransferPlan, TransferPlanId,
        TransferPlanState, TransferState, TransferStore, UserFacingError,
    };

    fn job(id: u64, state: TransferState) -> TransferJob {
        TransferJob {
            id: TransferId(id),
            direction: TransferDirection::Upload,
            source: TransferEndpoint::Local(LocalPath::new("/tmp/file.txt")),
            destination: TransferEndpoint::Remote(RemotePath::new("/srv/file.txt")),
            state,
            metadata_policy: MetadataPolicy::default(),
            conflict_policy: ConflictPolicy::default(),
            warnings: Vec::new(),
            created_at: Timestamp::from_secs_since_epoch(1),
        }
    }

    fn store_with_child(
        plan_state: TransferPlanState,
        root_state: TransferState,
        child_state: TransferState,
    ) -> TransferStore {
        TransferStore {
            just_finished_plan: None,
            plans: vec![TransferPlan {
                id: TransferPlanId(1),
                root_job_id: TransferId(1),
                remote_connection_key: None,
                source_root: TransferEndpoint::Local(LocalPath::new("/tmp/file.txt")),
                destination_root: TransferEndpoint::Remote(RemotePath::new("/srv/file.txt")),
                state: plan_state,
                planned_count: 1,
                total_bytes: Some(10),
                child_jobs: vec![TransferId(2)],
                conflict_policy: ConflictPolicy::default(),
            }],
            jobs: vec![job(1, root_state), job(2, child_state)],
            pending_conflicts: Vec::new(),
        }
    }

    fn visible_ids(store: &TransferStore) -> Vec<TransferId> {
        store.visible_jobs().into_iter().map(|job| job.id).collect()
    }

    #[test]
    fn planning_plan_shows_only_root_placeholder() {
        let store = store_with_child(
            TransferPlanState::Planning,
            TransferState::Planning,
            TransferState::Queued,
        );

        assert_eq!(visible_ids(&store), vec![TransferId(1)]);
    }

    #[test]
    fn planned_single_file_shows_only_executable_child() {
        let store = store_with_child(
            TransferPlanState::Queued,
            TransferState::Queued,
            TransferState::Queued,
        );

        assert_eq!(visible_ids(&store), vec![TransferId(2)]);
    }

    #[test]
    fn partial_planning_failure_shows_only_root_error() {
        let error = UserFacingError::new(
            ErrorCode::Unknown,
            "Preparation Failed",
            "Try the transfer again.",
        );
        let store = store_with_child(
            TransferPlanState::Failed {
                error: Box::new(error.clone()),
            },
            TransferState::Failed {
                error: Box::new(error),
                retryable: true,
            },
            TransferState::Queued,
        );

        assert_eq!(visible_ids(&store), vec![TransferId(1)]);
    }

    #[test]
    fn execution_failure_shows_only_terminal_child() {
        let error = UserFacingError::new(
            ErrorCode::Unknown,
            "Transfer Failed",
            "Try the transfer again.",
        );
        let store = store_with_child(
            TransferPlanState::Failed {
                error: Box::new(error.clone()),
            },
            TransferState::Failed {
                error: Box::new(error.clone()),
                retryable: true,
            },
            TransferState::Failed {
                error: Box::new(error),
                retryable: true,
            },
        );

        assert_eq!(visible_ids(&store), vec![TransferId(2)]);
    }

    #[test]
    fn large_plan_visible_jobs_is_linear() {
        let child_count = 5_000;
        let child_ids: Vec<TransferId> = (2..=child_count + 1).map(TransferId).collect();
        let mut jobs = Vec::with_capacity(child_count as usize + 1);
        jobs.push(job(1, TransferState::Completed));
        for &id in &child_ids {
            jobs.push(job(id.0, TransferState::Completed));
        }

        let store = TransferStore {
            just_finished_plan: None,
            plans: vec![TransferPlan {
                id: TransferPlanId(1),
                root_job_id: TransferId(1),
                remote_connection_key: None,
                source_root: TransferEndpoint::Local(LocalPath::new("/tmp/dir")),
                destination_root: TransferEndpoint::Remote(RemotePath::new("/srv/dir")),
                state: TransferPlanState::Completed,
                planned_count: child_count as usize,
                total_bytes: Some(100_000),
                child_jobs: child_ids.clone(),
                conflict_policy: ConflictPolicy::default(),
            }],
            jobs,
            pending_conflicts: Vec::new(),
        };

        let visible = store.visible_jobs();
        assert_eq!(visible.len(), child_count as usize);
        assert_eq!(visible[0].id, TransferId(2));
    }

    #[test]
    fn large_planning_plan_visible_jobs_hides_children_with_id_matcher() {
        let child_count = 10_000;
        let child_ids: Vec<TransferId> = (2..=child_count + 1).map(TransferId).collect();
        let mut jobs = Vec::with_capacity(child_count as usize + 1);
        jobs.push(job(1, TransferState::Planning));
        for &id in &child_ids {
            jobs.push(job(id.0, TransferState::Queued));
        }

        let store = TransferStore {
            just_finished_plan: None,
            plans: vec![TransferPlan {
                id: TransferPlanId(1),
                root_job_id: TransferId(1),
                remote_connection_key: None,
                source_root: TransferEndpoint::Local(LocalPath::new("/tmp/dir")),
                destination_root: TransferEndpoint::Remote(RemotePath::new("/srv/dir")),
                state: TransferPlanState::Planning,
                planned_count: child_count as usize,
                total_bytes: Some(100_000),
                child_jobs: child_ids,
                conflict_policy: ConflictPolicy::default(),
            }],
            jobs,
            pending_conflicts: Vec::new(),
        };

        let start = std::time::Instant::now();
        let visible = store.visible_jobs();
        let elapsed = start.elapsed();
        assert_eq!(visible.len(), 1);
        assert_eq!(visible[0].id, TransferId(1));
        assert!(
            elapsed.as_millis() < 50,
            "visible_transfer_jobs took too long: {elapsed:?}"
        );
    }

    #[test]
    fn retry_action_is_shown_for_retryable_failure() {
        let error = UserFacingError::new(
            ErrorCode::Unknown,
            "Transfer Failed",
            "Try the transfer again.",
        );
        let failed = job(
            1,
            TransferState::Failed {
                error: Box::new(error),
                retryable: true,
            },
        );

        assert!(
            failed.is_retryable(),
            "a retryable failure must offer the Retry control"
        );
    }

    #[test]
    fn retry_action_is_hidden_for_non_retryable_failure() {
        // Handoff failures (no connection, dropped connection, manager gone)
        // mark planned children non-retryable: they never entered the
        // transfer manager, so a Retry button would be a dead control.
        let error = UserFacingError::new(
            ErrorCode::ChannelClosed,
            "Transfer Couldn’t Start",
            "The connection closed. Reconnect and try again.",
        );
        let failed = job(
            2,
            TransferState::Failed {
                error: Box::new(error),
                retryable: false,
            },
        );

        assert!(
            !failed.is_retryable(),
            "a non-retryable handoff failure must not offer the Retry control"
        );
    }

    #[test]
    fn bandwidth_limit_badge_formats_none_single_and_dual_caps() {
        use macsftp_core::TransferBandwidthLimitConfig;

        assert_eq!(
            super::format_bandwidth_limit_badge(TransferBandwidthLimitConfig::default()),
            None
        );
        assert_eq!(
            super::format_bandwidth_limit_badge(TransferBandwidthLimitConfig {
                upload_kbps: Some(512),
                download_kbps: None,
            })
            .as_deref(),
            Some("↑ 512 KB/s")
        );
        assert_eq!(
            super::format_bandwidth_limit_badge(TransferBandwidthLimitConfig {
                upload_kbps: None,
                download_kbps: Some(2048),
            })
            .as_deref(),
            Some("↓ 2 MB/s")
        );
        assert_eq!(
            super::format_bandwidth_limit_badge(TransferBandwidthLimitConfig {
                upload_kbps: Some(1536),
                download_kbps: Some(10240),
            })
            .as_deref(),
            Some("↑ 1.5 MB/s · ↓ 10 MB/s")
        );
    }
}
