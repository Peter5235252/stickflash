//! Minimal single-column interface for StickFlash.

use gpui::{
    ClickEvent, Context, Div, FontWeight, Window, div, prelude::*, px, relative, rgb, rgba,
};

use stickflash_core::WindowsIsoInfo;
use stickflash_core::model::{RemovableDevice, format_bytes, format_duration_ms};
use stickflash_core::protocol::{JobState, JobStatus, format_speed};

use crate::app::{
    ActiveJob, ExpectedRowState, ExpectedSummary, FinishedJob, ImageSelection, JobKind, ScanState,
    SetupMode, StickFlashApp,
};
use crate::theme::{
    self, ACCENT, ACCENT_SOFT, BACKDROP, BG, BORDER, BORDER_STRONG, DANGER, DANGER_HOVER,
    DANGER_SOFT, HOVER, INK, INK_DISABLED, INK_HOVER, MONO_FONT, ON_INK, ON_INK_DISABLED, SUCCESS,
    SUCCESS_SOFT, SURFACE, SURFACE_2, TEXT, TEXT_DIM, TEXT_FAINT, WARNING, WARNING_SOFT,
};

impl StickFlashApp {
    fn render_header(&self, cx: &mut Context<Self>) -> Div {
        let nav_enabled = self.job.is_none() && self.outcome.is_none();
        div()
            .flex()
            .flex_none()
            .items_center()
            .justify_between()
            .h(px(56.0))
            .px(px(24.0))
            .bg(rgb(BG))
            .border_b_1()
            .border_color(rgb(BORDER))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(28.0))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(9.0))
                            .child(theme::logo(26.0))
                            .child(
                                div()
                                    .text_size(px(15.0))
                                    .line_height(px(20.0))
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(rgb(TEXT))
                                    .child("StickFlash"),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(20.0))
                            .child(nav_tab(
                                "nav-flash",
                                "Flash",
                                self.mode == SetupMode::Flash,
                                nav_enabled,
                                cx.listener(Self::choose_flash_mode),
                            ))
                            .child(nav_tab(
                                "nav-restore",
                                "Restore",
                                self.mode == SetupMode::Restore,
                                nav_enabled,
                                cx.listener(Self::choose_restore_mode),
                            )),
                    ),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(14.0))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(6.0))
                            .child(theme::dot(SUCCESS, 6.0))
                            .child(
                                div()
                                    .text_size(px(11.5))
                                    .line_height(px(15.0))
                                    .text_color(rgb(TEXT_DIM))
                                    .child("Offline"),
                            ),
                    )
                    .child(
                        div()
                            .text_size(px(11.5))
                            .line_height(px(15.0))
                            .font_family(MONO_FONT)
                            .text_color(rgb(TEXT_FAINT))
                            .child(format!("v{}", env!("CARGO_PKG_VERSION"))),
                    ),
            )
    }

    fn render_footer(&self) -> Div {
        div()
            .flex()
            .flex_none()
            .items_center()
            .justify_between()
            .h(px(36.0))
            .px(px(24.0))
            .border_t_1()
            .border_color(rgb(BORDER))
            .text_size(px(11.0))
            .line_height(px(15.0))
            .text_color(rgb(TEXT_FAINT))
            .child("MIT License")
            .child("No network · No telemetry · No ads")
    }

    fn render_root(&self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let mut root = div()
            .id("app-root")
            .relative()
            .flex()
            .flex_col()
            .size_full()
            .bg(rgb(BG))
            .text_color(rgb(TEXT))
            .child(self.render_header(cx));

        let content = if self.job.is_some() {
            self.render_progress_view(cx)
        } else if let Some(finished) = &self.outcome {
            self.render_outcome_view(finished, cx)
        } else {
            self.render_setup_view(window, cx)
        };

        root = root.child(
            div()
                .id("main-scroll")
                .flex()
                .flex_col()
                .flex_1()
                .min_h(px(0.0))
                .overflow_y_scroll()
                .child(content),
        );
        root = root.child(self.render_footer());

        if self.confirm_open
            && self.job.is_none()
            && self.outcome.is_none()
            && let Some(device) = self.selected_device().cloned()
        {
            if self.mode == SetupMode::Restore {
                root = root.child(self.render_restore_modal(&device, cx));
            } else if let Some(image) = &self.image {
                root = root.child(self.render_flash_modal(&device, image, cx));
            }
        }
        root
    }

    // ------------------------------------------------------------------
    // Setup
    // ------------------------------------------------------------------

    fn render_setup_view(&self, window: &mut Window, cx: &mut Context<Self>) -> Div {
        let (title, subtitle) = if self.mode == SetupMode::Restore {
            (
                "Restore",
                "Rebuild a removable drive as a clean FAT32 volume.",
            )
        } else {
            (
                "Flash",
                "Write a raw image, or build a Windows installer USB.",
            )
        };

        let panel = if self.mode == SetupMode::Restore {
            theme::panel()
                .child(restore_intro())
                .child(theme::divider())
                .child(self.render_device_section(cx))
        } else {
            theme::panel()
                .child(self.render_image_section(window, cx))
                .child(self.render_device_section(cx))
        };

        let enabled = self.can_start();
        let reason = self.blocking_reason();
        let button_label = if self.mode == SetupMode::Restore {
            "Restore drive"
        } else if self
            .image
            .as_ref()
            .is_some_and(|image| image.windows_iso.is_some())
        {
            "Build Windows USB"
        } else {
            "Flash USB drive"
        };

        let footer_hint = match &reason {
            Some(reason) => div()
                .w_full()
                .text_center()
                .text_size(px(11.5))
                .line_height(px(16.0))
                .text_color(rgb(TEXT_FAINT))
                .child(reason.clone()),
            None if self.mode == SetupMode::Restore => div()
                .w_full()
                .text_center()
                .text_size(px(11.5))
                .line_height(px(16.0))
                .text_color(rgb(TEXT_FAINT))
                .child("Label STICKFLASH · 64 MiB minimum"),
            None => div(),
        };

        div()
            .flex()
            .flex_col()
            .w_full()
            .max_w(px(720.0))
            .self_center()
            .px(px(24.0))
            .pt(px(36.0))
            .pb(px(28.0))
            .gap(px(18.0))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(3.0))
                    .child(
                        div()
                            .text_size(px(24.0))
                            .line_height(px(30.0))
                            .font_weight(FontWeight::BOLD)
                            .text_color(rgb(TEXT))
                            .child(title),
                    )
                    .child(
                        div()
                            .text_size(px(13.0))
                            .line_height(px(19.0))
                            .text_color(rgb(TEXT_DIM))
                            .child(subtitle),
                    ),
            )
            .child(panel)
            .child(
                div()
                    .flex()
                    .flex_col()
                    .w_full()
                    .gap(px(10.0))
                    .child(ink_button(
                        "primary-action",
                        button_label,
                        enabled,
                        cx.listener(Self::open_confirm),
                    ))
                    .child(footer_hint),
            )
    }

    fn render_image_section(&self, window: &mut Window, cx: &mut Context<Self>) -> Div {
        let Some(image) = &self.image else {
            return div()
                .flex()
                .flex_col()
                .child(
                    div()
                        .id("choose-image-empty")
                        .flex()
                        .items_center()
                        .justify_between()
                        .px(px(18.0))
                        .py(px(16.0))
                        .rounded_t(px(14.0))
                        .cursor_pointer()
                        .hover(|style| style.bg(rgb(HOVER)))
                        .on_click(cx.listener(Self::choose_image))
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .gap(px(2.0))
                                .child(
                                    div()
                                        .text_size(px(13.5))
                                        .line_height(px(18.0))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(rgb(TEXT))
                                        .child("Choose image"),
                                )
                                .child(
                                    div()
                                        .text_size(px(11.5))
                                        .line_height(px(16.0))
                                        .text_color(rgb(TEXT_FAINT))
                                        .child(if self.choosing_image {
                                            "Select a file in the open dialog…"
                                        } else {
                                            "IMG, ISO, RAW, BIN"
                                        }),
                                ),
                        )
                        .child(
                            div()
                                .text_size(px(18.0))
                                .line_height(px(18.0))
                                .text_color(rgb(TEXT_FAINT))
                                .child("+"),
                        ),
                )
                .child(theme::divider());
        };

        let mut section = div().flex().flex_col();

        // File row.
        section = section.child(
            div()
                .flex()
                .items_center()
                .gap(px(11.0))
                .px(px(18.0))
                .py(px(14.0))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_center()
                        .flex_none()
                        .w(px(34.0))
                        .h(px(34.0))
                        .rounded(px(8.0))
                        .bg(rgb(SURFACE_2))
                        .border_1()
                        .border_color(rgb(BORDER))
                        .font_family(MONO_FONT)
                        .text_size(px(9.5))
                        .font_weight(FontWeight::BOLD)
                        .text_color(rgb(TEXT_DIM))
                        .child(if image.windows_iso.is_some() {
                            "ISO"
                        } else {
                            "IMG"
                        }),
                )
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .flex_1()
                        .min_w(px(0.0))
                        .gap(px(1.0))
                        .child(
                            div()
                                .text_size(px(13.5))
                                .line_height(px(18.0))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(rgb(TEXT))
                                .truncate()
                                .child(image.name.clone()),
                        )
                        .child(
                            div()
                                .text_size(px(11.5))
                                .line_height(px(16.0))
                                .text_color(rgb(TEXT_FAINT))
                                .truncate()
                                .child(image.path.display().to_string()),
                        ),
                )
                .child(
                    div()
                        .flex_none()
                        .text_size(px(12.0))
                        .text_color(rgb(TEXT_DIM))
                        .child(format_bytes(image.size_bytes)),
                )
                .child(quiet_text_button(
                    "change-image",
                    "Change",
                    cx.listener(Self::choose_image),
                ))
                .child(quiet_text_button(
                    "remove-image",
                    "Remove",
                    cx.listener(Self::clear_image),
                )),
        );

        section = section.child(theme::divider());

        // Scan / details block.
        let mut body = div()
            .flex()
            .flex_col()
            .gap(px(11.0))
            .px(px(18.0))
            .py(px(14.0));
        match &image.scan {
            ScanState::Scanning { done, total } => {
                let fraction = if *total > 0 {
                    (*done as f32 / *total as f32).clamp(0.0, 1.0)
                } else {
                    0.0
                };
                body = body
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .text_size(px(12.5))
                                    .text_color(rgb(TEXT_DIM))
                                    .child("Reading image…"),
                            )
                            .child(
                                div()
                                    .font_family(MONO_FONT)
                                    .text_size(px(11.5))
                                    .text_color(rgb(TEXT_FAINT))
                                    .child(format!("{:.0}%", fraction * 100.0)),
                            ),
                    )
                    .child(progress_bar(fraction, ACCENT, BORDER, 4.0));
            }
            ScanState::Failed(error) => {
                body = body.child(
                    div()
                        .text_size(px(12.0))
                        .line_height(px(17.0))
                        .text_color(rgb(DANGER))
                        .child(error.clone()),
                );
            }
            ScanState::Ready(digests) => {
                if let Some(info) = &image.windows_iso {
                    body = body.child(windows_iso_note(info, image.wim_splitter_available));
                }
                if let Some(error) = &image.iso_probe_error {
                    body = body.child(
                        div()
                            .text_size(px(12.0))
                            .line_height(px(17.0))
                            .text_color(rgb(DANGER))
                            .child(format!("ISO inspection failed: {error}")),
                    );
                }
                body = body.child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(10.0))
                        .child(
                            div()
                                .w(px(46.0))
                                .flex_none()
                                .text_size(px(10.0))
                                .font_weight(FontWeight::BOLD)
                                .text_color(rgb(TEXT_FAINT))
                                .child("BLAKE3"),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w(px(0.0))
                                .truncate()
                                .font_family(MONO_FONT)
                                .text_size(px(11.0))
                                .line_height(px(16.0))
                                .text_color(rgb(TEXT_DIM))
                                .child(digests.blake3_hex()),
                        ),
                );
            }
        }

        if !matches!(image.scan, ScanState::Failed(_)) {
            let focused = self.hash_focus.is_focused(window);
            let mut field = div()
                .id("hash-input")
                .flex()
                .items_center()
                .gap(px(2.0))
                .h(px(34.0))
                .px(px(10.0))
                .rounded(px(8.0))
                .bg(rgb(if focused { SURFACE } else { SURFACE_2 }))
                .border_1()
                .border_color(if focused { rgb(ACCENT) } else { rgb(BORDER) })
                .cursor_text()
                .track_focus(&self.hash_focus)
                .on_click(cx.listener(Self::focus_hash_input))
                .on_key_down(cx.listener(Self::on_hash_key_down));
            if self.expected_input.is_empty() {
                field = field.child(
                    div()
                        .flex_1()
                        .truncate()
                        .text_size(px(12.0))
                        .text_color(rgb(TEXT_FAINT))
                        .child("Expected checksum (optional: blake3:… or sha256:…)"),
                );
            } else {
                field = field.child(
                    div()
                        .flex_1()
                        .truncate()
                        .font_family(MONO_FONT)
                        .text_size(px(11.0))
                        .text_color(rgb(TEXT))
                        .child(self.expected_input.clone()),
                );
            }
            if focused {
                field = field.child(div().w(px(1.5)).h(px(16.0)).flex_none().bg(rgb(ACCENT)));
            }
            body = body.child(field);

            let expected = self.expected_summary();
            if !expected.rows.is_empty() {
                body = body.child(expected_rows(&expected));
            }
        }

        section = section.child(body).child(theme::divider());
        section
    }

    fn render_device_section(&self, cx: &mut Context<Self>) -> Div {
        let mut section = div().flex().flex_col().child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .px(px(18.0))
                .pt(px(13.0))
                .pb(px(9.0))
                .child(theme::label("USB DRIVE"))
                .child(quiet_text_button(
                    "refresh-devices",
                    if self.devices_in_flight {
                        "Scanning…"
                    } else {
                        "Refresh"
                    },
                    cx.listener(Self::refresh_clicked),
                )),
        );

        if self.devices.is_empty() {
            let (title, sub, is_error) = if self.devices_loading {
                ("Looking for USB drives…".to_string(), String::new(), false)
            } else if let Some(error) = &self.devices_error {
                ("Couldn't scan USB drives.".to_string(), error.clone(), true)
            } else {
                (
                    "No removable USB drives found.".to_string(),
                    "Connect a drive and press Refresh.".to_string(),
                    false,
                )
            };
            section = section.child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(2.0))
                    .px(px(18.0))
                    .pb(px(16.0))
                    .child(
                        div()
                            .text_size(px(12.5))
                            .line_height(px(17.0))
                            .text_color(rgb(if is_error { DANGER } else { TEXT_DIM }))
                            .child(title),
                    )
                    .when(!sub.is_empty(), |el| {
                        el.child(
                            div()
                                .text_size(px(11.5))
                                .line_height(px(16.0))
                                .text_color(rgb(if is_error { DANGER } else { TEXT_FAINT }))
                                .child(sub),
                        )
                    }),
            );
        } else {
            let devices = self.devices.clone();
            let selected = self.selected_device.clone();
            section = section.child(div().flex().flex_col().children(
                devices.into_iter().enumerate().map(|(index, device)| {
                    let is_selected = selected.as_deref() == Some(device.id.as_str());
                    let click_id = device.id.clone();
                    div()
                        .id(("device-row", index))
                        .flex()
                        .items_center()
                        .gap(px(12.0))
                        .px(px(18.0))
                        .py(px(11.0))
                        .when(index > 0, |el| el.border_t_1().border_color(rgb(BORDER)))
                        .when(is_selected, |el| el.bg(rgb(ACCENT_SOFT)))
                        .cursor_pointer()
                        .hover(|style| style.bg(rgb(if is_selected { ACCENT_SOFT } else { HOVER })))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.select_device(click_id.clone(), cx)
                        }))
                        .child(
                            div()
                                .flex()
                                .flex_none()
                                .items_center()
                                .justify_center()
                                .size(px(16.0))
                                .rounded_full()
                                .border_1()
                                .border_color(if is_selected {
                                    rgb(ACCENT)
                                } else {
                                    rgb(BORDER_STRONG)
                                })
                                .when(is_selected, |el| {
                                    el.child(div().size(px(8.0)).rounded_full().bg(rgb(ACCENT)))
                                }),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .flex_1()
                                .min_w(px(0.0))
                                .gap(px(1.0))
                                .child(
                                    div()
                                        .text_size(px(13.0))
                                        .line_height(px(18.0))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(rgb(TEXT))
                                        .truncate()
                                        .child(device.name.clone()),
                                )
                                .child(
                                    div()
                                        .text_size(px(11.5))
                                        .line_height(px(16.0))
                                        .text_color(rgb(TEXT_DIM))
                                        .truncate()
                                        .child(format!(
                                            "{} · {} · ID {}",
                                            format_bytes(device.size_bytes),
                                            device.mount_summary(),
                                            device.fingerprint
                                        )),
                                ),
                        )
                        .when(is_selected, |el| {
                            el.child(
                                div()
                                    .flex_none()
                                    .text_size(px(11.0))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(rgb(ACCENT))
                                    .child("Selected"),
                            )
                        })
                }),
            ));
        }

        section.child(
            div()
                .px(px(18.0))
                .py(px(9.0))
                .border_t_1()
                .border_color(rgb(BORDER))
                .text_size(px(11.0))
                .line_height(px(15.0))
                .text_color(rgb(TEXT_FAINT))
                .child("Removable USB drives only. System disks are always rejected."),
        )
    }

    // ------------------------------------------------------------------
    // Confirmation
    // ------------------------------------------------------------------

    fn render_flash_modal(
        &self,
        device: &RemovableDevice,
        image: &ImageSelection,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let windows_iso = image.windows_iso.as_ref();
        let (title, text, button_label, summary_extra) = if let Some(info) = windows_iso {
            let text = if info.needs_wim_split {
                "Everything on this drive will be replaced with a UEFI Windows installer. install.wim is split first."
            } else {
                "Everything on this drive will be replaced with a UEFI Windows installer."
            };
            (
                format!("Erase and rebuild {}?", device.name),
                text.to_string(),
                "Erase & build",
                Some((
                    "Output",
                    if info.needs_wim_split {
                        "Windows installer · FAT32 · UEFI · WIM split"
                    } else {
                        "Windows installer · FAT32 · UEFI"
                    },
                )),
            )
        } else {
            (
                format!("Erase {}?", device.name),
                "Everything on this drive will be overwritten by the image. This cannot be undone."
                    .to_string(),
                "Erase & flash",
                None,
            )
        };
        let target = format!(
            "{} · {} · {}",
            device.name,
            format_bytes(device.size_bytes),
            device.mount_summary()
        );
        let source = if windows_iso.is_some() {
            format!("{} · Windows ISO", image.name)
        } else {
            format!("{} · {}", image.name, format_bytes(image.size_bytes))
        };
        let mut rows = vec![("Target", target), ("Image", source)];
        if let Some((label, value)) = summary_extra {
            rows.push((label, value.to_string()));
        }
        confirm_overlay(
            title,
            text,
            rows,
            format!(
                "I understand that everything on {} will be erased.",
                device.mount_summary()
            ),
            button_label,
            self.confirm_checked,
            cx,
        )
    }

    fn render_restore_modal(
        &self,
        device: &RemovableDevice,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        confirm_overlay(
            format!("Erase and rebuild {}?", device.name),
            "Everything on this drive will be replaced with an empty FAT32 volume. This cannot be undone.".to_string(),
            vec![
                (
                    "Target",
                    format!(
                        "{} · {} · {}",
                        device.name,
                        format_bytes(device.size_bytes),
                        device.mount_summary()
                    ),
                ),
                ("Result", "Clean FAT32 · label STICKFLASH".to_string()),
            ],
            format!(
                "I understand that everything on {} will be erased.",
                device.mount_summary()
            ),
            "Erase & restore",
            self.confirm_checked,
            cx,
        )
    }

    // ------------------------------------------------------------------
    // Progress
    // ------------------------------------------------------------------

    fn render_progress_view(&self, cx: &mut Context<Self>) -> Div {
        let Some(job) = &self.job else {
            return div();
        };
        let status = job.status.as_ref();
        let waiting = status.is_none();
        let state = status.map(|s| s.state).unwrap_or(JobState::Starting);
        let total = status
            .map(|s| s.total_bytes)
            .unwrap_or(job.image_size)
            .max(1);
        let done = status.map(|s| s.done_bytes).unwrap_or(0);
        let fraction = (done as f32 / total as f32).clamp(0.0, 1.0);
        let elapsed_ms = job.started.elapsed().as_millis().min(u128::from(u64::MAX)) as u64;
        let copy = progress_copy(job, status, waiting);

        // Headline.
        let mut page = div()
            .flex()
            .flex_col()
            .w_full()
            .max_w(px(680.0))
            .self_center()
            .px(px(24.0))
            .pt(px(42.0))
            .pb(px(28.0))
            .gap(px(0.0))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(12.0))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(7.0))
                            .child(theme::dot(copy.tone, 6.0))
                            .child(theme::label_with_color(copy.kicker, copy.tone)),
                    )
                    .child(
                        div()
                            .text_size(px(11.5))
                            .line_height(px(16.0))
                            .text_color(rgb(TEXT_FAINT))
                            .truncate()
                            .child(job.device.name.clone()),
                    ),
            )
            .child(
                div()
                    .mt(px(12.0))
                    .text_size(px(26.0))
                    .line_height(px(32.0))
                    .font_weight(FontWeight::BOLD)
                    .text_color(rgb(TEXT))
                    .child(copy.title),
            )
            .child(
                div()
                    .mt(px(4.0))
                    .text_size(px(13.0))
                    .line_height(px(19.0))
                    .text_color(rgb(TEXT_DIM))
                    .child(copy.subtitle),
            );

        // Percentage + bar.
        let phase_value_label = match state {
            JobState::Preparing => "EXTRACTED",
            JobState::Verifying => "READ BACK",
            _ => "WRITTEN",
        };
        page = page
            .child(
                div()
                    .flex()
                    .items_end()
                    .justify_between()
                    .mt(px(26.0))
                    .child(
                        div()
                            .font_family(MONO_FONT)
                            .text_size(px(46.0))
                            .line_height(px(48.0))
                            .font_weight(FontWeight::BOLD)
                            .text_color(rgb(TEXT))
                            .child(if waiting {
                                "—".to_string()
                            } else {
                                format!("{:.0}%", fraction * 100.0)
                            }),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .items_end()
                            .gap(px(2.0))
                            .child(
                                div()
                                    .font_family(MONO_FONT)
                                    .text_size(px(12.0))
                                    .line_height(px(17.0))
                                    .text_color(rgb(TEXT_DIM))
                                    .child(if waiting {
                                        "0 B written".to_string()
                                    } else {
                                        format!("{} / {}", format_bytes(done), format_bytes(total))
                                    }),
                            )
                            .child(
                                div()
                                    .text_size(px(11.5))
                                    .line_height(px(16.0))
                                    .text_color(rgb(TEXT_FAINT))
                                    .child(status_text_line(job, status, waiting)),
                            ),
                    ),
            )
            .child(
                div()
                    .mt(px(10.0))
                    .child(progress_bar(fraction, copy.tone, BORDER, 4.0)),
            );

        // Live telemetry.
        let speed = status.map(|s| s.bytes_per_second).unwrap_or(0);
        let eta_ms = status.map(|s| s.eta_ms).unwrap_or(0);
        let measured = matches!(
            state,
            JobState::Preparing | JobState::Writing | JobState::Verifying
        ) && !waiting;
        let samples = &job.speed_samples;
        let speed_value = if waiting {
            "—".to_string()
        } else {
            format_speed(speed)
        };
        let speed_col = div()
            .flex()
            .flex_col()
            .gap(px(4.0))
            .flex_1()
            .min_w(px(0.0))
            .child(theme::label(if measured {
                "SPEED · LIVE"
            } else {
                "SPEED"
            }))
            .child(
                div()
                    .flex()
                    .items_end()
                    .gap(px(8.0))
                    .child(
                        div()
                            .font_family(MONO_FONT)
                            .text_size(px(14.5))
                            .line_height(px(20.0))
                            .font_weight(FontWeight::BOLD)
                            .text_color(rgb(if speed > 0 { TEXT } else { TEXT_FAINT }))
                            .child(speed_value),
                    )
                    .when(samples.len() >= 2, |el| {
                        el.child(sparkline(samples, copy.tone, 58.0, 18.0))
                    }),
            );

        let telemetry = div()
            .flex()
            .items_start()
            .gap(px(24.0))
            .mt(px(22.0))
            .pt(px(16.0))
            .border_t_1()
            .border_color(rgb(BORDER))
            .child(speed_col)
            .child(telemetry_col(
                "ELAPSED",
                format_duration_ms(elapsed_ms),
                TEXT,
            ))
            .child(telemetry_col(
                "ETA",
                if eta_ms > 0 && measured {
                    format_duration_ms(eta_ms)
                } else {
                    "—".to_string()
                },
                TEXT,
            ))
            .child(telemetry_col(
                phase_value_label,
                if waiting {
                    "—".to_string()
                } else {
                    format_bytes(done)
                },
                TEXT,
            ));
        page = page.child(telemetry);

        // Cancel + footnote.
        let cancel = div()
            .id("cancel-job")
            .flex()
            .items_center()
            .text_size(px(12.5))
            .line_height(px(18.0))
            .font_weight(FontWeight::SEMIBOLD)
            .text_color(rgb(if job.cancel_requested {
                TEXT_FAINT
            } else {
                TEXT_DIM
            }))
            .when(!job.cancel_requested, |el| {
                el.cursor_pointer()
                    .hover(|style| style.text_color(rgb(DANGER)))
                    .on_click(cx.listener(Self::cancel_job))
            })
            .child(if job.cancel_requested {
                "Cancelling…"
            } else {
                "Cancel"
            });

        let note = if job.close_notice {
            div()
                .text_size(px(11.5))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(rgb(WARNING))
                .child("Still running — cancel first to close.")
        } else {
            div()
                .text_size(px(11.5))
                .line_height(px(16.0))
                .text_color(rgb(TEXT_FAINT))
                .child(copy.footnote)
        };

        page.child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .gap(px(16.0))
                .mt(px(24.0))
                .pt(px(14.0))
                .border_t_1()
                .border_color(rgb(BORDER))
                .child(note)
                .child(cancel),
        )
    }

    // ------------------------------------------------------------------
    // Outcome
    // ------------------------------------------------------------------

    fn render_outcome_view(&self, finished: &FinishedJob, cx: &mut Context<Self>) -> Div {
        let copy = outcome_copy(finished);
        let status = &finished.final_status;
        let is_restore = finished.kind.is_restore();
        let is_windows = finished.kind.is_windows_iso();
        let success = copy.success;

        let icon_bg = match copy.tone {
            SUCCESS => SUCCESS_SOFT,
            WARNING => WARNING_SOFT,
            _ => DANGER_SOFT,
        };

        let mut details = div()
            .flex()
            .flex_col()
            .w_full()
            .mt(px(24.0))
            .border_t_1()
            .border_color(rgb(BORDER));

        if success {
            details = details
                .child(detail_row(
                    "Drive",
                    format!("{} · {}", finished.device.name, format_bytes(finished.device.size_bytes)),
                ))
                .when(is_restore, |el| {
                    el.child(detail_row("Filesystem", "FAT32 · label STICKFLASH".to_string()))
                        .child(detail_row("Time", format_duration_ms(status.elapsed_ms)))
                        .child(detail_row(
                            "Verified",
                            "Partition table, boot sectors, FATs, and root directory read back identically".to_string(),
                        ))
                })
                .when(!is_restore, |el| {
                    el.child(detail_row(
                        if is_windows { "ISO" } else { "Image" },
                        format!("{} · {}", finished.display_name, format_bytes(finished.image_size)),
                    ))
                    .child(detail_row(
                        "Output",
                        if is_windows {
                            "Windows installer · FAT32 · UEFI".to_string()
                        } else {
                            "Raw image · byte-for-byte".to_string()
                        },
                    ))
                    .child(detail_row("Time", format_duration_ms(status.elapsed_ms)))
                    .when(!finished.expected.is_empty(), |el| {
                        el.child(detail_row(
                            "Checksum",
                            if is_windows {
                                "Supplied ISO checksum matched before extraction".to_string()
                            } else {
                                "Supplied checksum matched before flashing".to_string()
                            },
                        ))
                    })
                });
            if !is_restore
                && let (Some(source), Some(verified)) =
                    (&status.source_blake3, &status.verified_blake3)
            {
                details = details
                    .child(detail_row("BLAKE3 · source", source.clone()))
                    .child(detail_row("BLAKE3 · read back", verified.clone()));
            }
        } else {
            details = details
                .child(detail_row(
                    "Drive",
                    format!(
                        "{} · {}",
                        finished.device.name,
                        format_bytes(finished.device.size_bytes)
                    ),
                ))
                .child(detail_row(
                    if is_restore { "Operation" } else { "Source" },
                    if is_restore {
                        "Restore as FAT32".to_string()
                    } else {
                        format!(
                            "{} · {}",
                            finished.display_name,
                            format_bytes(finished.image_size)
                        )
                    },
                ))
                .child(detail_row("Result", copy.state_line.clone()));
            if let Some(offset) = status.error_offset {
                details = details.child(detail_row(
                    "First mismatch",
                    format!("byte offset {offset}"),
                ));
            }
            if let Some(code) = &status.error_code {
                details = details.child(detail_row("Error", code.clone()));
            }
        }

        // Buttons.
        let primary: (&str, OutcomeAction) = if success {
            if is_restore {
                ("Restore another", StickFlashApp::start_over_clicked)
            } else {
                ("Flash another", StickFlashApp::start_over_clicked)
            }
        } else {
            ("Start over", StickFlashApp::start_over_clicked)
        };
        let secondary: (&str, OutcomeAction) = if success {
            if is_restore {
                ("Flash an image", StickFlashApp::go_flash_clicked)
            } else {
                ("Flash again", StickFlashApp::same_image_clicked)
            }
        } else if is_restore
            || finished
                .image_path
                .as_ref()
                .is_some_and(|path| path.is_file())
        {
            ("Try again", StickFlashApp::retry_clicked)
        } else {
            ("Choose an image", StickFlashApp::start_over_clicked)
        };

        let actions = div()
            .flex()
            .items_center()
            .gap(px(14.0))
            .mt(px(24.0))
            .child(ink_button(
                "outcome-primary",
                primary.0,
                true,
                cx.listener(primary.1),
            ))
            .child(quiet_text_button(
                "outcome-secondary",
                secondary.0,
                cx.listener(secondary.1),
            ));

        let mut page = div()
            .flex()
            .flex_col()
            .w_full()
            .max_w(px(680.0))
            .self_center()
            .px(px(24.0))
            .pt(px(42.0))
            .pb(px(28.0))
            .child(theme::badge_circle(
                copy.icon, copy.tone, icon_bg, 40.0, 21.0,
            ))
            .child(
                div()
                    .mt(px(16.0))
                    .text_size(px(26.0))
                    .line_height(px(32.0))
                    .font_weight(FontWeight::BOLD)
                    .text_color(rgb(TEXT))
                    .child(copy.title),
            )
            .child(
                div()
                    .mt(px(6.0))
                    .text_size(px(13.0))
                    .line_height(px(19.5))
                    .text_color(rgb(TEXT_DIM))
                    .child(copy.message),
            )
            .child(details)
            .child(actions);

        if success {
            page = page.child(
                div()
                    .mt(px(16.0))
                    .text_size(px(11.5))
                    .line_height(px(16.0))
                    .text_color(rgb(TEXT_FAINT))
                    .child(copy.footnote),
            );
        }
        page
    }
}

impl gpui::Render for StickFlashApp {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.render_root(window, cx)
    }
}

// ----------------------------------------------------------------------
// Small building blocks
// ----------------------------------------------------------------------

type OutcomeAction = fn(&mut StickFlashApp, &ClickEvent, &mut Window, &mut Context<StickFlashApp>);

fn nav_tab(
    id: &'static str,
    text: &'static str,
    active: bool,
    enabled: bool,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut gpui::App) + 'static,
) -> impl IntoElement {
    let mut tab = div()
        .id(id)
        .flex()
        .flex_col()
        .justify_center()
        .h(px(56.0))
        .gap(px(4.0))
        .px(px(1.0))
        .text_size(px(12.5))
        .line_height(px(17.0))
        .font_weight(if active {
            FontWeight::BOLD
        } else {
            FontWeight::MEDIUM
        })
        .text_color(rgb(if active {
            TEXT
        } else if enabled {
            TEXT_DIM
        } else {
            TEXT_FAINT
        }))
        .child(text)
        .child(div().h(px(2.0)).w_full().rounded_full().bg(if active {
            rgb(ACCENT)
        } else {
            rgb(BG)
        }));
    if enabled {
        tab = tab
            .cursor_pointer()
            .hover(|style| style.text_color(rgb(TEXT)))
            .on_click(on_click);
    }
    tab
}

fn ink_button(
    id: &'static str,
    label: &'static str,
    enabled: bool,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut gpui::App) + 'static,
) -> impl IntoElement {
    div()
        .id(id)
        .flex()
        .items_center()
        .justify_center()
        .h(px(44.0))
        .px(px(22.0))
        .min_w(px(116.0))
        .rounded(px(10.0))
        .bg(rgb(if enabled { INK } else { INK_DISABLED }))
        .text_size(px(13.0))
        .font_weight(FontWeight::BOLD)
        .text_color(rgb(if enabled { ON_INK } else { ON_INK_DISABLED }))
        .when(enabled, |el| {
            el.cursor_pointer()
                .hover(|style| style.bg(rgb(INK_HOVER)))
                .on_click(on_click)
        })
        .child(label)
}

fn quiet_text_button(
    id: &'static str,
    label: &'static str,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut gpui::App) + 'static,
) -> impl IntoElement {
    div()
        .id(id)
        .flex_none()
        .px(px(4.0))
        .py(px(3.0))
        .text_size(px(11.5))
        .line_height(px(16.0))
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(rgb(TEXT_DIM))
        .cursor_pointer()
        .hover(|style| style.text_color(rgb(ACCENT)))
        .on_click(on_click)
        .child(label)
}

fn progress_bar(fraction: f32, color: u32, track: u32, height: f32) -> Div {
    div()
        .w_full()
        .h(px(height))
        .rounded_full()
        .bg(rgb(track))
        .overflow_hidden()
        .child(
            div()
                .h_full()
                .w(relative(fraction.clamp(0.0, 1.0)))
                .rounded_full()
                .bg(rgb(color)),
        )
}

fn sparkline(samples: &[u64], color: u32, width: f32, height: f32) -> Div {
    let max = samples.iter().copied().max().unwrap_or(1).max(1) as f32;
    let count = samples.len().min(12) as f32;
    let bar_width = ((width - (count - 1.0)) / count).max(1.0);
    let bars = samples
        .iter()
        .rev()
        .take(12)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .map(|&sample| {
            let ratio = (sample as f32 / max).clamp(0.12, 1.0);
            let bar_height = ((height - 2.0) * ratio + 2.0).round();
            div()
                .w(px(bar_width))
                .h(px(bar_height))
                .flex_none()
                .rounded_full()
                .bg(rgb(color))
        });
    div()
        .flex()
        .items_end()
        .gap(px(1.0))
        .w(px(width))
        .h(px(height))
        .children(bars)
}

fn telemetry_col(label: &'static str, value: String, color: u32) -> Div {
    div()
        .flex()
        .flex_col()
        .gap(px(4.0))
        .flex_1()
        .min_w(px(0.0))
        .child(theme::label(label))
        .child(
            div()
                .font_family(MONO_FONT)
                .text_size(px(14.5))
                .line_height(px(20.0))
                .font_weight(FontWeight::BOLD)
                .text_color(rgb(if value == "—" { TEXT_FAINT } else { color }))
                .child(value),
        )
}

fn windows_iso_note(info: &WindowsIsoInfo, splitter_available: bool) -> Div {
    let install = match info.install_kind.as_str() {
        "wim" => format!("install.wim {}", format_bytes(info.install_image_bytes)),
        "esd" => format!("install.esd {}", format_bytes(info.install_image_bytes)),
        "swm" => format!("install*.swm {}", format_bytes(info.install_image_bytes)),
        other => format!("{other} {}", format_bytes(info.install_image_bytes)),
    };
    let (line, color) = if let Some(path) = &info.other_oversized_file {
        (
            format!("{path} exceeds the 4 GiB FAT32 file limit."),
            DANGER,
        )
    } else if info.needs_wim_split && !splitter_available {
        (
            format!("{install} · needs wimlib-imagex to split before writing."),
            DANGER,
        )
    } else if info.needs_wim_split {
        (
            format!("{install} · builds a UEFI FAT32 USB and splits install.wim first."),
            TEXT_DIM,
        )
    } else {
        (
            format!("{install} · builds a UEFI-bootable FAT32 USB."),
            TEXT_DIM,
        )
    };
    div()
        .flex()
        .flex_col()
        .gap(px(2.0))
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(7.0))
                .child(theme::dot(
                    if color == DANGER { DANGER } else { ACCENT },
                    6.0,
                ))
                .child(
                    div()
                        .text_size(px(12.0))
                        .line_height(px(17.0))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(rgb(TEXT))
                        .child(format!("Windows installer · {} files", info.file_count)),
                ),
        )
        .child(
            div()
                .pl(px(13.0))
                .text_size(px(11.5))
                .line_height(px(16.0))
                .text_color(rgb(color))
                .child(line),
        )
}

fn expected_rows(summary: &ExpectedSummary) -> Div {
    let rows = summary.rows.iter().map(|row| {
        let (color, status) = match row.state {
            ExpectedRowState::Match => (SUCCESS, "matches"),
            ExpectedRowState::Mismatch => (DANGER, "mismatch"),
            ExpectedRowState::Error => (DANGER, "invalid"),
            ExpectedRowState::Unknown => (TEXT_DIM, "checking"),
        };
        div()
            .flex()
            .items_start()
            .gap(px(7.0))
            .child(div().mt(px(4.5)).child(theme::dot(color, 5.0)))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_w(px(0.0))
                    .gap(px(1.0))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap(px(8.0))
                            .child(
                                div()
                                    .text_size(px(11.5))
                                    .line_height(px(15.0))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(rgb(TEXT))
                                    .truncate()
                                    .child(row.label.clone()),
                            )
                            .child(
                                div()
                                    .flex_none()
                                    .text_size(px(11.0))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(rgb(color))
                                    .child(status),
                            ),
                    )
                    .child(
                        div()
                            .text_size(px(11.0))
                            .line_height(px(15.0))
                            .text_color(rgb(if row.state == ExpectedRowState::Error {
                                DANGER
                            } else {
                                TEXT_FAINT
                            }))
                            .child(row.detail.clone()),
                    ),
            )
    });
    div().flex().flex_col().gap(px(6.0)).children(rows)
}

fn restore_intro() -> Div {
    div()
        .flex()
        .flex_col()
        .gap(px(3.0))
        .px(px(18.0))
        .py(px(16.0))
        .child(
            div()
                .text_size(px(13.0))
                .line_height(px(18.0))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(rgb(TEXT))
                .child("One-click un-brick"),
        )
        .child(
            div()
                .text_size(px(12.0))
                .line_height(px(17.0))
                .text_color(rgb(TEXT_DIM))
                .child("Wipes the drive and rebuilds a clean MBR + FAT32 filesystem. Every written structure is read back."),
        )
}

fn confirm_overlay(
    title: String,
    body: String,
    rows: Vec<(&'static str, String)>,
    checkbox_label: String,
    button_label: &'static str,
    checked: bool,
    cx: &mut Context<StickFlashApp>,
) -> impl IntoElement {
    let checkbox = div()
        .flex_none()
        .flex()
        .items_center()
        .justify_center()
        .size(px(18.0))
        .rounded(px(5.0))
        .bg(if checked { rgb(ACCENT) } else { rgb(SURFACE) })
        .border_1()
        .border_color(if checked {
            rgb(ACCENT)
        } else {
            rgb(BORDER_STRONG)
        })
        .when(checked, |el| {
            el.child(
                div()
                    .text_color(rgb(ON_INK))
                    .text_size(px(12.0))
                    .line_height(px(12.0))
                    .font_weight(FontWeight::BOLD)
                    .child("✓"),
            )
        });

    let summary = div()
        .flex()
        .flex_col()
        .gap(px(8.0))
        .p(px(12.0))
        .rounded(px(10.0))
        .bg(rgb(SURFACE_2))
        .children(rows.into_iter().map(|(label, value)| {
            div()
                .flex()
                .items_start()
                .gap(px(12.0))
                .child(
                    div()
                        .w(px(62.0))
                        .flex_none()
                        .text_size(px(11.5))
                        .line_height(px(17.0))
                        .text_color(rgb(TEXT_FAINT))
                        .child(label),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.0))
                        .text_size(px(12.0))
                        .line_height(px(17.0))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(rgb(TEXT))
                        .child(value),
                )
        }));

    let cancel = div()
        .id("confirm-cancel")
        .flex()
        .items_center()
        .justify_center()
        .h(px(38.0))
        .px(px(14.0))
        .rounded(px(9.0))
        .text_size(px(12.5))
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(rgb(TEXT_DIM))
        .cursor_pointer()
        .hover(|style| style.bg(rgb(HOVER)).text_color(rgb(TEXT)))
        .on_click(cx.listener(StickFlashApp::close_confirm))
        .child("Cancel");

    let confirm = div()
        .id("confirm-action")
        .flex()
        .items_center()
        .justify_center()
        .h(px(38.0))
        .px(px(16.0))
        .rounded(px(9.0))
        .bg(if checked {
            rgb(DANGER)
        } else {
            rgb(DANGER_SOFT)
        })
        .text_size(px(12.5))
        .font_weight(FontWeight::BOLD)
        .text_color(rgb(if checked { ON_INK } else { DANGER }))
        .when(checked, |el| {
            el.cursor_pointer()
                .hover(|style| style.bg(rgb(DANGER_HOVER)))
                .on_click(cx.listener(StickFlashApp::confirm_action))
        })
        .child(button_label);

    div()
        .id("modal-backdrop")
        .absolute()
        .top(px(0.0))
        .left(px(0.0))
        .size_full()
        .occlude()
        .flex()
        .items_center()
        .justify_center()
        .p(px(24.0))
        .bg(rgba(BACKDROP))
        .child(
            div()
                .flex()
                .flex_col()
                .w(px(460.0))
                .max_w_full()
                .gap(px(14.0))
                .p(px(22.0))
                .rounded(px(16.0))
                .bg(rgb(SURFACE))
                .border_1()
                .border_color(rgb(BORDER_STRONG))
                .shadow_lg()
                .child(
                    div()
                        .text_size(px(20.0))
                        .line_height(px(26.0))
                        .font_weight(FontWeight::BOLD)
                        .text_color(rgb(TEXT))
                        .child(title),
                )
                .child(
                    div()
                        .text_size(px(12.5))
                        .line_height(px(18.0))
                        .text_color(rgb(TEXT_DIM))
                        .child(body),
                )
                .child(summary)
                .child(
                    div()
                        .id("confirm-checkbox")
                        .flex()
                        .items_center()
                        .gap(px(10.0))
                        .py(px(2.0))
                        .cursor_pointer()
                        .on_click(cx.listener(StickFlashApp::toggle_confirm_check))
                        .child(checkbox)
                        .child(
                            div()
                                .flex_1()
                                .text_size(px(12.0))
                                .line_height(px(17.0))
                                .text_color(rgb(TEXT))
                                .child(checkbox_label),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(px(12.0))
                        .mt(px(2.0))
                        .child(
                            div()
                                .flex_1()
                                .text_size(px(11.0))
                                .line_height(px(15.0))
                                .text_color(rgb(TEXT_FAINT))
                                .child("Administrator approval is required next."),
                        )
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(6.0))
                                .child(cancel)
                                .child(confirm),
                        ),
                ),
        )
}

fn detail_row(label: &'static str, value: String) -> Div {
    let is_hash = value.len() == 64 && value.bytes().all(|b| b.is_ascii_hexdigit());
    div()
        .flex()
        .items_start()
        .gap(px(12.0))
        .w_full()
        .py(px(10.0))
        .border_b_1()
        .border_color(rgb(BORDER))
        .child(
            div()
                .w(px(112.0))
                .flex_none()
                .text_size(px(11.5))
                .line_height(px(17.0))
                .text_color(rgb(TEXT_FAINT))
                .child(label),
        )
        .child(
            div()
                .flex_1()
                .min_w(px(0.0))
                .when(is_hash, |el| el.font_family(MONO_FONT).text_size(px(10.5)))
                .when(!is_hash, |el| el.text_size(px(12.0)))
                .line_height(px(17.0))
                .text_color(rgb(TEXT))
                .child(value),
        )
}

struct ProgressCopy {
    kicker: &'static str,
    title: &'static str,
    subtitle: &'static str,
    footnote: &'static str,
    tone: u32,
}

fn progress_copy(job: &ActiveJob, status: Option<&JobStatus>, waiting: bool) -> ProgressCopy {
    const FOOT_KEEP: &str = "Keep the drive connected.";
    const FOOT_WAIT: &str = "Nothing is written until you approve.";
    const FOOT_PREP: &str = "The drive is untouched until preparation finishes.";
    if waiting {
        if job.cancel_requested {
            return ProgressCopy {
                kicker: "CANCELLING",
                title: "Waiting for approval",
                subtitle: "Dismiss or approve the prompt. The drive will not be written.",
                footnote: FOOT_WAIT,
                tone: WARNING,
            };
        }
        return ProgressCopy {
            kicker: "WAITING FOR APPROVAL",
            title: "Waiting for approval",
            subtitle: elevation_wait_subtitle(),
            footnote: FOOT_WAIT,
            tone: ACCENT,
        };
    }
    match status.map(|s| s.state).unwrap_or(JobState::Starting) {
        JobState::Starting => ProgressCopy {
            kicker: "PREPARING",
            title: "Preparing",
            subtitle: "Checking the drive and locking volumes.",
            footnote: FOOT_PREP,
            tone: ACCENT,
        },
        JobState::Preparing => ProgressCopy {
            kicker: "PREPARING",
            title: "Preparing Windows files",
            subtitle: "Extracting and splitting install.wim before writing.",
            footnote: FOOT_PREP,
            tone: ACCENT,
        },
        JobState::Writing => match job.kind {
            JobKind::Restore => ProgressCopy {
                kicker: "WRITING",
                title: "Restoring drive",
                subtitle: "Rebuilding the MBR and FAT32 filesystem.",
                footnote: FOOT_KEEP,
                tone: ACCENT,
            },
            JobKind::WindowsIso => ProgressCopy {
                kicker: "WRITING",
                title: "Building Windows USB",
                subtitle: "Writing the Windows installer files.",
                footnote: FOOT_KEEP,
                tone: ACCENT,
            },
            JobKind::RawFlash => ProgressCopy {
                kicker: "WRITING",
                title: "Writing image",
                subtitle: "Writing the image byte-for-byte.",
                footnote: FOOT_KEEP,
                tone: ACCENT,
            },
        },
        JobState::Verifying => match job.kind {
            JobKind::Restore => ProgressCopy {
                kicker: "VERIFYING",
                title: "Verifying",
                subtitle: "Reading back every rebuilt structure.",
                footnote: FOOT_KEEP,
                tone: ACCENT,
            },
            JobKind::WindowsIso => ProgressCopy {
                kicker: "VERIFYING",
                title: "Verifying",
                subtitle: "Reading back the installer and comparing every byte.",
                footnote: FOOT_KEEP,
                tone: ACCENT,
            },
            JobKind::RawFlash => ProgressCopy {
                kicker: "VERIFYING",
                title: "Verifying",
                subtitle: "Reading back the drive and comparing every byte.",
                footnote: FOOT_KEEP,
                tone: ACCENT,
            },
        },
        _ => ProgressCopy {
            kicker: "FINISHING",
            title: "Finishing",
            subtitle: "Collecting the final report.",
            footnote: FOOT_KEEP,
            tone: ACCENT,
        },
    }
}

fn status_text_line(job: &ActiveJob, status: Option<&JobStatus>, waiting: bool) -> String {
    if waiting {
        return if job.cancel_requested {
            "Cancel requested".to_string()
        } else {
            "Not started".to_string()
        };
    }
    match status.map(|s| s.state) {
        Some(JobState::Verifying) => "Verification in progress".to_string(),
        Some(JobState::Preparing) => "Preparing before write".to_string(),
        _ => "Write in progress".to_string(),
    }
}

fn elevation_wait_subtitle() -> &'static str {
    if cfg!(target_os = "windows") {
        "Approve the Windows UAC prompt to continue."
    } else if cfg!(target_os = "macos") {
        "Enter your password in the macOS prompt to continue."
    } else {
        "Authenticate in the polkit prompt to continue."
    }
}

struct OutcomeCopy {
    success: bool,
    icon: &'static str,
    tone: u32,
    title: String,
    message: String,
    state_line: String,
    footnote: &'static str,
}

fn outcome_copy(finished: &FinishedJob) -> OutcomeCopy {
    let status = &finished.final_status;
    let code = status.error_code.as_deref().unwrap_or("");
    let raw = status
        .message
        .clone()
        .unwrap_or_else(|| "No details were reported.".to_string());
    let is_restore = finished.kind.is_restore();
    let is_windows = finished.kind.is_windows_iso();

    if status.state == JobState::Success {
        let (title, message, footnote) = if is_restore {
            (
                "Drive restored.".to_string(),
                format!(
                    "{} now has a clean FAT32 filesystem. Every written structure was read back and verified.",
                    finished.device.name
                ),
                "Reconnect the drive to see STICKFLASH.",
            )
        } else if is_windows {
            (
                "Windows USB ready.".to_string(),
                format!(
                    "The installer was written to {} and every byte was read back identically.",
                    finished.device.name
                ),
                "Boot the target PC in UEFI mode. Legacy BIOS is not installed.",
            )
        } else {
            (
                "Flash verified.".to_string(),
                format!(
                    "Every byte written to {} was read back and matched the image.",
                    finished.device.name
                ),
                "You can remove the drive now.",
            )
        };
        return OutcomeCopy {
            success: true,
            icon: "✓",
            tone: SUCCESS,
            title,
            message,
            state_line: "Verified".to_string(),
            footnote,
        };
    }

    let (tone, title, state_line, nothing_written) = match code {
        "elevation_cancelled"
        | "permission_denied"
        | "elevation_failed"
        | "helper_missing"
        | "temp_dir_failed" => (
            WARNING,
            "Not started.".to_string(),
            "Administrator approval not granted".to_string(),
            true,
        ),
        "device_missing"
        | "ineligible_device"
        | "unmount_failed"
        | "image_too_large"
        | "empty_image"
        | "invalid_image"
        | "source_on_target"
        | "device_too_small"
        | "iso_too_large"
        | "missing_wim_splitter"
        | "wim_split_failed"
        | "not_windows_iso"
        | "iso_error"
        | "windows_iso_error" => (
            WARNING,
            "Couldn't start.".to_string(),
            match code {
                "missing_wim_splitter" => "wimlib-imagex / DISM not found",
                "device_missing" | "ineligible_device" => "Drive missing or not eligible",
                "device_too_small" => "Drive is too small",
                "iso_too_large" | "image_too_large" => "Not enough space on the drive",
                "unmount_failed" => "Drive is in use",
                "wim_split_failed" => "install.wim split failed",
                _ => "Preflight check failed",
            }
            .to_string(),
            true,
        ),
        "cancelled" => (
            WARNING,
            "Cancelled.".to_string(),
            "Cancelled".to_string(),
            false,
        ),
        "verification_mismatch" => (
            DANGER,
            "Verification failed.".to_string(),
            "Read-back mismatch".to_string(),
            false,
        ),
        "expected_changed" | "source_changed" => (
            DANGER,
            "Source changed.".to_string(),
            "Source changed during the operation".to_string(),
            false,
        ),
        _ => (
            DANGER,
            "Operation failed.".to_string(),
            if code == "helper_exited" {
                "Helper exited without a result".to_string()
            } else {
                "Drive or helper error".to_string()
            },
            false,
        ),
    };

    let mut message = raw.trim().to_string();
    if nothing_written {
        message.push_str(" Nothing was written to the drive.");
    } else if code == "cancelled" {
        if is_restore {
            message.push_str(" Run Restore again to rebuild the drive cleanly.");
        } else {
            message.push_str(" Run it again to finish.");
        }
    } else if matches!(code, "verification_mismatch") && !message.contains("NOT safe") {
        message.push_str(" Do not use this drive.");
    }

    OutcomeCopy {
        success: false,
        icon: if tone == WARNING { "!" } else { "×" },
        tone,
        title,
        message,
        state_line,
        footnote: "",
    }
}
