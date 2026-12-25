use std::{sync::Arc, time::Instant};

use egui::{
    Color32, RichText, Ui,
    epaint::text::{FontInsert, FontPriority, InsertFontFamily},
};
use tokio::sync::mpsc;
use tracing::{debug, trace, warn};

use tokio::sync::RwLock as TokioRwLock;

use crate::{
    MessageToRT, MessageToUI,
    lyrics_fetch::{LyricsRequestInfo, SongWithLyrics},
    now_playing::NowPlaying,
    overlay::resize::handle_resize,
    settings::Settings,
    theming::{self, Theme},
    translation::TranslationRequest,
};
use colors::{is_light, readable_gray, text_on, theme_accent, theme_visuals};
use update_ui::{UPDATE_NOTICE_HEIGHT, UpdateState};

mod colors;
mod lyrics_ui;
mod media_controls_ui;
mod resize;
mod settings_panel;
mod update_ui;

pub struct LyricsAppUI {
    /// Are we currently authenticated with spotify
    is_auth: bool,
    /// Transimitter of communication between the UI and the runtime
    tx: mpsc::Sender<MessageToRT>,
    /// Receiver of communication between the runtimme and the UI
    rx: mpsc::Receiver<MessageToUI>,
    /// If this contains something, we display it so the user knows what's going on
    error_string: Option<String>,
    /// When `error_string` was last set, to auto-dismiss it after a while - see
    /// `draw_error_toast`.
    error_shown_at: Instant,
    /// Whatever's currently playing, from whichever source detected it
    currently_playing: Option<NowPlaying>,

    /// Container for the current song's lyrics
    current_song_with_lyrics: Option<SongWithLyrics>,
    /// Time at which the last spotify request was received
    time_of_last_req: Instant,

    /// The `RWLock` for our setting struct
    settings: Arc<TokioRwLock<Settings>>,
    /// Cached settings to prevent hanging on blocking locks
    settings_cache: Settings,
    /// Is the settings window currenly open
    settings_open: bool,

    /// Low-pass filtered y of each line, updated every frame from the measured layout.
    /// Filtered so a layout change (resize re-wrapping lines, font size change) glides
    /// instead of jumping the scroll position for a frame - see `smooth_layout`.
    line_top_offsets: Vec<f32>,
    /// Low-pass filtered height of the lyrics area, for the same reason.
    smoothed_lyrics_height: Option<f32>,
    /// When the layout filter last ran, to make it frame-rate independent.
    last_layout_smooth: Instant,

    /// Translation-related settings the current translation was requested with, to
    /// re-request when they change - see `refresh_translation_on_settings_change`.
    translation_settings_key: String,

    /// Built-in plus user-defined themes from the `themes/` folder, loaded at startup and
    /// on Settings > Theme > Reload
    themes: Vec<Theme>,
    /// Name typed into Settings > Theme > "Save as theme"
    theme_name_input: String,

    /// When we last wrote window position/size to disk, to avoid hammering it while
    /// the window is actively being dragged or resized.
    last_window_save: Instant,
    /// Last window (position, size) observed from `egui`, updated every frame
    /// regardless of the save throttle - `on_exit` flushes whatever's here last.
    last_known_window_rect: Option<([f32; 2], [f32; 2])>,

    /// Self-update progress, see `update_ui`
    update_state: UpdateState,
    /// Result of the last "Check now" in settings, shown next to the button
    update_status: Option<String>,
    /// An update was installed: start the new exe once this one has closed
    restart_on_exit: bool,

    /// Starting the sync lab / "align recorded songs", see `sync_lab`
    sync_lab: SyncLabUiState,
}

#[derive(Default)]
struct SyncLabUiState {
    /// A start is in progress, so its buttons are disabled
    busy: bool,
    /// How the last start went, shown in settings
    status: Option<String>,
}

impl LyricsAppUI {
    pub fn new(
        cc: &eframe::CreationContext<'_>,
        tx: mpsc::Sender<MessageToRT>,
        rx: mpsc::Receiver<MessageToUI>,
        settings: &Arc<TokioRwLock<Settings>>,
    ) -> Self {
        install_cjk_fallback_font(&cc.egui_ctx);

        Self {
            is_auth: false,
            tx,
            rx,
            currently_playing: None,
            error_string: None,
            error_shown_at: Instant::now(),
            time_of_last_req: Instant::now(),
            current_song_with_lyrics: None,
            settings: settings.clone(),
            settings_cache: settings.blocking_read().clone(),
            settings_open: false,
            line_top_offsets: vec![],
            smoothed_lyrics_height: None,
            last_layout_smooth: Instant::now(),
            translation_settings_key: String::new(),
            themes: theming::load_themes(),
            theme_name_input: String::new(),
            last_window_save: Instant::now(),
            last_known_window_rect: None,
            update_state: UpdateState::Idle,
            update_status: None,
            restart_on_exit: false,
            sync_lab: SyncLabUiState::default(),
        }
    }

    fn message_loop(&mut self) {
        while let Ok(message) = self.rx.try_recv() {
            match message {
                MessageToUI::AuthenticationStateUpdate(new_state) => {
                    let was_authenticated = self.is_auth;
                    self.is_auth = new_state;
                    if !new_state && was_authenticated {
                        // Only clear on the true->false transition, not every repeat of
                        // an already-false state: invalidate() itself re-sends this same
                        // message, and re-triggering here would ping-pong forever.
                        self.show_error("Spotify session expired, please reconnect".into());
                        let _ = self.tx.try_send(MessageToRT::InvalidateToken);
                    }
                }
                MessageToUI::CurrentlyPlaying(data) => {
                    let same_track = self
                        .currently_playing
                        .as_ref()
                        .is_some_and(|s| s.is_same_track(&data));

                    self.time_of_last_req = data.measured_at;

                    if !same_track {
                        let request = LyricsRequestInfo::from_now_playing(&data);
                        self.line_top_offsets.clear();
                        if self.tx.try_send(MessageToRT::GetLyrics(request)).is_err() {
                            // The runtime is swamped: forget the track, so the next
                            // reading counts as a track change and asks again
                            self.currently_playing = None;
                            continue;
                        }
                    }
                    self.currently_playing = Some(data);
                }
                MessageToUI::DisplayError(err) => self.show_error(err),
                MessageToUI::GotLyrics(song) => {
                    trace!("Received SongWithLyrics!: {:?}", song);
                    self.current_song_with_lyrics = Some(song);
                    self.request_translation();
                }
                MessageToUI::GotTranslation {
                    track_identifier,
                    translation,
                } => {
                    // Drop responses for a previous song, or for a since-changed target
                    if translation.target_lang == self.settings_cache.translation_target
                        && let Some(song) = self
                            .current_song_with_lyrics
                            .as_mut()
                            .filter(|s| s.track_identifier == track_identifier)
                    {
                        song.translation = Some(translation);
                    }
                }
                MessageToUI::NotCurrentlyPlaying(reason) => {
                    trace!("Not currently playing: {reason}");
                    self.currently_playing = None;
                    self.current_song_with_lyrics = None;
                }
                MessageToUI::UpdateAvailable(release) => {
                    self.update_status = Some(format!("v{} is available", release.version));
                    // Don't knock the notice back out of "Installing" on a repeat check
                    if !matches!(self.update_state, UpdateState::Installing(_)) {
                        self.update_state = UpdateState::Available(release);
                    }
                }
                MessageToUI::UpToDate => {
                    self.update_status = Some("You're on the latest version".into());
                }
                MessageToUI::UpdateInstalled => {
                    self.restart_on_exit = true;
                }
                MessageToUI::UpdateFailed(err) => {
                    if let UpdateState::Installing(release) = std::mem::take(&mut self.update_state)
                    {
                        self.update_state = UpdateState::Available(release);
                    }
                    self.update_status = Some("Update failed".into());
                    self.show_error(format!("Update failed: {err}"));
                }
                MessageToUI::SyncLabStatus { text, done } => {
                    if done {
                        self.sync_lab.busy = false;
                    }
                    self.sync_lab.status = Some(text);
                }
                MessageToUI::RateLimitsExceeded => {
                    self.show_error("Rate limits exceeded!".to_string());
                }
            }
        }
    }

    /// Asks the runtime to translate the current song's lyrics, if translation is on.
    /// Whether it actually gets translated (language filter etc.) is up to the runtime.
    fn request_translation(&self) {
        if !self.settings_cache.translation_enabled {
            return;
        }
        let Some(song) = &self.current_song_with_lyrics else {
            return;
        };
        let lines = if song.lyrics.synced_lyrics.is_empty() {
            song.lyrics.plain_lyrics.clone()
        } else {
            song.lyrics
                .synced_lyrics
                .iter()
                .map(|l| l.text.clone())
                .collect()
        };
        let _ = self.tx.try_send(MessageToRT::TranslateLyrics(TranslationRequest {
            track_identifier: song.track_identifier.clone(),
            lines,
        }));
    }

    /// Drops the current translation and requests a fresh one whenever a setting that
    /// affects it changes, so e.g. picking another target language applies right away.
    fn refresh_translation_on_settings_change(&mut self) {
        let s = &self.settings_cache;
        let key = format!(
            "{}|{}|{:?}|{:?}",
            s.translation_enabled, s.translation_target, s.translation_filter, s.translation_languages
        );
        if key == self.translation_settings_key {
            return;
        }
        self.translation_settings_key = key;
        if let Some(song) = self.current_song_with_lyrics.as_mut() {
            song.translation = None;
        }
        self.request_translation();
    }

    /// Sets the error toast's message and (re)starts its auto-dismiss timer.
    fn show_error(&mut self, message: String) {
        self.error_string = Some(message);
        self.error_shown_at = Instant::now();
    }

    /// Auto-dismissing toast for the last error, floating over the lyrics rather than
    /// reserving a fixed-height strip - a long Debug-formatted error (auth failures,
    /// reqwest errors) used to overflow that strip instead of wrapping.
    fn draw_error_toast(&mut self, ctx: &egui::Context, full_width: f32) {
        const AUTO_DISMISS: std::time::Duration = std::time::Duration::from_secs(6);
        const ALERT: Color32 = Color32::from_rgb(230, 90, 90);
        const ALERT_TEXT: Color32 = Color32::from_rgb(255, 150, 150);

        let Some(err) = self.error_string.clone() else {
            return;
        };
        if self.error_shown_at.elapsed() > AUTO_DISMISS {
            self.error_string = None;
            return;
        }

        let background = self.settings_cache.background_color;
        let max_width = (full_width - 40.0).min(360.0);
        let bottom_offset = if self.update_notice_visible() {
            -14.0 - UPDATE_NOTICE_HEIGHT
        } else {
            -14.0
        };
        egui::Area::new("error_toast".into())
            .anchor(egui::Align2::CENTER_BOTTOM, egui::vec2(0.0, bottom_offset))
            .show(ctx, |ui| {
                ui.set_max_width(max_width);
                egui::Frame::new()
                    .fill(Color32::from_rgb(background[0], background[1], background[2]))
                    .corner_radius(8)
                    .stroke(egui::Stroke::new(1.0f32, ALERT))
                    .inner_margin(egui::Margin::symmetric(10, 8))
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.label(
                                RichText::new("⚠ Error")
                                    .size(11.0)
                                    .color(ALERT)
                                    .strong(),
                            );
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    if ui.small_button("×").clicked() {
                                        self.error_string = None;
                                    }
                                },
                            );
                        });
                        ui.add_space(2.0);
                        ui.add(
                            egui::Label::new(RichText::new(&err).size(12.0).color(ALERT_TEXT))
                                .wrap(),
                        );
                    });
            });
    }

    /// Minimize/close buttons, and the settings gear + its viewport.
    fn draw_window_controls(&mut self, ctx: &egui::Context, full_width: f32) {
        // When enabled, the minimize/settings/close buttons only render while the
        // pointer is somewhere over the window, keeping the overlay fully minimal at rest.
        let show_window_controls = !self.settings_cache.window_controls_on_hover
            || ctx.input(|i| i.pointer.hover_pos()).is_some();

        if show_window_controls {
            // Exit button
            egui::Area::new("exit".into())
                .fixed_pos(egui::pos2(full_width - 25., 10.))
                .show(ctx, |ui| {
                    let label = "X";
                    if ui
                        .add(
                            egui::Button::new(
                                RichText::new(label)
                                    .size(14.0)
                                    .color(theme_accent(&self.settings_cache)),
                            )
                            .frame(true)
                            .frame_when_inactive(false),
                        )
                        .clicked()
                    {
                        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                    }
                });

            // Minimize button
            egui::Area::new("minimize".into())
                .fixed_pos(egui::pos2(full_width - 45., 10.))
                .show(ctx, |ui| {
                    if ui
                        .add(
                            egui::Button::new(
                                RichText::new("─")
                                    .size(14.0)
                                    .color(theme_accent(&self.settings_cache)),
                            )
                            .frame(true)
                            .frame_when_inactive(false),
                        )
                        .clicked()
                    {
                        ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(true));
                    }
                });
        }

        // Always shown (not gated on hover): once settings is open, its own viewport
        // needs to be serviced every frame regardless of whether the gear button that
        // toggles it is currently visible. The gear button itself still respects
        // `show_window_controls`.
        egui::Area::new("settings_overlay".into())
            .fixed_pos(egui::pos2(full_width - 65., 10.))
            .show(ctx, |ui| {
                self.settings_ui(ui, ctx, show_window_controls);
            });
    }

    /// Remembers the window's current position/size (in-memory only) so it reopens where
    /// it was left, then opportunistically flushes it to disk. Flushes are throttled so
    /// dragging/resizing doesn't hammer disk I/O; `on_exit` does one final unthrottled
    /// flush of whatever was last observed here, to catch the very last change.
    fn persist_window_geometry(&mut self, ctx: &egui::Context) {
        let minimized = ctx.input(|i| i.viewport().minimized).unwrap_or(false);
        if minimized {
            return;
        }
        let Some(rect) = ctx.input(|i| i.viewport().inner_rect) else {
            return;
        };
        self.last_known_window_rect = Some(([rect.min.x, rect.min.y], [rect.width(), rect.height()]));

        if self.last_window_save.elapsed() < std::time::Duration::from_millis(500) {
            return;
        }
        self.flush_window_geometry(false);
    }

    /// Below the OS/compositor's own jitter in reported window rects (observed: a
    /// perfectly still window's `inner_rect` still drifts by fractions of a point
    /// frame-to-frame) - without this tolerance in `flush_window_geometry`, an exact
    /// comparison never settles and re-saves on every throttle tick forever, even at rest.
    const GEOMETRY_EPSILON: f32 = 1.0;

    /// Writes `last_known_window_rect` to settings and disk, if it differs from what's
    /// already cached beyond `GEOMETRY_EPSILON`. Uses a non-blocking write so a normal
    /// per-frame flush never stalls the render thread; `on_exit` sets `blocking` since
    /// it's a one-shot call where losing the final position would be worse than a brief
    /// stall.
    fn flush_window_geometry(&mut self, blocking: bool) {
        let Some((pos, size)) = self.last_known_window_rect else {
            return;
        };
        let unchanged = self.settings_cache.window_pos.is_some_and(|cached| {
            (cached[0] - pos[0]).abs() < Self::GEOMETRY_EPSILON
                && (cached[1] - pos[1]).abs() < Self::GEOMETRY_EPSILON
        }) && (self.settings_cache.window_size[0] - size[0]).abs() < Self::GEOMETRY_EPSILON
            && (self.settings_cache.window_size[1] - size[1]).abs() < Self::GEOMETRY_EPSILON;
        if unchanged {
            return;
        }

        let mut settings = if blocking {
            self.settings.blocking_write()
        } else {
            let Ok(settings) = self.settings.try_write() else {
                return;
            };
            settings
        };
        settings.window_pos = Some(pos);
        settings.window_size = size;
        let _ = settings.save();
        self.settings_cache.window_pos = Some(pos);
        self.settings_cache.window_size = size;
        drop(settings);
        self.last_window_save = Instant::now();
    }
}

impl LyricsAppUI {
    /// Draws every frame while something on screen is moving, and otherwise only often
    /// enough to pick up messages from the runtime (a new track, playback resuming), so
    /// an idle or paused overlay doesn't keep the GPU busy at the monitor's refresh rate.
    fn schedule_repaint(&self, ctx: &egui::Context) {
        const IDLE_INTERVAL: std::time::Duration = std::time::Duration::from_millis(100);

        let playing = self
            .currently_playing
            .as_ref()
            .is_some_and(|playing| playing.is_playing);
        // Hovering covers dragging and resizing, which the layout smoothing animates
        let hovered = ctx.input(|i| i.pointer.hover_pos()).is_some();
        let animating = playing
            || hovered
            || self.settings_open
            || self.error_string.is_some()
            || matches!(self.update_state, UpdateState::Installing(_));
        if animating {
            ctx.request_repaint();
        } else {
            ctx.request_repaint_after(IDLE_INTERVAL);
        }
    }
}

impl eframe::App for LyricsAppUI {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.schedule_repaint(ctx);

        let accent = theme_accent(&self.settings_cache);
        ctx.set_visuals(egui::Visuals {
            panel_fill: Color32::TRANSPARENT,
            window_fill: Color32::TRANSPARENT,
            ..theme_visuals(self.settings_cache.background_color, accent)
        });

        handle_resize(ctx, 6.0f32);

        let full_width = ctx.available_rect().width();

        // Stop font from being shifted for font alignment
        ctx.tessellation_options_mut(|opts| {
            opts.round_text_to_pixels = false;
        });

        // Cache settings if not locked.
        if let Ok(s) = self.settings.try_read() {
            self.settings_cache = s.clone();
        }

        self.persist_window_geometry(ctx);

        self.message_loop();
        if self.restart_on_exit {
            // `on_exit` starts the new version once this one has shut down
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }

        self.refresh_translation_on_settings_change();

        self.draw_window_controls(ctx, full_width);

        // Transparent outer frame, we use this for allowing dragging and resizing
        let frame = egui::Frame::new()
            .fill(Color32::from_rgba_unmultiplied(0, 0, 0, 0))
            .inner_margin(egui::Margin::symmetric(24, 16));

        egui::CentralPanel::default()
            .frame(egui::Frame::NONE)
            .show(ctx, |ui| {
                // Allow dragging
                let drag_response =
                    ui.interact(ui.clip_rect(), ui.id().with("drag"), egui::Sense::drag());
                if drag_response.dragged() {
                    ctx.send_viewport_cmd(egui::ViewportCommand::StartDrag);
                }

                // Render stuff :)
                frame.show(ui, |ui: &mut Ui| {
                    // Works with no setup via SMTC - Spotify connection (see Settings)
                    // is optional, only needed for Spotify's own bonus lyrics source.
                    self.display_lyrics(ui);
                });
            });

        self.media_controls_ui(ctx);

        self.draw_update_notice(ctx, full_width);
        self.draw_error_toast(ctx, full_width);
    }

    fn clear_color(&self, _visuals: &egui::Visuals) -> [f32; 4] {
        let [r, g, b] = self.settings_cache.background_color;
        [
            f32::from(r) / 255.0,
            f32::from(g) / 255.0,
            f32::from(b) / 255.0,
            self.settings_cache.opacity,
        ]
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.flush_window_geometry(true);
        if self.restart_on_exit {
            crate::updater::relaunch();
        }
    }
}

/// egui's built-in font only covers Latin/Cyrillic, so Japanese/Korean (and most other
/// non-Latin) song titles and lyrics render blank without this. Rather than bundle
/// multi-megabyte font files with the app, fall back to fonts Windows already ships.
/// Japanese and Korean are installed as separate fallback fonts (not just one candidate
/// list) since Yu Gothic doesn't cover Hangul and Malgun Gothic doesn't cover kana.
fn install_cjk_fallback_font(ctx: &egui::Context) {
    install_fallback_font(
        ctx,
        "cjk_fallback_ja",
        &[
            r"C:\Windows\Fonts\YuGothR.ttc",
            r"C:\Windows\Fonts\msgothic.ttc",
        ],
    );
    install_fallback_font(ctx, "cjk_fallback_ko", &[r"C:\Windows\Fonts\malgun.ttf"]);
}

/// Tries each candidate path in order and installs the first one found as a fallback
/// font under `name`. Candidates are alternatives for the same script (e.g. a modern
/// font and an older one), not additional scripts - call this once per script.
fn install_fallback_font(ctx: &egui::Context, name: &str, candidates: &[&str]) {
    for path in candidates {
        match std::fs::read(path) {
            Ok(bytes) => {
                ctx.add_font(FontInsert::new(
                    name,
                    egui::FontData::from_owned(bytes),
                    vec![InsertFontFamily {
                        family: egui::FontFamily::Proportional,
                        priority: FontPriority::Lowest,
                    }],
                ));
                debug!("Loaded fallback font '{name}' from {path}");
                return;
            }
            Err(e) => trace!("Fallback font '{name}' not found at {path}: {e}"),
        }
    }
    warn!("No fallback font found for '{name}'; some text may not render");
}

