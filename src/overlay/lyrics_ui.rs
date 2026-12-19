use std::time::Instant;

use egui::{
    Align, Color32, FontId, Label, Layout, Rect, RichText, ScrollArea, Sense, TextFormat, Ui, Vec2,
    text::LayoutJob,
};

use crate::{
    lyrics_fetch::SongWithLyrics,
    lyrics_parser::{LyricLine, LyricPosition, LyricSegment},
    overlay::LyricsAppUI,
    settings::{EasingModes, ProgressBarPosition, TranslationDisplay},
    translation::language_name,
};
fn ease_in_out(t: f32, mode: EasingModes) -> f32 {
    match mode {
        EasingModes::Cubic => t * t * (3.0 - 2.0 * t),
        EasingModes::Linear => t,
    }
}

#[allow(clippy::cast_possible_truncation)]
#[allow(clippy::cast_possible_wrap)]
#[allow(clippy::cast_precision_loss)]
#[allow(clippy::cast_sign_loss)]
impl LyricsAppUI {
    pub(super) fn display_lyrics(&mut self, ui: &mut Ui) {
        // Do we have lyrics
        let Some(song) = &self.current_song_with_lyrics else {
            self.waiting_for_lyrics(ui);
            return;
        };

        // Make sure it's not the previous song's lyrics
        if Some(song.track_name.clone())
            != self.currently_playing.as_ref().map(|p| p.track_title.clone())
        {
            self.waiting_for_lyrics(ui);
            return;
        }

        draw_song_header(
            ui,
            song,
            super::theme_accent(&self.settings_cache),
            self.title_max_width(ui),
        );

        if song.lyrics.synced_lyrics.is_empty() {
            if song.lyrics.plain_lyrics.is_empty() {
                self.waiting_for_lyrics(ui);
            } else {
                self.draw_plain_lyrics(ui, &song.lyrics.plain_lyrics, translated_lines(song));
            }
            return;
        }

        let current_ms = self.current_playback_ms();
        let synced_lyrics = &song.lyrics.synced_lyrics;
        let song_end_ms = (song.duration_sec * 1000.) as i64;
        // No duration known (some apps don't report one): no progress to show
        let song_progress = if song_end_ms > 0 {
            current_ms as f32 / song_end_ms as f32
        } else {
            0.0
        };

        let position = song
            .lyrics
            .find_current_index(current_ms.try_into().unwrap());
        let (t0, t1, current_index) = line_bounds(position, synced_lyrics, song_end_ms);
        let (raw_progress, target_line) =
            self.compute_target_line(position, current_ms, t0, t1, current_index);

        let smoothing = layout_smoothing_factor(&mut self.last_layout_smooth);
        let available_height = smoothed_height(
            &mut self.smoothed_lyrics_height,
            ui.available_height(),
            smoothing,
        );
        let (scroll_y, center_bias) = self.compute_scroll_offset(target_line, available_height);

        let new_offsets = self.draw_lyric_lines(
            ui,
            synced_lyrics,
            translated_lines(song),
            scroll_y,
            center_bias,
            target_line,
            current_index,
            current_ms,
            raw_progress,
            song_progress,
        );
        smooth_line_offsets(&mut self.line_top_offsets, new_offsets, smoothing);

        if self.settings_cache.line_progress_bar_position == ProgressBarPosition::Bottom {
            let background = self.settings_cache.background_color;
            draw_progress_bar(ui, background, raw_progress, ui.available_width());
        }
        if self.settings_cache.song_progress_bar_position == ProgressBarPosition::Bottom {
            let background = self.settings_cache.background_color;
            draw_progress_bar(ui, background, song_progress, ui.available_width());
        }
    }

    /// Max width available for the song title before it would run into the media
    /// controls, if they're currently shown in the top row and would otherwise collide
    /// with a long title. `None` means no cutoff is needed.
    fn title_max_width(&self, ui: &Ui) -> Option<f32> {
        const GAP: f32 = 8.0;
        let controls_x = self.top_controls_start_x(ui.ctx())?;
        Some((controls_x - ui.cursor().left() - GAP).max(40.0))
    }

    /// Estimated current playback position, extrapolated from the last poll response.
    fn current_playback_ms(&self) -> u128 {
        let Some(playing) = self.currently_playing.as_ref() else {
            return 0;
        };
        let elapsed = if playing.is_playing {
            self.time_of_last_req.elapsed().as_millis()
        } else {
            0
        };
        playing.progress_ms as u128 + elapsed
    }

    /// Where the scroll/color transition should be, and how far through the
    /// current line's own progress bar we are.
    fn compute_target_line(
        &self,
        position: LyricPosition,
        current_ms: u128,
        t0: i64,
        t1: i64,
        current_index: usize,
    ) -> (f32, f32) {
        let raw_progress = if t1 - t0 > 0 {
            ((current_ms as i64 - t0) as f32 / (t1 - t0) as f32).clamp(0.0, 1.0)
        } else {
            0.0
        };

        // Snap into place over `line_transition_ms`, then hold, rather than
        // smearing the transition across the whole (possibly long) gap to the next line.
        let transition_progress = {
            let span = (t1 - t0)
                .min(self.settings_cache.line_transition_ms as i64)
                .max(1);
            ((current_ms as i64 - t0) as f32 / span as f32).clamp(0.0, 1.0)
        };

        let target_line = if self.settings_cache.scroll_smoothly {
            match position {
                // Nothing to transition from yet, hold off-screen until the first line's
                // own transition (handled below) eases it into view.
                LyricPosition::BeforeStart => -1.0,
                _ => {
                    current_index as f32 - 1.0
                        + ease_in_out(transition_progress, self.settings_cache.ease_position)
                }
            }
        } else {
            current_index as f32
        };

        (raw_progress, target_line)
    }

    /// Vertical scroll offset that centers `target_line`, plus the bias used to
    /// keep the current line just above dead-center.
    fn compute_scroll_offset(&self, target_line: f32, available_height: f32) -> (f32, f32) {
        // 0 is bottom, 0.25 is almost off screen, 0.25*0.5 is just above center.
        let center_bias = available_height * 0.25 * 0.5;

        let line_floor = target_line.floor() as usize;
        let line_frac = target_line.fract();
        let y_floor = self
            .line_top_offsets
            .get(line_floor)
            .copied()
            .unwrap_or_else(|| self.line_top_offsets.last().copied().unwrap_or(0.0));
        let y_ceil = self
            .line_top_offsets
            .get(line_floor + 1)
            .copied()
            .unwrap_or(y_floor);

        // Interpolate between the two neighbouring line positions.
        let y_exact = y_floor + (y_ceil - y_floor) * line_frac;
        let scroll_y = (y_exact - center_bias).max(0.0);

        (scroll_y, center_bias)
    }

    /// Draws the scrolling lyric lines and returns each line's measured top offset,
    /// to be cached for next frame's scroll-position interpolation.
    #[allow(clippy::too_many_arguments)]
    fn draw_lyric_lines(
        &self,
        ui: &mut Ui,
        synced_lyrics: &[LyricLine],
        translation: Option<&[String]>,
        scroll_y: f32,
        center_bias: f32,
        target_line: f32,
        current_index: usize,
        current_ms: u128,
        raw_progress: f32,
        song_progress: f32,
    ) -> Vec<f32> {
        let mut new_offsets: Vec<f32> = Vec::with_capacity(synced_lyrics.len());
        ScrollArea::vertical()
            .id_salt("lyrics_scroll")
            .scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::AlwaysHidden)
            .vertical_scroll_offset(scroll_y)
            .auto_shrink([false, false])
            .show(ui, |ui| {
                ui.add_space(center_bias);

                ui.with_layout(Layout::top_down(Align::Center), |ui| {
                    for (i, line) in synced_lyrics.iter().enumerate() {
                        let top_y = ui.cursor().top() - ui.min_rect().top() - center_bias;
                        new_offsets.push(top_y);

                        let dist = (i as f32 - target_line).abs();
                        let alpha_f = 0.20 + 0.80 * (1.0 - (dist / 3.5).clamp(0.0, 1.0)).powi(2);
                        let alpha = (alpha_f * 255.0) as u8;

                        let signed = i as f32 - target_line;
                        let past_color = self.settings_cache.past_line_color;
                        let current_color = self.settings_cache.current_line_color;
                        let future_color = self.settings_cache.future_line_color;

                        let (r, g, b) = if signed < 0.0 {
                            let t = ease_in_out((-signed).min(1.0), self.settings_cache.ease_color);
                            lerp_color(current_color, past_color, t)
                        } else {
                            let t = ease_in_out(signed.min(1.0), self.settings_cache.ease_color);
                            lerp_color(current_color, future_color, t)
                        };

                        let color = Color32::from_rgba_unmultiplied(r, g, b, alpha);
                        let translated = translation_for(translation, i);
                        let replace = self.settings_cache.translation_display
                            == TranslationDisplay::ReplaceOriginal;
                        let karaoke = (i == current_index
                            && self.settings_cache.karaoke_highlight
                            && !(replace && translated.is_some()))
                        .then(|| line.sung_chars(current_ms.try_into().unwrap_or(usize::MAX)))
                        .flatten();
                        let label_resp = if let Some(sung) = karaoke {
                            let unsung = {
                                let f = self.settings_cache.future_line_color;
                                Color32::from_rgba_unmultiplied(
                                    f[0],
                                    f[1],
                                    f[2],
                                    (f32::from(alpha) * KARAOKE_UNSUNG_ALPHA) as u8,
                                )
                            };
                            ui.label(karaoke_job(
                                &line.segments,
                                sung,
                                self.settings_cache.font_size,
                                color,
                                unsung,
                            ))
                        } else {
                            ui.label(
                                RichText::new(
                                    translated.filter(|_| replace).unwrap_or(&line.text),
                                )
                                .size(self.settings_cache.font_size)
                                .color(color)
                                .strong(),
                            )
                        };
                        if let Some(translated) = translated.filter(|_| !replace) {
                            let dimmed = Color32::from_rgba_unmultiplied(
                                r,
                                g,
                                b,
                                (f32::from(alpha) * 0.75) as u8,
                            );
                            ui.label(
                                RichText::new(translated)
                                    .size(self.settings_cache.font_size * TRANSLATION_SCALE)
                                    .color(dimmed),
                            );
                        }

                        if i == current_index {
                            let bar_width = label_resp.rect.width();
                            if self.settings_cache.line_progress_bar_position
                                == ProgressBarPosition::BelowCurrentLine
                            {
                                ui.add_space(2.0);
                                draw_progress_bar(ui, self.settings_cache.background_color, raw_progress, bar_width);
                                ui.add_space(2.0);
                            }
                            if self.settings_cache.song_progress_bar_position
                                == ProgressBarPosition::BelowCurrentLine
                            {
                                ui.add_space(2.0);
                                draw_progress_bar(ui, self.settings_cache.background_color, song_progress, bar_width);
                                ui.add_space(2.0);
                            }
                        }

                        ui.add_space(self.settings_cache.line_spacing);
                    }
                });
            });

        new_offsets
    }

    fn waiting_for_lyrics(&mut self, ui: &mut Ui) {
        let background = self.settings_cache.background_color;
        let Some(playing) = &self.currently_playing else {
            Self::nothing_playing(ui, background);
            return;
        };

        let max_width = self.title_max_width(ui);
        ui.vertical_centered(|ui| {
            if !playing.track_title.is_empty() {
                let text = RichText::new(format!("♫  {}", playing.track_title))
                    .size(18.0)
                    .color(super::readable_gray(background, 180));
                draw_truncatable_label(ui, text, max_width);
            }
            ui.label(
                RichText::new("Loading lyrics…")
                    .size(14.0)
                    .color(super::readable_gray(background, 100)),
            );
        });
    }

    fn nothing_playing(ui: &mut Ui, background: [u8; 3]) {
        ui.vertical_centered(|ui| {
            ui.add_space((ui.available_height() / 2.0 - 24.0).max(0.0));
            ui.label(
                RichText::new("♫")
                    .size(26.0)
                    .color(super::readable_gray(background, 70)),
            );
            ui.add_space(4.0);
            ui.label(
                RichText::new("Nothing playing")
                    .size(14.0)
                    .color(super::readable_gray(background, 110)),
            );
        });
    }

    /// No line-level timing is available for this song, so just show the full text and
    /// let the user scroll manually instead of pretending we can track their position.
    fn draw_plain_lyrics(&self, ui: &mut Ui, lines: &[String], translation: Option<&[String]>) {
        let background = self.settings_cache.background_color;
        ui.label(
            RichText::new("Lyrics aren't synced to playback")
                .size(11.0)
                .color(super::readable_gray(background, 120)),
        );
        ui.add_space(4.0);

        ScrollArea::vertical()
            .id_salt("plain_lyrics_scroll")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                ui.with_layout(Layout::top_down(Align::Center), |ui| {
                    for (i, line) in lines.iter().enumerate() {
                        let translated = translation_for(translation, i);
                        let replace = self.settings_cache.translation_display
                            == TranslationDisplay::ReplaceOriginal;
                        ui.label(
                            RichText::new(translated.filter(|_| replace).unwrap_or(line))
                                .size(self.settings_cache.font_size)
                                .color(super::readable_gray(background, 210)),
                        );
                        if let Some(translated) = translated.filter(|_| !replace) {
                            ui.label(
                                RichText::new(translated)
                                    .size(self.settings_cache.font_size * TRANSLATION_SCALE)
                                    .color(super::readable_gray(background, 150)),
                            );
                        }
                        ui.add_space(self.settings_cache.line_spacing);
                    }
                });
            });
    }
}

/// Time constant of the layout low-pass filter: a layout change is ~63% applied after
/// this long and ~95% after three times this. Short enough to still feel responsive
/// to a font size change, long enough to swallow single-frame jumps while resizing.
const LAYOUT_SMOOTHING_SECS: f32 = 0.08;

/// Blend factor for this frame's layout low-pass filter, from the time since the last
/// frame, so the filter's time constant is the same at any frame rate.
fn layout_smoothing_factor(last: &mut Instant) -> f32 {
    let now = Instant::now();
    // Clamp so a long pause (window hidden, nothing playing) can't make the first
    // frame back look like it should still be gliding from ancient values.
    let dt = now.duration_since(*last).as_secs_f32().min(0.25);
    *last = now;
    1.0 - (-dt / LAYOUT_SMOOTHING_SECS).exp()
}

/// Low-pass filters the lyrics area height, so vertical resizing doesn't jerk the
/// center line around.
fn smoothed_height(smoothed: &mut Option<f32>, measured: f32, smoothing: f32) -> f32 {
    let height = match *smoothed {
        Some(prev) => low_pass(prev, measured, smoothing),
        None => measured,
    };
    *smoothed = Some(height);
    height
}

/// Low-pass filters this frame's measured line offsets into `smoothed`.
///
/// Resizing re-wraps lines, which shifts every offset below the change at once;
/// using those raw values made the scroll position jump for a frame and then settle,
/// which shows up as blinking while dragging the window edge. A different line count
/// means a different song or layout entirely, so that snaps instead of gliding.
fn smooth_line_offsets(smoothed: &mut Vec<f32>, measured: Vec<f32>, smoothing: f32) {
    if smoothed.len() != measured.len() {
        *smoothed = measured;
        return;
    }
    for (current, target) in smoothed.iter_mut().zip(measured) {
        *current = low_pass(*current, target, smoothing);
    }
}

/// Moves `current` towards `target` by fraction `t`, snapping once within a hair so
/// the filter settles instead of creeping by sub-pixel amounts forever.
fn low_pass(current: f32, target: f32, t: f32) -> f32 {
    let next = current + (target - current) * t;
    if (target - next).abs() < 0.05 {
        target
    } else {
        next
    }
}

/// Font size of a translated line relative to the original line above it
const TRANSLATION_SCALE: f32 = 0.7;

/// The current song's translated lines, if it has been translated.
fn translated_lines(song: &SongWithLyrics) -> Option<&[String]> {
    song.translation.as_ref().map(|t| t.lines.as_slice())
}

/// Translation of line `i`, if there's one worth showing.
fn translation_for(translation: Option<&[String]>, i: usize) -> Option<&str> {
    translation?
        .get(i)
        .map(String::as_str)
        .filter(|t| !t.is_empty())
}

fn draw_song_header(ui: &mut Ui, song: &SongWithLyrics, accent: Color32, max_width: Option<f32>) {
    let translated_from = song
        .translation
        .as_ref()
        .map(|t| format!("  ·  translated from {}", language_name(&t.source_lang)))
        .unwrap_or_default();
    let text = RichText::new(format!(
        "♫ {} - {}{translated_from}",
        song.artist_name, song.track_name
    ))
        .size(11.0)
        .color(accent);
    draw_truncatable_label(ui, text, max_width);
}

/// Draws a single-line label, ellipsizing it to `max_width` (in the current ui's
/// coordinate space) if given - used to keep the song title from running under the
/// media controls when they're shown in the top row.
fn draw_truncatable_label(ui: &mut Ui, text: RichText, max_width: Option<f32>) {
    match max_width {
        Some(width) => {
            ui.scope(|ui| {
                ui.set_max_width(width);
                ui.add(Label::new(text).truncate());
            });
        }
        None => {
            ui.label(text);
        }
    }
}

/// Start/end time (ms) of the line `position` refers to, and its line index.
#[allow(clippy::cast_possible_wrap)]
fn line_bounds(
    position: LyricPosition,
    synced_lyrics: &[LyricLine],
    song_end_ms: i64,
) -> (i64, i64, usize) {
    match position {
        LyricPosition::BeforeStart => (
            0,
            synced_lyrics
                .first()
                .map_or(song_end_ms, |l| l.time_ms as i64),
            0,
        ),
        LyricPosition::Line(n) => (
            synced_lyrics[n].time_ms as i64,
            synced_lyrics
                .get(n + 1)
                .map_or(song_end_ms, |l| l.time_ms as i64),
            n,
        ),
        LyricPosition::AfterEnd(n) => (synced_lyrics[n - 1].time_ms as i64, song_end_ms, n),
    }
}

/// How visible the not-yet-sung part of the current line is, relative to the sung part.
const KARAOKE_UNSUNG_ALPHA: f32 = 0.45;

/// The current line with the first `sung_chars` characters in `sung` and the rest in
/// `unsung`, fading across the character being sung so the fill sweeps smoothly.
#[allow(clippy::cast_precision_loss)]
fn karaoke_job(
    segments: &[LyricSegment],
    sung_chars: f32,
    font_size: f32,
    sung: Color32,
    unsung: Color32,
) -> LayoutJob {
    let mut job = LayoutJob::default();
    let format = |color| TextFormat {
        font_id: FontId::proportional(font_size),
        color,
        ..Default::default()
    };
    let mut buf = [0u8; 4];
    let mut char_index = 0.0;
    for ch in segments.iter().flat_map(|s| s.text.chars()) {
        let t = (sung_chars - char_index).clamp(0.0, 1.0);
        job.append(ch.encode_utf8(&mut buf), 0.0, format(unsung.lerp_to_gamma(sung, t)));
        char_index += 1.0;
    }
    job
}

/// Helper for nearly lerping between two colors
#[allow(clippy::cast_possible_truncation)]
#[allow(clippy::cast_sign_loss)]
fn lerp_color(a: [u8; 3], b: [u8; 3], t: f32) -> (u8, u8, u8) {
    let l = |a: u8, b: u8| (f32::from(a) + (f32::from(b) - f32::from(a)) * t) as u8;
    (l(a[0], b[0]), l(a[1], b[1]), l(a[2], b[2]))
}

/// Draw progress
fn draw_progress_bar(ui: &mut Ui, background: [u8; 3], progress: f32, width: f32) {
    let height = 2.0;
    let (rect, _) = ui.allocate_exact_size(Vec2::new(width, height), Sense::hover());
    let filled_width = rect.width() * progress.clamp(0.0, 1.0);
    let filled_rect = Rect::from_min_size(rect.left_top(), Vec2::new(filled_width, height));
    // White on dark backgrounds, black on light ones
    let shade = |alpha| {
        if super::is_light(background) {
            Color32::from_black_alpha(alpha)
        } else {
            Color32::from_white_alpha(alpha)
        }
    };
    // Dim background track
    ui.painter().rect_filled(rect, 0.0, shade(30));
    // Bright filled portion
    ui.painter().rect_filled(filled_rect, 0.0, shade(200));
}
