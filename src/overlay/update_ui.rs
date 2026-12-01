use egui::{Color32, Context, RichText};

use crate::{MessageToRT, overlay::LyricsAppUI, updater::Release};

/// Where the self-update is at, as far as the UI is concerned.
#[derive(Debug, Default)]
pub enum UpdateState {
    #[default]
    Idle,
    /// Found on GitHub, waiting for the user to click Update
    Available(Release),
    /// Downloading and swapping in the new exe
    Installing(Release),
    /// The user closed the notice; the settings panel still offers the update
    Dismissed(Release),
}

impl UpdateState {
    pub fn release(&self) -> Option<&Release> {
        match self {
            Self::Idle => None,
            Self::Available(r) | Self::Installing(r) | Self::Dismissed(r) => Some(r),
        }
    }
}

/// Height the update notice takes at the bottom of the overlay, so the error toast can
/// stack above it instead of on top of it.
pub(super) const UPDATE_NOTICE_HEIGHT: f32 = 44.0;

impl LyricsAppUI {
    pub(super) fn update_notice_visible(&self) -> bool {
        matches!(
            self.update_state,
            UpdateState::Available(_) | UpdateState::Installing(_)
        )
    }

    pub(super) fn start_update(&mut self) {
        let state = std::mem::take(&mut self.update_state);
        self.update_state = match state {
            UpdateState::Available(release) | UpdateState::Dismissed(release) => {
                let _ = self
                    .tx
                    .try_send(MessageToRT::InstallUpdate(release.clone()));
                UpdateState::Installing(release)
            }
            other => other,
        };
    }

    /// "Version x available - Update / Notes / ×" notice along the bottom of the overlay.
    pub(super) fn draw_update_notice(&mut self, ctx: &Context, full_width: f32) {
        if !self.update_notice_visible() {
            return;
        }
        let accent = super::theme_accent(&self.settings_cache);
        let background = self.settings_cache.background_color;
        let text = super::readable_gray(background, 200);
        let max_width = (full_width - 40.0).min(360.0);

        egui::Area::new("update_notice".into())
            .anchor(egui::Align2::CENTER_BOTTOM, egui::vec2(0.0, -14.0))
            .show(ctx, |ui| {
                ui.set_max_width(max_width);
                egui::Frame::new()
                    .fill(Color32::from_rgb(
                        background[0],
                        background[1],
                        background[2],
                    ))
                    .corner_radius(8)
                    .stroke(egui::Stroke::new(1.0f32, accent))
                    .inner_margin(egui::Margin::symmetric(10, 6))
                    .show(ui, |ui| {
                        ui.horizontal(|ui| match &self.update_state {
                            UpdateState::Installing(release) => {
                                ui.spinner();
                                ui.label(
                                    RichText::new(format!("Updating to v{}…", release.version))
                                        .size(12.0)
                                        .color(text),
                                );
                            }
                            UpdateState::Available(release) => {
                                let release = release.clone();
                                ui.label(
                                    RichText::new(format!("v{} is available", release.version))
                                        .size(12.0)
                                        .color(text),
                                );
                                if ui
                                    .button(RichText::new("Update").size(12.0).color(accent))
                                    .on_hover_text(
                                        "Download, verify and restart into the new version",
                                    )
                                    .clicked()
                                {
                                    self.start_update();
                                }
                                if ui
                                    .button(RichText::new("Notes").size(12.0).color(text))
                                    .on_hover_text("Open the release page")
                                    .clicked()
                                {
                                    let _ = webbrowser::open(&release.page_url);
                                }
                                if ui.small_button("×").on_hover_text("Not now").clicked() {
                                    self.update_state = UpdateState::Dismissed(release);
                                }
                            }
                            UpdateState::Idle | UpdateState::Dismissed(_) => {}
                        });
                    });
            });
    }
}
