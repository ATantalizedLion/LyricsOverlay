# LyricsOverlay

I've always wanted a minimalist, transparent window that showed the lyrics of the currently playing song. 
I wasn't satisfied with any currently existing apps I found after a brief search a couple of years ago. 
No better excuse to make your own and learn some new things in the process. 
Enjoy! 

## Getting started
Download `LyricsOverlay.exe` from the [latest release](https://github.com/ATantalizedLion/LyricsOverlay/releases/latest) and run it - no installation needed. 
It works with whatever is playing on Windows (Spotify, browsers, other media players) out of the box, no setup required.

The exe isn't code signed, so on first run Windows SmartScreen may warn that it "protected your PC". Click **More info → Run anyway** to start it. 
Each release also comes with a `.sha256` checksum file if you want to verify your download.

On startup the overlay checks GitHub for a newer release. When there is one, a notice with an **Update** button appears: it downloads the new exe, checks it against the release's `.sha256` and restarts into it. You can turn the check off or check manually under Settings → Updates.

If you want to compile it yourself, all you need is the rust toolchain and `cargo run`.

### Spotify (optional)
Connecting Spotify lets the overlay follow and control Spotify Connect playback on other devices. 
Create an app in the [Spotify developer dashboard](https://developer.spotify.com/dashboard) with `http://127.0.0.1:8123/callback` as its redirect URI, then add its client id and secret in the settings. After pressing connect, your default browser will open to allow this app to access your currently playing information.

Spotify's own lyrics as an extra source additionally need the `sp_dc` cookie of a logged-in open.spotify.com session (Settings → sp_dc cookie). This uses an unofficial Spotify endpoint, so it can stop working at any time; without it, lyrics come from [LRCLIB](https://lrclib.net).

### Translation
Lyrics can be translated automatically into a language of your choice (Settings → Translation), either shown below each line or replacing it. 
You can choose which languages get translated, e.g. translate Japanese but leave Dutch and German as is.

### Syllable timing (optional)
If a song's lyrics come with word or syllable timing (Enhanced LRC), the current line fills in as it's sung. 
Songs without it can get it from the audio: turn on Settings → Syllable timing → Record Spotify for syllable timing, play songs from start to end in the Spotify app, then click **Align** (Align recorded songs) in the same section. **Sync lab → Open** opens a page in your browser for trying alignment settings and models on those recordings and comparing the results while the song plays. Both run the alignment tool from [`tools/align`](tools/align/README.md) in a console window; the first start downloads Python and the models (a few GB), later starts are quick. The tool also works on songs you have as audio files, from a clone of this repo.

## Where files are stored
Config, cached lyrics, logs and custom themes live in `%APPDATA%\LyricsOverlay` (Settings → Advanced → Data folder → Open). 
To make your own theme, set the colors in Settings → Theme and use **Save as theme**, or copy `themes\example.toml.sample` in there to a new `.toml` file, edit the colors and click **Reload** under Settings → Theme. A custom theme with the same name as a built-in one replaces it.

## License
[MIT](LICENSE)
