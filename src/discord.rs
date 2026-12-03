//! "Listening to …" on your Discord profile, through the desktop app's local IPC socket.
//! Off unless turned on; nothing is sent anywhere but the Discord app on this computer.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::Duration;

use discord_rich_presence::DiscordIpc;
use discord_rich_presence::activity::{Activity, ActivityType, Assets, Button, StatusDisplayType, Timestamps};
use discord_rich_presence::error::Error;

/// The Discord application "Musify" (discord.com/developers). Its name is what profiles show
/// when the song title doesn't fit; the id isn't a secret.
const APP_ID: &str = "1572922815102058528";

#[derive(Debug, Clone, PartialEq)]
pub struct Presence {
    pub title: String,
    pub artist: String,
    pub album: String,
    /// Cover art URL; Discord fetches it itself.
    pub cover: Option<String>,
    /// music.youtube.com link for YouTube songs.
    pub link: Option<String>,
    /// Unix milliseconds the song (would have) started and will end; None while paused.
    pub span: Option<(i64, i64)>,
}

/// Talks to Discord from its own thread, so a slow or missing Discord never blocks the UI.
pub struct Discord {
    tx: mpsc::Sender<Option<Presence>>,
}

impl Discord {
    pub fn configured() -> bool {
        !APP_ID.is_empty()
    }

    pub fn start() -> Self {
        let (tx, rx) = mpsc::channel::<Option<Presence>>();
        std::thread::Builder::new()
            .name("discord".into())
            .spawn(move || run(rx))
            .expect("spawn discord thread");
        Self { tx }
    }

    /// Show this song, or nothing. Dropping `Discord` ends the thread, which clears the status.
    pub fn set(&self, presence: Option<Presence>) {
        let _ = self.tx.send(presence);
    }
}

/// One running Discord client (Discord, Canary, Vesktop…), reached through its own socket.
/// The crate only ever connects to the first socket it finds, so Musify talks to each itself.
struct Pipe {
    path: PathBuf,
    socket: Option<UnixStream>,
}

impl DiscordIpc for Pipe {
    fn get_client_id(&self) -> &str {
        APP_ID
    }

    fn connect_ipc(&mut self) -> Result<(), Error> {
        let socket = UnixStream::connect(&self.path).map_err(|_| Error::IPCConnectionFailed)?;
        // A frozen client must not hang the thread that serves the others.
        let _ = socket.set_read_timeout(Some(Duration::from_secs(3)));
        let _ = socket.set_write_timeout(Some(Duration::from_secs(3)));
        self.socket = Some(socket);
        Ok(())
    }

    fn write(&mut self, data: &[u8]) -> Result<(), Error> {
        self.socket.as_mut().ok_or(Error::NotConnected)?.write_all(data).map_err(Error::WriteError)
    }

    fn read(&mut self, buffer: &mut [u8]) -> Result<(), Error> {
        self.socket.as_mut().ok_or(Error::NotConnected)?.read_exact(buffer).map_err(Error::ReadError)
    }

    fn close(&mut self) -> Result<(), Error> {
        let _ = self.send(serde_json::json!({}), 2);
        if let Some(s) = self.socket.take() {
            let _ = s.shutdown(std::net::Shutdown::Both);
        }
        Ok(())
    }
}

/// Every Discord socket on this computer, the same places the crate looks, without duplicates.
fn sockets() -> Vec<PathBuf> {
    const SUBPATHS: [&str; 7] = [
        "",
        "app/com.discordapp.Discord/",
        "app/dev.vencord.Vesktop/",
        ".flatpak/com.discordapp.Discord/xdg-run/",
        ".flatpak/dev.vencord.Vesktop/xdg-run/",
        "snap.discord-canary/",
        "snap.discord/",
    ];
    let mut found: Vec<PathBuf> = Vec::new();
    for key in ["XDG_RUNTIME_DIR", "TMPDIR", "TMP", "TEMP"] {
        let Some(base) = std::env::var_os(key).map(PathBuf::from) else { continue };
        for sub in SUBPATHS {
            for i in 0..10 {
                // Canonical paths: a client can show up under two names (a symlink, or TMPDIR = XDG_RUNTIME_DIR).
                if let Ok(p) = base.join(sub).join(format!("discord-ipc-{i}")).canonicalize()
                    && !found.contains(&p)
                {
                    found.push(p);
                }
            }
        }
    }
    found
}

fn run(rx: mpsc::Receiver<Option<Presence>>) {
    let mut pipes: HashMap<PathBuf, Pipe> = HashMap::new();
    let mut want: Option<Presence> = None;
    loop {
        // Wake for new songs, or every 15 s to pick up Discord clients started since.
        let changed = match rx.recv_timeout(Duration::from_secs(15)) {
            Ok(p) => {
                want = p;
                true
            }
            Err(RecvTimeoutError::Timeout) => false,
            Err(RecvTimeoutError::Disconnected) => break,
        };
        // Only the newest request matters.
        while let Ok(p) = rx.try_recv() {
            want = p;
        }
        for path in sockets() {
            if pipes.contains_key(&path) {
                continue;
            }
            let mut pipe = Pipe { path: path.clone(), socket: None };
            if pipe.connect().is_ok() {
                // New client: it hasn't seen the current song yet.
                if let Some(p) = &want {
                    let _ = pipe.set_activity(activity(p));
                }
                pipes.insert(path, pipe);
            }
        }
        if changed {
            // Drop clients that quit; they're found again if they come back.
            pipes.retain(|_, pipe| {
                let ok = match &want {
                    Some(p) => pipe.set_activity(activity(p)).is_ok(),
                    None => pipe.clear_activity().is_ok(),
                };
                if !ok {
                    let _ = pipe.close();
                }
                ok
            });
        }
    }
    for pipe in pipes.values_mut() {
        let _ = pipe.clear_activity();
        let _ = pipe.close();
    }
}

/// Discord wants 2–128 characters per text field.
fn fit(s: &str) -> String {
    let s: String = s.chars().take(128).collect();
    if s.chars().count() < 2 { format!("{s}  ") } else { s }
}

fn activity(p: &Presence) -> Activity<'_> {
    let mut a = Activity::new()
        .activity_type(ActivityType::Listening)
        .status_display_type(StatusDisplayType::Details)
        .details(fit(&p.title))
        .state(fit(&if p.span.is_some() { p.artist.clone() } else { format!("Paused · {}", p.artist) }));
    let mut assets = Assets::new().large_text(fit(if p.album.is_empty() { &p.title } else { &p.album }));
    if let Some(cover) = &p.cover {
        assets = assets.large_image(cover.as_str());
    }
    a = a.assets(assets);
    if let Some((start, end)) = p.span {
        // Without a known length, Discord shows time elapsed instead of a bar.
        let t = Timestamps::new().start(start);
        a = a.timestamps(if end > start { t.end(end) } else { t });
    }
    if let Some(link) = &p.link {
        a = a.details_url(link.as_str()).buttons(vec![Button::new("Listen on YouTube Music", link.as_str())]);
    }
    a
}

#[cfg(test)]
mod tests {
    /// `cargo test connects -- --ignored --nocapture` checks the handshake with every running Discord (shows nothing).
    #[test]
    #[ignore]
    fn connects_to_discord() {
        use discord_rich_presence::DiscordIpc;
        let found = super::sockets();
        assert!(!found.is_empty(), "no Discord running");
        for path in found {
            let mut pipe = super::Pipe { path: path.clone(), socket: None };
            pipe.connect().unwrap_or_else(|e| panic!("{}: {e:?}", path.display()));
            pipe.clear_activity().expect("clear");
            pipe.close().ok();
            println!("ok: {}", path.display());
        }
    }

    /// Shows a made-up song 1:15 into 3:00 for `MUSIFY_DISCORD_HOLD` seconds, to check the progress bar.
    #[test]
    #[ignore]
    fn shows_progress() {
        use discord_rich_presence::{DiscordIpc, DiscordIpcClient};
        let hold: u64 = std::env::var("MUSIFY_DISCORD_HOLD").ok().and_then(|s| s.parse().ok()).unwrap_or(60);
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis() as i64;
        let p = super::Presence {
            title: "Progress test".into(),
            artist: "Musify".into(),
            album: String::new(),
            cover: None,
            link: None,
            span: Some((now - 75_000, now + 105_000)),
        };
        let mut c = DiscordIpcClient::new(super::APP_ID);
        c.connect().unwrap();
        c.set_activity(super::activity(&p)).unwrap();
        std::thread::sleep(std::time::Duration::from_secs(hold));
        c.clear_activity().ok();
        c.close().ok();
    }
}
