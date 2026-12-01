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
}

fn main() {
    let mut path_messages = paths::init();

    // Generate config file if no config is found
    let config_created = !exists(paths::config_file()).unwrap();
    if config_created {
        let str = toml::ser::to_string_pretty(&Settings::default()).unwrap();
        let mut output = File::create(paths::config_file()).unwrap();
        write!(output, "{str}").unwrap();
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
    let file_appender = rolling::daily(paths::logs_dir(), "app.log");
    let (non_blocking, _writer_guard) = non_blocking(file_appender);
    let filter = EnvFilter::try_new(&settings_read.log_level).unwrap();
    let subscriber = tracing_subscriber::FmtSubscriber::builder()
        .with_env_filter(filter)
        .with_writer(non_blocking)
        .with_ansi(false)
        .finish();
    let _subscriber_guard = tracing::subscriber::set_global_default(subscriber);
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
                .unwrap()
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
