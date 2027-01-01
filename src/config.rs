use crate::dsp::DspConfig;
use crate::scheduler::Event;
use chrono::{DateTime, Datelike, Local};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

/// Settings, library cache, playlists and history live here (per Windows user).
static DATA_DIR: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();

/// Use another data folder (the headless server keeps its own). Call before anything is loaded.
#[allow(dead_code)] // RadioMaster-Server only
pub fn set_data_dir(dir: PathBuf) {
    let _ = std::fs::create_dir_all(&dir);
    let _ = DATA_DIR.set(dir);
}

pub fn data_dir() -> PathBuf {
    if let Some(d) = DATA_DIR.get() {
        return d.clone();
    }
    static MIGRATED: std::sync::Once = std::sync::Once::new();
    let base = dirs::config_dir().unwrap_or_else(|| PathBuf::from("."));
    let d = base.join("RadioMaster");
    MIGRATED.call_once(|| {
        // first run after the rename: bring the old OpenBoss settings across (the old folder is left as a backup)
        let old = base.join("OpenBoss");
        if !d.exists() && old.is_dir() {
            let _ = copy_dir(&old, &d);
        }
    });
    let _ = std::fs::create_dir_all(&d);
    d
}

fn copy_dir(from: &std::path::Path, to: &std::path::Path) -> std::io::Result<()> {
    std::fs::create_dir_all(to)?;
    for e in std::fs::read_dir(from)? {
        let e = e?;
        let dest = to.join(e.file_name());
        if e.file_type()?.is_dir() {
            copy_dir(&e.path(), &dest)?;
        } else {
            std::fs::copy(e.path(), dest)?;
        }
    }
    Ok(())
}

/// Spoken / recorded time announcements.
#[derive(Serialize, Deserialize, Clone, PartialEq)]
#[serde(default)]
pub struct AnnounceCfg {
    /// e.g. "It's {h12}:{mm} {ampm}" ({h24}, {h12}, {mm}, {ampm}, {time})
    pub template: String,
    /// Folder of recordings H00…H23 / M00…M59; empty = use the computer's speech voice.
    pub folder: String,
    /// Speech voice name (empty = default voice).
    pub voice: String,
    /// Speaking speed, -10 … 10.
    pub rate: i32,
}
impl Default for AnnounceCfg {
    fn default() -> Self {
        Self { template: "It's {h12}:{mm} {ampm}".into(), folder: String::new(), voice: String::new(), rate: 0 }
    }
}

/// What the music does while the microphone is on.
#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum MicMode {
    /// lower it to the duck level
    #[default]
    Duck,
    /// silence it (it keeps running)
    Mute,
    /// pause it, and carry on when the mic goes off
    Pause,
    /// leave it at full level (only the studio monitors go quiet)
    Keep,
}

/// Track list repeat protection.
#[derive(Serialize, Deserialize, Clone, Copy, PartialEq)]
#[serde(default)]
pub struct RepeatCfg {
    /// don't play the same track again within this many minutes
    pub track_mins: u32,
    /// don't play the same artist again within this many minutes
    pub artist_mins: u32,
}
impl Default for RepeatCfg {
    fn default() -> Self {
        Self { track_mins: 180, artist_mins: 60 }
    }
}

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
pub enum ServerKind {
    Icecast,
    Shoutcast,
}

#[derive(Serialize, Deserialize, Clone)]
#[serde(default)]
pub struct EncoderConfig {
    pub name: String,
    pub start_with_app: bool,
    pub kind: ServerKind,
    pub host: String,
    pub port: u16,
    pub mount: String,
    pub username: String,
    pub password: String,
    pub bitrate_kbps: u32,
    pub stream_name: String,
    pub description: String,
    pub genre: String,
    pub url: String,
    pub public: bool,
    pub send_metadata: bool,
    /// web address of the on-air album art, sent with each title (`nowart::url`); empty: none
    pub art_url: String,
    /// what the stream is encoded as
    pub format: StreamFormat,
    /// `StreamFormat::Custom`: command line that reads 16-bit 44.1 kHz stereo PCM on stdin and writes
    /// the encoded stream to stdout ({bitrate} = kbps)
    pub command: String,
    /// `StreamFormat::Custom`: the stream's MIME type, e.g. audio/aac
    pub content_type: String,
}

/// Stream encodings. MP3 is built in; the others are made by ffmpeg (or your own program).
#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Default, Debug)]
pub enum StreamFormat {
    #[default]
    Mp3,
    Aac,
    Opus,
    Vorbis,
    Flac,
    /// any program you like
    Custom,
}

impl StreamFormat {
    pub const ALL: [StreamFormat; 6] =
        [StreamFormat::Mp3, StreamFormat::Aac, StreamFormat::Opus, StreamFormat::Vorbis, StreamFormat::Flac, StreamFormat::Custom];
    pub fn label(self) -> &'static str {
        match self {
            StreamFormat::Mp3 => "MP3 (built in)",
            StreamFormat::Aac => "AAC (ffmpeg)",
            StreamFormat::Opus => "Opus in Ogg (ffmpeg)",
            StreamFormat::Vorbis => "Ogg Vorbis (ffmpeg)",
            StreamFormat::Flac => "FLAC in Ogg, lossless (ffmpeg)",
            StreamFormat::Custom => "Custom encoder (your command)",
        }
    }
    /// MIME type sent to the server
    pub fn content_type(self, custom: &str) -> String {
        match self {
            StreamFormat::Mp3 => "audio/mpeg".into(),
            StreamFormat::Aac => "audio/aac".into(),
            StreamFormat::Opus | StreamFormat::Vorbis | StreamFormat::Flac => "audio/ogg".into(),
            StreamFormat::Custom => {
                if custom.trim().is_empty() {
                    "audio/mpeg".into()
                } else {
                    custom.trim().to_string()
                }
            }
        }
    }
    /// usual mount point ending
    pub fn extension(self) -> &'static str {
        match self {
            StreamFormat::Mp3 => ".mp3",
            StreamFormat::Aac => ".aac",
            StreamFormat::Opus => ".opus",
            StreamFormat::Vorbis | StreamFormat::Flac => ".ogg",
            StreamFormat::Custom => "",
        }
    }
    /// ffmpeg arguments after the input (`-i -`) for the built-in presets
    pub fn ffmpeg_args(self, kbps: u32) -> Vec<String> {
        let b = format!("{kbps}k");
        let v: Vec<&str> = match self {
            StreamFormat::Aac => vec!["-c:a", "aac", "-b:a", &b, "-f", "adts"],
            StreamFormat::Opus => vec!["-c:a", "libopus", "-b:a", &b, "-application", "audio", "-f", "ogg"],
            StreamFormat::Vorbis => vec!["-c:a", "libvorbis", "-b:a", &b, "-f", "ogg"],
            StreamFormat::Flac => vec!["-c:a", "flac", "-f", "ogg"],
            StreamFormat::Mp3 | StreamFormat::Custom => vec![],
        };
        v.into_iter().map(String::from).collect()
    }
}

impl Default for EncoderConfig {
    fn default() -> Self {
        Self {
            name: "Encoder".into(),
            start_with_app: false,
            kind: ServerKind::Icecast,
            host: "localhost".into(),
            port: 8000,
            mount: "/radio.mp3".into(),
            username: "source".into(),
            password: String::new(),
            bitrate_kbps: 128,
            stream_name: "RadioMaster".into(),
            description: String::new(),
            genre: "Various".into(),
            url: String::new(),
            public: false,
            send_metadata: true,
            art_url: String::new(),
            format: StreamFormat::Mp3,
            command: String::new(),
            content_type: String::new(),
        }
    }
}

#[derive(Serialize, Deserialize, Clone, PartialEq)]
#[serde(default)]
pub struct AzuraConfig {
    pub enabled: bool,
    pub base_url: String,
    pub api_key: String,
    /// Station short name or numeric ID.
    pub station: String,
    pub poll_secs: u32,
    /// Remote folder used by "Upload to AzuraCast".
    pub upload_dir: String,
}

impl Default for AzuraConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            base_url: String::new(),
            api_key: String::new(),
            station: String::new(),
            poll_secs: 5,
            upload_dir: String::new(),
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Default)]
#[serde(default)]
pub struct CartPad {
    pub label: String,
    pub path: String,
    /// background colour (sRGB); `None` uses the default pad colour
    pub color: Option<[u8; 3]>,
}

#[derive(Serialize, Deserialize, Clone)]
#[serde(default)]
pub struct Rotation {
    pub name: String,
    pub enabled: bool,
    /// adverts or jingles (only changes the label and the log)
    pub adverts: bool,
    pub folder: String,
    /// chosen files; when not empty these are used instead of the folder
    pub files: Vec<String>,
    pub every_n: u32,
    /// how many to play each time
    pub count: u32,
    pub pick: RotPick,
    /// position for `RotPick::InOrder`
    pub next: usize,
}

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Default, Debug)]
pub enum RotPick {
    /// different random ones each time
    #[default]
    Random,
    /// one after another through the list, starting again at the end
    InOrder,
    /// every file, each time
    All,
}

impl Default for Rotation {
    fn default() -> Self {
        Self {
            name: "Jingles".into(),
            enabled: false,
            adverts: false,
            folder: String::new(),
            files: vec![],
            every_n: 4,
            count: 1,
            pick: RotPick::Random,
            next: 0,
        }
    }
}

/// What sets an advert / jingle rule off.
#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Default, Debug)]
pub enum Trigger {
    /// after every N songs
    #[default]
    Songs,
    /// every N minutes (or hours)
    Minutes,
    /// at set times of day
    Times,
}

/// One advert or jingle rule: what plays, how often, and when the rule is in force.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct AdRule {
    /// stays the same when rules are reordered (keeps the song count with the rule)
    pub id: u64,
    pub name: String,
    pub enabled: bool,
    /// adverts or jingles (label, colour, and how plays are reported)
    pub adverts: bool,
    pub trigger: Trigger,
    pub every_songs: u32,
    pub every_mins: u32,
    /// every N minutes counted from the top of the hour (:00, :30…) instead of from the last time
    pub on_clock: bool,
    /// (hour, minute) for `Trigger::Times`
    pub times: Vec<(u32, u32)>,
    /// `Trigger::Times`: go off at `minutes` past every hour (within the rule's hours) instead of
    /// at the set `times`
    pub hourly: bool,
    /// minutes past the hour for `hourly`, e.g. 10 and 40
    pub minutes: Vec<u32>,
    /// queued at a set time: start at the song change nearest the time, which may be a little
    /// before it, instead of after the song on air when the time comes
    pub nearest: bool,
    /// another rule (a jingle) played before this one's files: 0 = none
    pub open_rule: u64,
    /// another rule (a jingle) played after this one's files: 0 = none
    pub close_rule: u64,
    /// keep the whole break (opener and closer included) to about this many minutes: adverts that
    /// don't fit wait for the next break (0 = no limit)
    pub max_mins: u32,
    /// adverts: take them from the Adverts list (each with its own dates and days)
    pub use_ad_list: bool,
    /// with `use_ad_list`: play only the adverts in `ad_ids` instead of every advert in the list
    pub ad_choose: bool,
    /// adverts chosen for this rule (`Ad::id`), in Adverts list order when played in turn
    pub ad_ids: Vec<u64>,
    pub folder: String,
    /// chosen files; when not empty these are used instead of the folder
    pub files: Vec<String>,
    /// how many to play each time
    pub count: u32,
    pub pick: RotPick,
    /// position for `RotPick::InOrder`
    pub next: usize,
    /// in force from / to (YYYY-MM-DD, empty = no limit)
    pub from_date: String,
    pub to_date: String,
    /// Monday … Sunday
    pub days: [bool; 7],
    /// in force between these hours (from == to: all day; 22 → 6 runs over midnight)
    pub from_hour: u32,
    pub to_hour: u32,
    /// set times / every N minutes: cut into the track on air when the time comes instead of
    /// queueing after it
    pub interrupt: bool,
    /// with `interrupt`: seconds of countdown the presenter sees first, with Play now / Snooze /
    /// Skip (0 = no countdown)
    pub warn_secs: u32,
}

/// Longest countdown before an interrupting rule cuts in.
pub const MAX_WARN_SECS: u32 = 300;

impl Default for AdRule {
    fn default() -> Self {
        Self {
            id: 0,
            name: "Jingles".into(),
            enabled: false,
            adverts: false,
            trigger: Trigger::Songs,
            every_songs: 4,
            every_mins: 30,
            on_clock: true,
            times: vec![(12, 0)],
            hourly: false,
            minutes: vec![10, 40],
            nearest: false,
            open_rule: 0,
            close_rule: 0,
            max_mins: 0,
            use_ad_list: false,
            ad_choose: false,
            ad_ids: vec![],
            folder: String::new(),
            files: vec![],
            count: 1,
            pick: RotPick::Random,
            next: 0,
            from_date: String::new(),
            to_date: String::new(),
            days: [true; 7],
            from_hour: 0,
            to_hour: 0,
            interrupt: false,
            warn_secs: 30,
        }
    }
}

impl AdRule {
    /// Whether the rule is in force at `now` (dates, days and hours).
    pub fn in_force(&self, now: &DateTime<Local>) -> bool {
        use chrono::Timelike;
        self.on_day(now.date_naive()) && hours_ok(self.from_hour, self.to_hour, now.hour())
    }

    /// Whether the rule is in force at some time on day `d` (on, dates and days; not hours).
    pub fn on_day(&self, d: chrono::NaiveDate) -> bool {
        let day = d.format("%Y-%m-%d").to_string();
        self.enabled
            && (self.from_date.trim().is_empty() || day.as_str() >= self.from_date.trim())
            && (self.to_date.trim().is_empty() || day.as_str() <= self.to_date.trim())
            && self.days[d.weekday().num_days_from_monday() as usize]
    }

    /// An ad break: an advert rule that plays the adverts assigned to it from the Adverts list.
    pub fn is_break(&self) -> bool {
        self.adverts && self.use_ad_list && self.ad_choose
    }

    /// A new ad break at `(hour, minute)`: every advert assigned to it plays, one after the other.
    pub fn new_break(id: u64, at: (u32, u32)) -> AdRule {
        AdRule {
            id,
            name: "Ad break".into(),
            enabled: true,
            adverts: true,
            trigger: Trigger::Times,
            times: vec![at],
            use_ad_list: true,
            ad_choose: true,
            pick: RotPick::All,
            ..Default::default()
        }
    }

    /// Ad breaks at `minutes` past every hour within `from_hour`–`to_hour` (e.g. :10 and :40,
    /// 06:00–24:00), starting at the song change nearest the time and kept to about `max_mins`.
    pub fn new_hourly_breaks(id: u64, minutes: Vec<u32>, max_mins: u32) -> AdRule {
        AdRule {
            name: "Hourly ad breaks".into(),
            hourly: true,
            minutes,
            nearest: true,
            max_mins,
            from_hour: 6,
            to_hour: 0,
            ..AdRule::new_break(id, (0, 0))
        }
    }

    /// The set times, or with `hourly` the minutes past every hour, as (hour, minute), sorted.
    fn set_times(&self) -> Vec<(u32, u32)> {
        let mut t: Vec<(u32, u32)> = if self.hourly {
            (0..24).flat_map(|h| self.minutes.iter().filter(|&&m| m < 60).map(move |&m| (h, m))).collect()
        } else {
            self.times.clone()
        };
        t.sort();
        t.dedup();
        t
    }

    /// The times of day (hour, minute) the rule goes off, within its hours: set times, or every N
    /// minutes on the clock. `None` when it isn't tied to the clock (after N songs, or N minutes
    /// after the last time).
    pub fn clock_times(&self) -> Option<Vec<(u32, u32)>> {
        let ok = |h: u32| hours_ok(self.from_hour, self.to_hour, h);
        match self.trigger {
            Trigger::Times => Some(self.set_times().into_iter().filter(|&(h, _)| ok(h)).collect()),
            Trigger::Minutes if self.on_clock => {
                let n = self.every_mins.max(1) as usize;
                Some((0..24 * 60).step_by(n).map(|m| (m as u32 / 60, m as u32 % 60)).filter(|&(h, _)| ok(h)).collect())
            }
            _ => None,
        }
    }

    /// Whether a timed rule goes off in this minute.
    pub fn due_now(&self, now: &DateTime<Local>, last: Option<DateTime<Local>>) -> bool {
        use chrono::Timelike;
        if !self.in_force(now) {
            return false;
        }
        match self.trigger {
            Trigger::Songs => false,
            Trigger::Times if self.hourly => self.minutes.contains(&now.minute()),
            Trigger::Times => self.times.iter().any(|&(h, m)| h == now.hour() && m == now.minute()),
            Trigger::Minutes => {
                let n = self.every_mins.max(1) as i64;
                if self.on_clock {
                    (now.hour() as i64 * 60 + now.minute() as i64) % n == 0
                } else {
                    last.is_none_or(|l| (*now - l).num_minutes() >= n)
                }
            }
        }
    }

    /// Whether the rule may play advert `ad` from the Adverts list.
    pub fn plays_ad(&self, ad: &Ad) -> bool {
        self.adverts && self.use_ad_list && (!self.ad_choose || self.ad_ids.contains(&ad.id))
    }

    /// Whether the rule interrupts the track on air (only set-time and every-N-minutes rules can).
    pub fn cuts_in(&self) -> bool {
        self.interrupt && self.trigger != Trigger::Songs
    }

    /// Queued at a clock time, starting at the song change nearest it (see `nearest`).
    pub fn starts_nearest(&self) -> bool {
        self.nearest && !self.cuts_in() && (self.trigger == Trigger::Times || self.trigger == Trigger::Minutes && self.on_clock)
    }

    /// One line saying what the rule does, e.g. "1 random jingle after every 4 songs".
    pub fn summary(&self) -> String {
        let what = if self.adverts { "advert" } else { "jingle" };
        let n = self.count.max(1);
        let pick = match self.pick {
            RotPick::All => format!("all the {what}s"),
            RotPick::Random => format!("{n} random {what}{}", if n == 1 { "" } else { "s" }),
            RotPick::InOrder => format!("{n} {what}{} in turn", if n == 1 { "" } else { "s" }),
        };
        let when = match self.trigger {
            Trigger::Songs => format!("after every {} song{}", self.every_songs.max(1), if self.every_songs == 1 { "" } else { "s" }),
            Trigger::Minutes => {
                let m = self.every_mins.max(1);
                let every = if m.is_multiple_of(60) {
                    format!("{} hour{}", m / 60, if m == 60 { "" } else { "s" })
                } else {
                    format!("{m} minutes")
                };
                format!("every {every}{}", if self.on_clock { " (on the clock)" } else { "" })
            }
            Trigger::Times if self.hourly => {
                let mut m: Vec<u32> = self.minutes.clone();
                m.sort();
                m.dedup();
                let t: Vec<String> = m.iter().map(|m| format!(":{m:02}")).collect();
                format!("every hour at {}", if t.is_empty() { "—".to_string() } else { t.join(", ") })
            }
            Trigger::Times => {
                let t: Vec<String> = self.times.iter().map(|(h, m)| format!("{h:02}:{m:02}")).collect();
                format!("at {}", if t.is_empty() { "—".to_string() } else { t.join(", ") })
            }
        };
        let mut limits = vec![];
        if !self.days.iter().all(|d| *d) {
            const D: [&str; 7] = ["Mon", "Tue", "Wed", "Thu", "Fri", "Sat", "Sun"];
            limits.push(D.iter().zip(self.days).filter(|(_, on)| *on).map(|(d, _)| *d).collect::<Vec<_>>().join(" "));
        }
        if self.from_hour != self.to_hour {
            limits.push(format!("{:02}:00–{:02}:00", self.from_hour, self.to_hour));
        }
        if !self.from_date.is_empty() || !self.to_date.is_empty() {
            limits.push(format!(
                "{} → {}",
                if self.from_date.is_empty() { "…" } else { &self.from_date },
                if self.to_date.is_empty() { "…" } else { &self.to_date }
            ));
        }
        let limits = if limits.is_empty() { String::new() } else { format!(" · {}", limits.join(" · ")) };
        let cut = if self.cuts_in() {
            ", cutting in"
        } else if self.starts_nearest() {
            ", at the nearest song change"
        } else {
            ""
        };
        let limits = if self.max_mins > 0 { format!(" · about {} min{limits}", self.max_mins) } else { limits };
        if self.is_break() && self.pick == RotPick::All {
            let n = self.ad_ids.len();
            return format!("{n} advert{} one after the other {when}{cut}{limits}", if n == 1 { "" } else { "s" });
        }
        let from = if self.adverts && self.use_ad_list && self.ad_choose {
            let n = self.ad_ids.len();
            format!(" from {n} chosen advert{}", if n == 1 { "" } else { "s" })
        } else {
            String::new()
        };
        format!("{pick}{from} {when}{cut}{limits}")
    }
}

#[derive(Serialize, Deserialize, Clone)]
#[serde(default)]
pub struct Category {
    pub name: String,
    pub folder: String,
    /// one genre, or several separated by commas ("Rock, Pop"): a track needs one of them
    pub genre: String,
    pub min_secs: f32,
    /// 0 = no maximum
    pub max_secs: f32,
    /// release years (0 = no limit)
    pub min_year: u32,
    pub max_year: u32,
    /// leave out tracks whose artist, title, genre or path has one of these words (comma separated)
    pub exclude: String,
}
impl Default for Category {
    fn default() -> Self {
        Self {
            name: "Music".into(),
            folder: String::new(),
            genre: String::new(),
            min_secs: 0.0,
            max_secs: 0.0,
            min_year: 0,
            max_year: 0,
            exclude: String::new(),
        }
    }
}

/// `h` is between the hours `from` and `to` (from == to: all day; 22 → 6 runs over midnight).
pub fn hours_ok(from: u32, to: u32, h: u32) -> bool {
    if from == to {
        true
    } else if from < to {
        h >= from && h < to
    } else {
        h >= from || h < to
    }
}

#[derive(Serialize, Deserialize, Clone)]
#[serde(default)]
pub struct PatternItem {
    pub category: String,
    pub count: u32,
}
impl Default for PatternItem {
    fn default() -> Self {
        Self { category: "Music".into(), count: 1 }
    }
}

/// A different pattern for part of the day, e.g. talk and fewer songs on weekday mornings.
#[derive(Serialize, Deserialize, Clone)]
#[serde(default)]
pub struct Daypart {
    pub name: String,
    pub from_hour: u32,
    pub to_hour: u32,
    /// Monday … Sunday
    pub days: [bool; 7],
    pub pattern: Vec<PatternItem>,
}
impl Default for Daypart {
    fn default() -> Self {
        Self { name: "Mornings".into(), from_hour: 6, to_hour: 10, days: [true; 7], pattern: vec![PatternItem::default()] }
    }
}
impl Daypart {
    pub fn covers(&self, t: &chrono::NaiveDateTime) -> bool {
        use chrono::{Datelike, Timelike};
        self.days[t.weekday().num_days_from_monday() as usize] && hours_ok(self.from_hour, self.to_hour, t.hour())
    }
}

/// How long a generated playlist runs.
#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum GenLength {
    /// `Template::minutes`
    #[default]
    Minutes,
    /// until the clock reaches `Template::until` (the next time it comes round)
    Until,
}

#[derive(Serialize, Deserialize, Clone)]
#[serde(default)]
pub struct Template {
    pub name: String,
    pub length: GenLength,
    pub minutes: u32,
    /// (hour, minute) for `GenLength::Until`
    pub until: (u32, u32),
    pub pattern: Vec<PatternItem>,
    /// patterns used instead of `pattern` at some times of day (the first that covers the time wins)
    pub dayparts: Vec<Daypart>,
    pub artist_gap: u32,
    /// the same song doesn't come back within this many minutes (0 = whenever its pool runs out)
    pub song_gap_mins: u32,
    /// put hour markers in the playlist (at the top of every hour, or at `marker_minutes`)
    pub hour_markers: bool,
    /// minutes past every hour the markers are for, e.g. 10 and 40 (empty = :00 only)
    pub marker_minutes: Vec<u32>,
    /// advert / jingle rule played after each marker (0 = none: the rows after it just carry on)
    pub marker_rule: u64,
}
impl Template {
    /// The minutes past the hour hour markers go at, sorted (:00 when none are picked).
    pub fn marker_mins(&self) -> Vec<u32> {
        let mut v: Vec<u32> = self.marker_minutes.iter().copied().filter(|&m| m < 60).collect();
        v.sort();
        v.dedup();
        if v.is_empty() {
            v.push(0);
        }
        v
    }
}
impl Default for Template {
    fn default() -> Self {
        Self {
            name: "Default".into(),
            length: GenLength::Minutes,
            minutes: 120,
            until: (0, 0),
            pattern: vec![PatternItem::default()],
            dayparts: vec![],
            artist_gap: 5,
            song_gap_mins: 0,
            hour_markers: false,
            marker_minutes: vec![],
            marker_rule: 0,
        }
    }
}

#[derive(Serialize, Deserialize, Clone)]
#[serde(default)]
pub struct Ad {
    /// stays the same when adverts are added, removed or edited (rules choose adverts by it)
    pub id: u64,
    pub name: String,
    /// the company or client the advert is for
    pub advertiser: String,
    pub enabled: bool,
    pub path: String,
    /// YYYY-MM-DD, empty = no limit
    pub start_date: String,
    pub end_date: String,
    pub days: [bool; 7],
}
impl Default for Ad {
    fn default() -> Self {
        Self {
            id: 0,
            name: "New ad".into(),
            advertiser: String::new(),
            enabled: true,
            path: String::new(),
            start_date: String::new(),
            end_date: String::new(),
            days: [true; 7],
        }
    }
}
impl Ad {
    /// "Advertiser — name", or just the name.
    pub fn label(&self) -> String {
        if self.advertiser.trim().is_empty() {
            self.name.clone()
        } else {
            format!("{} — {}", self.advertiser.trim(), self.name)
        }
    }
    pub fn active(&self, now: &DateTime<Local>) -> bool {
        self.active_on(now.date_naive())
    }
    /// Whether the advert may run on day `d` (on, run dates and days).
    pub fn active_on(&self, d: chrono::NaiveDate) -> bool {
        let day = d.format("%Y-%m-%d").to_string();
        self.enabled
            && (self.start_date.is_empty() || day >= self.start_date)
            && (self.end_date.is_empty() || day <= self.end_date)
            && self.days[d.weekday().num_days_from_monday() as usize]
    }
}

#[derive(Serialize, Deserialize, Clone)]
#[serde(default)]
pub struct AdBreak {
    pub name: String,
    pub enabled: bool,
    pub hour: u32,
    pub minute: u32,
    pub days: [bool; 7],
    /// 0 = all active ads
    pub max_ads: u32,
}
impl Default for AdBreak {
    fn default() -> Self {
        Self { name: "Break".into(), enabled: true, hour: 12, minute: 0, days: [true; 7], max_ads: 0 }
    }
}

#[derive(Serialize, Deserialize, Clone, Default)]
#[serde(default)]
pub struct ExportCfg {
    pub text_file: String,
    pub xml_file: String,
    /// URL with {artist} and {title} placeholders
    pub http_url: String,
    /// where to keep a copy of the on-air album art (empty: nowhere)
    pub art_file: String,
}

#[derive(Serialize, Deserialize, Clone)]
#[serde(default)]
pub struct RemoteCfg {
    pub enabled: bool,
    pub port: u16,
    pub password: String,
}
impl Default for RemoteCfg {
    fn default() -> Self {
        Self { enabled: false, port: 9258, password: String::new() }
    }
}

#[derive(Serialize, Deserialize, Clone, PartialEq)]
#[serde(default)]
pub struct OutputSel {
    pub name: String,
    pub enabled: bool,
    pub gain: f32,
    /// Studio monitor speakers: muted while the mic is on so the mic doesn't pick them up.
    /// The stream and the other outputs keep playing.
    pub studio: bool,
}
impl Default for OutputSel {
    fn default() -> Self {
        Self { name: String::new(), enabled: false, gain: 1.0, studio: false }
    }
}

#[derive(Serialize, Deserialize, Clone, PartialEq, Default)]
#[serde(default)]
pub struct AudioDevices {
    /// Order matters: the first enabled device that opens is the primary output.
    pub outputs: Vec<OutputSel>,
    /// Empty = system default input.
    pub input: String,
    /// Where the fade editor's preview plays (empty = system default). Never goes to the stream.
    pub preview: String,
    /// Sound card buffer in milliseconds (0 = the default, `audio::DEFAULT_BUFFER_MS`).
    /// Bigger rides out a slow or busy computer without crackling, at the cost of a little delay.
    pub buffer_ms: u32,
}

/// File type of the show recordings.
#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum RecFormat {
    /// compressed, built in (64–320 kbps)
    #[default]
    Mp3,
    /// lossless and compressed (needs ffmpeg)
    Flac,
    /// uncompressed
    Wav,
}

impl RecFormat {
    pub const ALL: [RecFormat; 3] = [RecFormat::Mp3, RecFormat::Flac, RecFormat::Wav];
    pub fn label(self) -> &'static str {
        match self {
            RecFormat::Mp3 => "MP3 (compressed, 64–320 kbps)",
            RecFormat::Flac => "FLAC (lossless, about half the size of WAV; needs ffmpeg)",
            RecFormat::Wav => "WAV (uncompressed, about 600 MB an hour)",
        }
    }
    pub fn extension(self) -> &'static str {
        match self {
            RecFormat::Mp3 => "mp3",
            RecFormat::Flac => "flac",
            RecFormat::Wav => "wav",
        }
    }
}

/// Show recording: the on-air mix is saved to a folder in files of `segment_mins` each, lined up
/// with the clock (a 60-minute file starts on the hour).
#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
#[serde(default)]
pub struct RecordCfg {
    pub enabled: bool,
    /// a local, network (\\server\share) or cloud-synced folder; empty = "recordings" in the data folder
    pub folder: String,
    pub format: RecFormat,
    /// MP3 bitrate
    pub bitrate_kbps: u32,
    /// length of each file in minutes
    pub segment_mins: u32,
    /// delete recordings older than this many days (0 = keep them all)
    pub keep_days: u32,
    /// days of the week to record (Monday first)
    pub days: [bool; 7],
    /// record between these hours (from == to: all day; 22 → 6 runs over midnight)
    pub from_hour: u32,
    pub to_hour: u32,
}

impl Default for RecordCfg {
    fn default() -> Self {
        Self {
            enabled: false,
            folder: String::new(),
            format: RecFormat::Mp3,
            bitrate_kbps: 128,
            segment_mins: 60,
            keep_days: 90,
            days: [true; 7],
            from_hour: 0,
            to_hour: 0,
        }
    }
}

impl RecordCfg {
    /// Whether recordings are made at `now` (days and hours).
    pub fn active_at(&self, now: chrono::NaiveDateTime) -> bool {
        use chrono::Timelike;
        self.days[now.weekday().num_days_from_monday() as usize] && hours_ok(self.from_hour, self.to_hour, now.hour())
    }

    /// The folder recordings go into.
    pub fn folder_path(&self) -> PathBuf {
        if self.folder.trim().is_empty() {
            data_dir().join("recordings")
        } else {
            PathBuf::from(self.folder.trim())
        }
    }

    /// Minutes per file: one that divides the day (so files line up with the clock), and at most
    /// 6 hours for WAV (a WAV file can't be bigger than 4 GB).
    pub fn segment(&self) -> u32 {
        let m = SEGMENT_MINS.iter().copied().filter(|&m| m <= self.segment_mins.max(1)).max().unwrap_or(60);
        if self.format == RecFormat::Wav {
            m.min(360)
        } else {
            m
        }
    }
}

/// The file lengths offered for show recordings, in minutes.
pub const SEGMENT_MINS: [u32; 10] = [15, 30, 60, 120, 180, 240, 360, 480, 720, 1440];

#[derive(Serialize, Deserialize, Clone)]
#[serde(default)]
pub struct Config {
    pub audio_devices: AudioDevices,
    pub announce: AnnounceCfg,
    pub repeat: RepeatCfg,
    pub dsp: DspConfig,
    pub categories: Vec<Category>,
    pub templates: Vec<Template>,
    pub auto_enabled: bool,
    pub auto_template: String,
    pub auto_min_mins: u32,
    pub ads: Vec<Ad>,
    pub ad_breaks: Vec<AdBreak>,
    pub teaser_secs: f32,
    pub export: ExportCfg,
    pub remote: RemoteCfg,
    pub mic_gain: f32,
    pub mic_duck: f32,
    /// what happens to the music while the mic is on
    pub mic_mode: MicMode,
    pub library_folders: Vec<String>,
    pub crossfade_secs: f32,
    pub fade: crate::fade::SmartFadeConfig,
    pub volume: f32,
    pub loop_playlist: bool,
    pub random_fill: bool,
    /// play the track on air again when it ends (until this is turned off)
    pub repeat_track: bool,
    /// play the playlist's rows in random order
    pub shuffle: bool,
    pub encoders: Vec<EncoderConfig>,
    pub azuracast: AzuraConfig,
    pub carts: Vec<CartPad>,
    pub events: Vec<Event>,
    /// (before v0.2.5; moved into `ad_rules`)
    pub rotations: Vec<Rotation>,
    /// advert and jingle rules (every N songs / minutes / set times)
    pub ad_rules: Vec<AdRule>,
    /// 0 = made before `ad_rules` (migrated on load)
    #[serde(default)]
    pub ad_rules_v: u32,
    /// Look for a newer RadioMaster release on GitHub at start-up.
    pub check_updates: bool,
    /// automatic "next hour" lines in the playlist
    pub hour_lines: bool,
    /// saved EQ curves (name, gains)
    pub eq_presets: Vec<(String, [f32; 12])>,
    /// saved parametric EQ curves (name, bands)
    pub peq_presets: Vec<(String, Vec<crate::dsp::PeqBand>)>,
    /// plugin folders that are switched off
    pub plugins_off: Vec<String>,
    /// each plugin's settings (Settings → Plugins), by plugin folder name
    pub plugin_settings: std::collections::BTreeMap<String, serde_json::Map<String, serde_json::Value>>,
    /// interface language (a file in the lang folder); empty = English
    pub language: String,
    /// clocks and start times show 12-hour time with AM/PM instead of 24-hour time
    pub clock_12h: bool,
    /// ffmpeg program for AAC / Opus / Vorbis / FLAC streams (empty = look for it)
    pub ffmpeg_path: String,
    /// while connected to RadioMaster Server: play the station's mix on this machine's sound cards
    pub hear_server: bool,
    /// show recording (logger): the on-air mix saved to files, one per hour
    pub recording: RecordCfg,
}

impl Config {
    /// The strftime pattern for a time of day as the clocks show it: 24-hour, or 12-hour with
    /// AM/PM when "12-hour clock" is ticked in Settings → General.
    pub fn time_fmt(&self, secs: bool) -> &'static str {
        match (self.clock_12h, secs) {
            (true, true) => "%-I:%M:%S %p",
            (true, false) => "%-I:%M %p",
            (false, true) => "%H:%M:%S",
            (false, false) => "%H:%M",
        }
    }

    /// An hour of the day (0–23) as the clocks show it: "13:00" or "1 PM".
    pub fn hour_text(&self, h: u32) -> String {
        if !self.clock_12h {
            return format!("{h:02}:00");
        }
        let h12 = if h.is_multiple_of(12) { 12 } else { h % 12 };
        format!("{h12} {}", if h < 12 { "AM" } else { "PM" })
    }
}

impl Default for Config {
    fn default() -> Self {
        Self {
            check_updates: true,
            hour_lines: true,
            eq_presets: vec![],
            peq_presets: vec![],
            plugins_off: vec![],
            plugin_settings: Default::default(),
            language: String::new(),
            clock_12h: false,
            ffmpeg_path: String::new(),
            hear_server: true,
            audio_devices: AudioDevices::default(),
            announce: AnnounceCfg::default(),
            repeat: RepeatCfg::default(),
            dsp: DspConfig::default(),
            categories: vec![Category::default()],
            templates: vec![Template::default()],
            auto_enabled: false,
            auto_template: "Default".into(),
            auto_min_mins: 30,
            ads: vec![],
            ad_breaks: vec![],
            teaser_secs: 0.0,
            export: ExportCfg::default(),
            remote: RemoteCfg::default(),
            mic_gain: 1.0,
            mic_duck: 0.35,
            mic_mode: MicMode::Duck,
            library_folders: vec![],
            crossfade_secs: 3.0,
            fade: crate::fade::SmartFadeConfig::default(),
            volume: 0.9,
            loop_playlist: false,
            random_fill: false,
            repeat_track: false,
            shuffle: false,
            encoders: vec![EncoderConfig::default()],
            azuracast: AzuraConfig::default(),
            carts: vec![CartPad::default(); 24],
            events: vec![],
            rotations: vec![],
            ad_rules: vec![AdRule { id: 1, ..Default::default() }],
            ad_rules_v: 1,
            recording: RecordCfg::default(),
        }
    }
}

impl Config {
    /// The music level while the mic is on, from the mic mode (Pause is handled by the app).
    pub fn mic_duck_level(&self) -> f32 {
        match self.mic_mode {
            MicMode::Duck => self.mic_duck,
            MicMode::Keep => 1.0,
            MicMode::Mute | MicMode::Pause => 0.0,
        }
    }

    fn path() -> PathBuf {
        data_dir().join("config.json")
    }
    pub fn load() -> Self {
        let mut c: Config = std::fs::read_to_string(Self::path()).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default();
        c.carts.resize(24, CartPad::default());
        // the remote API's default port moved from 9000 to 9258; follow it unless someone turned it on
        if !c.remote.enabled && c.remote.port == 9000 {
            c.remote.port = 9258;
        }
        c.migrate_ad_rules();
        c.ensure_ad_ids();
        c
    }

    /// Give every advert a unique id (adverts saved before v0.2.11 have none). Returns whether
    /// anything changed.
    pub fn ensure_ad_ids(&mut self) -> bool {
        let mut seen = std::collections::HashSet::new();
        let mut next = self.ads.iter().map(|a| a.id).max().unwrap_or(0) + 1;
        let mut changed = false;
        for a in &mut self.ads {
            if a.id == 0 || !seen.insert(a.id) {
                a.id = next;
                seen.insert(next);
                next += 1;
                changed = true;
            }
        }
        changed
    }

    /// A new advert with an id not used yet.
    pub fn new_ad(&self) -> Ad {
        Ad { id: self.ads.iter().map(|a| a.id).max().unwrap_or(0) + 1, ..Default::default() }
    }

    /// Put advert `ad` into (or take it out of) the ad break `rule`.
    pub fn set_ad_in_break(&mut self, rule: u64, ad: u64, on: bool) {
        if let Some(r) = self.ad_rules.iter_mut().find(|r| r.id == rule && r.is_break()) {
            r.ad_ids.retain(|x| *x != ad);
            if on {
                r.ad_ids.push(ad);
            }
        }
    }

    /// Remove advert `i` from the list and from the rules that chose it.
    pub fn remove_ad(&mut self, i: usize) {
        if i >= self.ads.len() {
            return;
        }
        let id = self.ads.remove(i).id;
        for r in &mut self.ad_rules {
            r.ad_ids.retain(|x| *x != id);
        }
    }

    /// v0.2.5: song-count rules and commercial breaks became one list of advert / jingle rules.
    pub fn migrate_ad_rules(&mut self) {
        if self.ad_rules_v >= 1 {
            return;
        }
        let mut rules: Vec<AdRule> = std::mem::take(&mut self.rotations)
            .into_iter()
            .map(|r| AdRule {
                name: r.name,
                enabled: r.enabled,
                adverts: r.adverts,
                trigger: Trigger::Songs,
                every_songs: r.every_n,
                folder: r.folder,
                files: r.files,
                count: r.count,
                pick: r.pick,
                next: r.next,
                ..Default::default()
            })
            .collect();
        for b in std::mem::take(&mut self.ad_breaks) {
            rules.push(AdRule {
                name: b.name,
                enabled: b.enabled,
                adverts: true,
                trigger: Trigger::Times,
                times: vec![(b.hour, b.minute)],
                days: b.days,
                use_ad_list: true,
                count: b.max_ads.max(1),
                pick: if b.max_ads == 0 { RotPick::All } else { RotPick::InOrder },
                ..Default::default()
            });
        }
        for (k, r) in rules.iter_mut().enumerate() {
            r.id = k as u64 + 1;
        }
        self.ad_rules.retain(|r| r.enabled || !r.folder.is_empty() || !r.files.is_empty()); // drop the untouched default
        self.ad_rules.extend(rules);
        for (k, r) in self.ad_rules.iter_mut().enumerate() {
            r.id = k as u64 + 1;
        }
        self.ad_rules_v = 1;
    }

    /// A rule id not used yet.
    pub fn new_rule_id(&self) -> u64 {
        self.ad_rules.iter().map(|r| r.id).max().unwrap_or(0) + 1
    }
    /// Save on the background writer (the disk can be slow; the UI and playout must not wait).
    pub fn save(&self) {
        crate::playout::write_json_in_background(Self::path(), self.clone(), true);
    }
}

#[cfg(test)]
mod rule_tests {
    use super::*;
    use chrono::TimeZone;

    fn at(y: i32, mo: u32, d: u32, h: u32, mi: u32) -> DateTime<Local> {
        Local.with_ymd_and_hms(y, mo, d, h, mi, 0).unwrap()
    }

    #[test]
    fn old_rules_and_breaks_become_one_list() {
        let old = r#"{"rotations":[{"name":"Jingles","enabled":true,"adverts":false,"folder":"J","every_n":3,"count":1}],
                      "ad_breaks":[{"name":"Break","enabled":true,"hour":15,"minute":45,"days":[true,true,true,true,true,false,false],"max_ads":0}]}"#;
        let mut c: Config = serde_json::from_str(old).unwrap();
        assert_eq!(c.ad_rules_v, 0);
        c.migrate_ad_rules();
        assert_eq!(c.ad_rules.len(), 2, "the untouched default rule is dropped");
        let (j, b) = (&c.ad_rules[0], &c.ad_rules[1]);
        assert_eq!((j.trigger, j.every_songs, j.folder.as_str()), (Trigger::Songs, 3, "J"));
        assert_eq!((b.trigger, b.times.clone(), b.use_ad_list, b.pick), (Trigger::Times, vec![(15, 45)], true, RotPick::All));
        assert_ne!(j.id, b.id);
        assert!(c.rotations.is_empty() && c.ad_breaks.is_empty());
    }

    #[test]
    fn templates_saved_with_inserts_still_load() {
        // generator inserts ("markers") were removed; old settings still load with everything else
        let old = r#"{"templates":[{"name":"Day","minutes":90,"artist_gap":3,
                      "markers":[{"category":"rule:1","trigger":"Minutes","every_mins":15,"count":1}]}]}"#;
        let c: Config = serde_json::from_str(old).unwrap();
        assert_eq!(c.templates.len(), 1);
        assert_eq!((c.templates[0].name.as_str(), c.templates[0].minutes, c.templates[0].artist_gap), ("Day", 90, 3));
    }

    #[test]
    fn cart_pads_keep_their_colour_and_old_pads_have_none() {
        let old: CartPad = serde_json::from_str(r#"{"label":"ID","path":"/j/id.mp3"}"#).unwrap();
        assert_eq!(old.color, None);
        let pad = CartPad { label: "News in".into(), path: "/j/news.mp3".into(), color: Some([200, 60, 60]) };
        let back: CartPad = serde_json::from_str(&serde_json::to_string(&pad).unwrap()).unwrap();
        assert_eq!((back.label.as_str(), back.color), ("News in", Some([200, 60, 60])));
    }

    #[test]
    fn rules_follow_dates_days_hours_and_intervals() {
        // Tuesday 20 October 2026
        let r = AdRule {
            enabled: true,
            trigger: Trigger::Minutes,
            every_mins: 30,
            on_clock: true,
            from_date: "2026-10-01".into(),
            to_date: "2026-10-31".into(),
            days: [true, true, true, true, true, false, false],
            from_hour: 22,
            to_hour: 6,
            ..Default::default()
        };
        assert!(r.in_force(&at(2026, 10, 20, 23, 0)), "over midnight");
        assert!(r.in_force(&at(2026, 10, 20, 5, 59)));
        assert!(!r.in_force(&at(2026, 10, 20, 12, 0)), "outside the hours");
        assert!(!r.in_force(&at(2026, 10, 24, 23, 0)), "Saturday");
        assert!(!r.in_force(&at(2026, 11, 3, 23, 0)), "after the end date");
        assert!(r.due_now(&at(2026, 10, 20, 23, 30), None));
        assert!(!r.due_now(&at(2026, 10, 20, 23, 31), None));
        let r = AdRule { on_clock: false, every_mins: 120, from_hour: 0, to_hour: 0, ..r };
        assert!(r.due_now(&at(2026, 10, 20, 13, 7), None), "first time");
        assert!(!r.due_now(&at(2026, 10, 20, 14, 7), Some(at(2026, 10, 20, 13, 7))));
        assert!(r.due_now(&at(2026, 10, 20, 15, 7), Some(at(2026, 10, 20, 13, 7))));
        assert!(r.summary().contains("every 2 hours"));
        let t = AdRule { enabled: true, trigger: Trigger::Times, times: vec![(9, 0)], ..Default::default() };
        assert!(t.due_now(&at(2026, 10, 20, 9, 0), None) && !t.due_now(&at(2026, 10, 20, 9, 1), None));
    }

    #[test]
    fn ad_breaks() {
        let mut c = Config { ads: vec![Ad { id: 1, ..Default::default() }, Ad { id: 2, ..Default::default() }], ..Default::default() };
        let mut b = AdRule::new_break(7, (8, 30));
        b.times.push((17, 0));
        b.from_hour = 6;
        b.to_hour = 12;
        assert!(b.is_break());
        assert_eq!(b.clock_times(), Some(vec![(8, 30)]), "17:00 is outside its hours");
        c.ad_rules = vec![b];
        c.set_ad_in_break(7, 2, true);
        c.set_ad_in_break(7, 2, true);
        assert_eq!(c.ad_rules[0].ad_ids, [2]);
        assert!(c.ad_rules[0].plays_ad(&c.ads[1]) && !c.ad_rules[0].plays_ad(&c.ads[0]));
        assert_eq!(c.ad_rules[0].summary(), "1 advert one after the other at 08:30, 17:00 · 06:00–12:00");
        c.set_ad_in_break(7, 2, false);
        assert!(c.ad_rules[0].ad_ids.is_empty());
        let r = AdRule { trigger: Trigger::Minutes, every_mins: 20, on_clock: true, from_hour: 23, to_hour: 0, ..Default::default() };
        assert_eq!(r.clock_times(), Some(vec![(23, 0), (23, 20), (23, 40)]));
        assert_eq!(AdRule { on_clock: false, ..r }.clock_times(), None);
        // a day the rule / advert is in force
        let tue = chrono::NaiveDate::from_ymd_opt(2026, 11, 3).unwrap();
        let ad = Ad { start_date: "2026-11-04".into(), ..Default::default() };
        assert!(!ad.active_on(tue) && ad.active_on(tue.succ_opt().unwrap()));
        let mut b = AdRule::new_break(1, (9, 0));
        b.days[1] = false;
        assert!(!b.on_day(tue) && b.on_day(tue.succ_opt().unwrap()));
    }

    #[test]
    fn old_adverts_get_ids() {
        let old = r#"{"ads":[{"name":"A","path":"a.mp3"},{"name":"B","path":"b.mp3"},{"id":2,"name":"C"}]}"#;
        let mut c: Config = serde_json::from_str(old).unwrap();
        assert!(c.ensure_ad_ids());
        let ids: Vec<u64> = c.ads.iter().map(|a| a.id).collect();
        assert_eq!(ids, [3, 4, 2]);
        assert!(!c.ensure_ad_ids());
        assert_eq!(c.new_ad().id, 5);
        assert_eq!(c.ads[0].label(), "A");
        c.ads[0].advertiser = "Acme".into();
        assert_eq!(c.ads[0].label(), "Acme — A");
    }
}

#[cfg(test)]
mod clock_tests {
    use super::Config;
    use chrono::TimeZone;

    #[test]
    fn twelve_hour_clock() {
        let mut c = Config::default();
        let t = chrono::Local.with_ymd_and_hms(2026, 11, 17, 13, 5, 9).unwrap();
        assert_eq!(t.format(c.time_fmt(true)).to_string(), "13:05:09");
        assert_eq!(c.hour_text(0), "00:00");
        c.clock_12h = true;
        assert_eq!(t.format(c.time_fmt(true)).to_string(), "1:05:09 PM");
        assert_eq!(t.format(c.time_fmt(false)).to_string(), "1:05 PM");
        assert_eq!(c.hour_text(0), "12 AM");
        assert_eq!(c.hour_text(12), "12 PM");
        assert_eq!(c.hour_text(23), "11 PM");
    }
}
