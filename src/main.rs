#![warn(clippy::pedantic)]
// Suppress the console window on Windows for release builds
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

// Nice to haves:
//TODO: allow offsetting lyrics, using arrow keys?
//TODO: Logo?

use std::fs::{File, exists};
use std::io::Write;
use std::sync::Arc;

use tokio::sync::RwLock as TokioRwLock;
use tokio::sync::mpsc;

use tracing::{debug, info};
use tracing_appender::{non_blocking, rolling};
use tracing_subscriber::EnvFilter;

use crate::lyrics_fetch::LyricsRequestInfo;
use crate::lyrics_fetch::SongWithLyrics;
use crate::now_playing::NowPlaying;
use crate::overlay::LyricsAppUI;
use crate::runtime::start_runtime;
use crate::settings::Settings;
use crate::translation::{Translation, TranslationRequest};

mod lyrics_fetch;
mod lyrics_parser;
mod now_playing;
mod overlay;
mod paths;
mod recorder;
mod runtime;
mod settings;
mod smtc;
mod spotify;
mod sync_lab;
mod theming;
mod translation;
mod updater;

#[derive(Debug)]
pub enum MessageToUI {
    AuthenticationStateUpdate(bool),
    RateLimitsExceeded,
    CurrentlyPlaying(NowPlaying),
    NotCurrentlyPlaying(String),
    DisplayError(String),
    GotLyrics(SongWithLyrics),
    GotTranslation {
        track_identifier: String,
        translation: Translation,
    },
    /// A newer release is on GitHub
    UpdateAvailable(updater::Release),
    /// A check the user asked for found nothing newer
    UpToDate,
    /// The update is downloaded and in place, restart to use it
    UpdateInstalled,
    UpdateFailed(String),
    /// Progress of a sync lab / alignment start. `done`: it started or failed, the
    /// buttons can be used again
    SyncLabStatus {
        text: String,
        done: bool,
    },
}

#[derive(Debug)]
pub enum MessageToRT {
    Authenticate,
    GetLyrics(LyricsRequestInfo),
    TranslateLyrics(TranslationRequest),
    InvalidateToken,
    Play,
    Pause,
    NextTrack,
    PreviousTrack,
    /// `manual`: the user clicked "Check now", so report "up to date" and errors too
    CheckForUpdate {
        manual: bool,
    },
    InstallUpdate(updater::Release),
    /// Set up the alignment tool if needed and start it, see `sync_lab`
    RunSyncLab(sync_lab::Action),
}

fn main() {
    let mut path_messages = paths::init();

    // Generate config file if no config is found
    // (best effort: without one, the defaults are used and saved on the first change)
    let config_created = !exists(paths::config_file()).unwrap_or(true);
    if config_created {
        let written = toml::ser::to_string_pretty(&Settings::default())
            .map_err(|e| e.to_string())
            .and_then(|str| {
                let mut output = File::create(paths::config_file()).map_err(|e| e.to_string())?;
                write!(output, "{str}").map_err(|e| e.to_string())
            });
        if let Err(e) = written {
            path_messages.push(format!("Failed to create config.toml: {e}"));
        }
    }

    path_messages.extend(theming::ensure_themes_dir());

    // Load settings file
    let settings = match Settings::new() {
        Ok(set) => set,
        Err(settings_error) => {
            println!("Errored on creating settings struct: {settings_error}. \n Returning default");
            Settings::default()
        }
    };
    let rw_settings = Arc::new(TokioRwLock::new(settings));
    let settings_read = rw_settings.blocking_read();
    // Logging
    // One file per day, keeping the last two weeks
    let file_appender = rolling::RollingFileAppender::builder()
        .rotation(rolling::Rotation::DAILY)
        .filename_prefix("app.log")
        .max_log_files(14)
        .build(paths::logs_dir());
    // The guard is kept alive until the end of main, it flushes the log on drop
    let _writer_guard = match file_appender {
        Ok(file_appender) => {
            let (non_blocking, guard) = non_blocking(file_appender);
            let filter = EnvFilter::try_new(&settings_read.log_level)
                .unwrap_or_else(|_| EnvFilter::new("info"));
            let subscriber = tracing_subscriber::FmtSubscriber::builder()
                .with_env_filter(filter)
                .with_writer(non_blocking)
                .with_ansi(false)
                .finish();
            let _subscriber_guard = tracing::subscriber::set_global_default(subscriber);
            Some(guard)
        }
        // Run without a log rather than not at all
        Err(e) => {
            println!("Logging disabled, couldn't open the log folder: {e}");
            None
        }
    };
    info!("Logging initialized with {}", &settings_read.log_level);
    info!("Data folder: {:?}", paths::data_dir());
    for message in path_messages {
        info!("{message}");
    }
    if config_created {
        info!("Created config.toml; add client_id and client_secret to connect Spotify");
    }
    std::mem::drop(settings_read);

    // Channels
    let (to_ui, ui_rx) = mpsc::channel(32);
    let (to_rt, rt_rx) = mpsc::channel(32);

    // Spawn a thread for our runtime
    std::thread::spawn({
        let arc_settings = Arc::clone(&rw_settings);
        let to_rt_clone = to_rt.clone();
        move || {
            tokio::runtime::Runtime::new()
                .expect("failed to start the tokio runtime")
                .block_on(async move {
                    start_runtime(to_ui, to_rt_clone, rt_rx, arc_settings.clone()).await;
                });
        }
    });

    let (window_pos, window_size) = {
        let s = rw_settings.blocking_read();
        (s.window_pos, s.window_size)
    };

    let mut viewport = egui::ViewportBuilder::default()
        .with_title("Lyrics Overlay")
        .with_inner_size(window_size)
        .with_min_inner_size([320.0, 160.0])
        .with_decorations(false) // no window chrome
        .with_transparent(true) // transparent background
        .with_always_on_top()
        .with_resizable(true)
        // Otherwise Windows' Aero Snap maximizes the window when it's dragged to the
        // top of the screen, which - being undecorated - leaves no way back out.
        .with_maximize_button(false);
    if let Some(pos) = window_pos {
        viewport = viewport.with_position(pos);
    }

    let options = eframe::NativeOptions {
        viewport,
        renderer: eframe::Renderer::Wgpu, // EXPERIMENT: see egui-winit patch in vendor/
        ..Default::default()
    };

    _ = eframe::run_native(
        "Lyrics overlay",
        options,
        Box::new(|cc| Ok(Box::new(LyricsAppUI::new(cc, to_rt, ui_rx, &rw_settings)))),
    );

    debug!("Post-Eframe run native log");
}
