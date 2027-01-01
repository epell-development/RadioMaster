//! The cover art of what is on air, for listeners' players.
//!
//! Icecast and Shoutcast only carry text, so the picture is offered at a web address instead:
//! `/art` on the remote control API and `/nowplaying/art` on the server's web portal. Each
//! stream's "Album art address" is sent with the title as `url` (Icecast 2.5 / KH and Shoutcast
//! put it in the ICY metadata as `StreamUrl`, which players such as VLC-based apps, Symfonium and
//! icecast-metadata-player show). It can also be written to a file (Settings → Export) for a
//! website or an upload folder.

use parking_lot::Mutex;
use std::path::{Path, PathBuf};
use std::sync::Arc;

pub struct Art {
    /// goes up with every track, so players see a new address and don't keep the old picture
    pub serial: u64,
    pub bytes: Arc<Vec<u8>>,
    pub mime: &'static str,
}

static NOW: Mutex<Option<Art>> = Mutex::new(None);

const ICON: &[u8] = include_bytes!("../assets/icon.png");

/// The picture for what is on air now: (bytes, MIME type). The app icon before anything played.
pub fn current() -> (Arc<Vec<u8>>, &'static str) {
    match NOW.lock().as_ref() {
        Some(a) => (a.bytes.clone(), a.mime),
        None => (Arc::new(ICON.to_vec()), "image/png"),
    }
}

pub fn serial() -> u64 {
    NOW.lock().as_ref().map(|a| a.serial).unwrap_or(0)
}

/// What kind of picture the bytes are.
pub fn mime_of(b: &[u8]) -> &'static str {
    if b.starts_with(b"\x89PNG") {
        "image/png"
    } else if b.starts_with(b"GIF8") {
        "image/gif"
    } else if b.len() > 12 && &b[..4] == b"RIFF" && &b[8..12] == b"WEBP" {
        "image/webp"
    } else {
        "image/jpeg"
    }
}

/// The station logo chosen for reports, if there is one.
fn logo() -> Option<Vec<u8>> {
    std::fs::read(crate::config::data_dir().join("report-branding").join("logo.png")).ok()
}

/// Work out the picture for a track that just started (`None`: not a file, e.g. a stream or line
/// input) and make it the current one. Reads the disk: call it off the UI thread.
/// `file`: where to write a copy as well (empty: nowhere).
pub fn publish(track: Option<&Path>, file: &str) {
    let bytes = track.and_then(crate::library::cover_bytes).or_else(logo).unwrap_or_else(|| ICON.to_vec());
    let mime = mime_of(&bytes);
    let bytes = Arc::new(bytes);
    {
        let mut now = NOW.lock();
        let serial = now.as_ref().map(|a| a.serial).unwrap_or(0) + 1;
        *now = Some(Art { serial, bytes: bytes.clone(), mime });
    }
    if !file.trim().is_empty() {
        let path = PathBuf::from(file.trim());
        // write next to it and rename, so a web server never hands out half a picture
        let tmp = path.with_extension("part");
        if std::fs::write(&tmp, &bytes[..]).is_ok() && std::fs::rename(&tmp, &path).is_err() {
            let _ = std::fs::remove_file(&tmp);
            let _ = std::fs::write(&path, &bytes[..]);
        }
    }
}

/// The address sent to the stream server for the current picture. `{artist}` and `{title}` are
/// filled in from the "Artist - Title" text; `{n}` becomes a number that changes with every track. Without `{n}` one is added as
/// `?v=…` (or `&v=…`), because players keep a picture they already fetched from the same address.
pub fn url(template: &str, song: &str, serial: u64) -> String {
    let t = template.trim();
    if t.is_empty() {
        return String::new();
    }
    let (artist, title) = song.split_once(" - ").unwrap_or(("", song));
    let mut u = t
        .replace("{artist}", &urlencoding::encode(artist))
        .replace("{title}", &urlencoding::encode(title))
        .replace("{n}", &serial.to_string());
    if !t.contains("{n}") {
        u.push(if u.contains('?') { '&' } else { '?' });
        u.push_str(&format!("v={serial}"));
    }
    u
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn addresses_change_with_each_track() {
        assert_eq!(url("", "A - B", 3), "");
        assert_eq!(url("http://radio:8080/art", "A - B", 3), "http://radio:8080/art?v=3");
        assert_eq!(url("https://x/np?x=1", "B", 4), "https://x/np?x=1&v=4");
        assert_eq!(url("https://x/{n}.jpg?a={artist}&t={title}", "AC/DC - T N T", 5), "https://x/5.jpg?a=AC%2FDC&t=T%20N%20T");
    }

    #[test]
    fn picture_kinds() {
        assert_eq!(mime_of(b"\x89PNG\r\n"), "image/png");
        assert_eq!(mime_of(b"\xff\xd8\xff\xe0"), "image/jpeg");
        assert_eq!(mime_of(b"RIFF\0\0\0\0WEBPVP8 "), "image/webp");
    }

    #[test]
    fn publish_without_a_file_uses_a_stand_in() {
        let before = serial();
        publish(None, "");
        assert!(serial() > before);
        let (b, m) = current();
        assert!(!b.is_empty());
        assert_eq!(m, mime_of(&b));
    }
}
