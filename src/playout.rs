//! Station brain: playlists (tabs), every playlist item type, auto-advance + crossfade, hour
//! markers, rotations (jingles/ads), scheduler, encoders and history. Runs on its own thread so
//! automation keeps working even when the window is minimized.

use crate::azuracast::{self, AzuraState};
use crate::config::{data_dir, AzuraConfig, Config};
use crate::dsp::DspConfig;
use crate::engine::{CueSpec, Engine, Status};
use crate::fade::{smart_cues, Cues, FadeMode, Waveform};
pub use crate::items::{ItemKind, PlEntry};
use crate::library::{self, Track};
use crate::live::{self, LogSink};
use crate::scheduler::{ActionKind, Event};
use crate::stream::{self, EncoderHandle};
use chrono::{DateTime, Duration as CDur, Local, NaiveDate, TimeZone};
use parking_lot::Mutex;
use rand::seq::SliceRandom;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::{
    collections::{BTreeSet, HashMap, VecDeque},
    path::{Path, PathBuf},
    sync::{mpsc, Arc},
    thread,
    time::Instant,
};

/// How close to the end of a song a break set to "the nearest song change" is decided: late
/// enough that the song's length is known, early enough to queue it before the mix.
const NEAREST_LOOKAHEAD_SECS: f32 = 20.0;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum PlayState {
    Stopped,
    Playing,
    Paused,
}

/// An advert / jingle break that cuts into the track on air, counting down to its start (see
/// `AdRule::interrupt`). The presenter can play it now, snooze it or skip it.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Default)]
#[serde(default)]
pub struct AdBreak {
    /// the rule's id
    pub rule: u64,
    pub name: String,
    pub adverts: bool,
    /// when it starts (unix seconds)
    pub at: i64,
    /// what will play, picked when the countdown starts
    pub files: Vec<PathBuf>,
    pub titles: Vec<String>,
}

/// What the presenter chose in the countdown popup of an `AdBreak`.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum BreakAct {
    PlayNow,
    /// start it this many minutes from now instead
    Snooze {
        mins: u32,
    },
    /// leave it out this time
    Skip,
}

pub struct HistoryItem {
    pub time: String,
    pub text: String,
    /// song, advert, jingle, voice, speech, time, stream, live, teaser (see `report::KINDS`)
    pub kind: &'static str,
}

#[derive(Clone)]
pub struct LogLine {
    pub time: String,
    pub text: String,
    pub error: bool,
}

/// A playlist tab. The tab that is on air keeps its rows in `Playout::playlist` / `current`;
/// its own slot here stays empty until another tab goes on air.
#[derive(Clone, Default)]
pub struct PlTab {
    pub name: String,
    pub entries: Vec<PlEntry>,
    pub current: Option<usize>,
}

#[derive(Serialize, Deserialize, Default)]
#[serde(default)]
struct SavedTab {
    name: String,
    entries: Vec<PlEntry>,
    current: Option<usize>,
}

#[derive(Serialize, Deserialize, Default)]
#[serde(default)]
struct SavedTabs {
    tabs: Vec<SavedTab>,
    playing: usize,
}

type Encode = Box<dyn FnOnce() -> Option<String> + Send>;

enum WriteJob {
    Write(PathBuf, String),
    /// turned into text on the writer thread (big playlists take a while to serialize)
    Encode(PathBuf, Encode),
    Append(PathBuf, String),
    Flush(mpsc::Sender<()>),
}

fn writer() -> Option<std::sync::MutexGuard<'static, mpsc::Sender<WriteJob>>> {
    use std::sync::OnceLock;
    static TX: OnceLock<std::sync::Mutex<mpsc::Sender<WriteJob>>> = OnceLock::new();
    TX.get_or_init(|| {
        let (tx, rx) = mpsc::channel::<WriteJob>();
        thread::spawn(move || {
            // what each file was last given: an unchanged file isn't written again (the periodic save)
            let mut last: HashMap<PathBuf, u64> = HashMap::new();
            let mut write = |p: PathBuf, d: String| {
                use std::hash::{Hash, Hasher};
                let mut h = std::collections::hash_map::DefaultHasher::new();
                d.hash(&mut h);
                let h = h.finish();
                if last.get(&p) == Some(&h) && p.exists() {
                    return;
                }
                let tmp = p.with_extension("tmp");
                if std::fs::write(&tmp, d).is_ok() && std::fs::rename(&tmp, &p).is_ok() {
                    last.insert(p, h);
                }
            };
            while let Ok(job) = rx.recv() {
                match job {
                    WriteJob::Write(p, d) => write(p, d),
                    WriteJob::Encode(p, f) => {
                        if let Some(d) = f() {
                            write(p, d);
                        }
                    }
                    WriteJob::Append(p, d) => {
                        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&p) {
                            use std::io::Write;
                            let _ = f.write_all(d.as_bytes());
                        }
                    }
                    WriteJob::Flush(done) => {
                        let _ = done.send(());
                    }
                }
            }
        });
        std::sync::Mutex::new(tx)
    })
    .lock()
    .ok()
}

/// Write a file off the playout lock (the disk can be slow; playback and the UI must not wait).
/// Writes go through one thread, in order, and land atomically via a temporary file.
pub(crate) fn write_in_background(path: PathBuf, data: String) {
    let job = match writer() {
        Some(tx) => match tx.send(WriteJob::Write(path, data)) {
            Ok(()) => return,
            Err(mpsc::SendError(job)) => job,
        },
        None => WriteJob::Write(path, data),
    };
    if let WriteJob::Write(path, data) = job {
        let _ = std::fs::write(path, data);
    }
}

/// Like `write_in_background`, but `value` is also turned into JSON on the writer thread, so a
/// big playlist or config never holds up the UI or playback while it is serialized.
pub(crate) fn write_json_in_background<T: Serialize + Send + 'static>(path: PathBuf, value: T, pretty: bool) {
    let encode: Encode = Box::new(move || if pretty { serde_json::to_string_pretty(&value) } else { serde_json::to_string(&value) }.ok());
    let job = match writer() {
        Some(tx) => match tx.send(WriteJob::Encode(path, encode)) {
            Ok(()) => return,
            Err(mpsc::SendError(job)) => job,
        },
        None => WriteJob::Encode(path, encode),
    };
    if let WriteJob::Encode(path, f) = job {
        if let Some(d) = f() {
            let _ = std::fs::write(path, d);
        }
    }
}

/// Add to the end of a file on the background writer (after any writes already queued).
fn append_in_background(path: PathBuf, data: String) {
    let job = match writer() {
        Some(tx) => match tx.send(WriteJob::Append(path, data)) {
            Ok(()) => return,
            Err(mpsc::SendError(job)) => job,
        },
        None => WriteJob::Append(path, data),
    };
    if let WriteJob::Append(path, data) = job {
        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
            use std::io::Write;
            let _ = f.write_all(data.as_bytes());
        }
    }
}

/// Wait until every queued write has reached the disk (used when the program closes).
pub fn flush_writes() {
    let (tx, rx) = mpsc::channel();
    if let Some(w) = writer() {
        if w.send(WriteJob::Flush(tx)).is_err() {
            return;
        }
    }
    let _ = rx.recv_timeout(std::time::Duration::from_secs(10));
}

/// Projected air time of a playlist row.
#[derive(Clone, Copy, Debug)]
pub struct Start {
    pub at: DateTime<Local>,
    /// will be skipped because an hour marker comes first
    pub skipped: bool,
}

fn span_ms(s: f32) -> CDur {
    CDur::milliseconds((s.max(0.0) * 1000.0) as i64)
}

/// See `Playout::starts`.
pub struct Starts<'a> {
    p: &'a Playout,
    out: Vec<Option<Start>>,
    /// the first row not worked out yet
    next: usize,
    /// the first row after the last hour marker
    since: usize,
    /// when row `next` starts
    t: DateTime<Local>,
}

impl Starts<'_> {
    /// When row `r` starts. Exact: an hour marker can skip the rows before it, so rows are worked
    /// out up to the first marker at or after `r`. Rows already worked out are kept, so use one
    /// `Starts` for all the rows of a frame rather than a new one per row.
    pub fn get(&mut self, r: usize) -> Option<Start> {
        self.fill(r);
        self.out.get(r).copied().flatten()
    }

    fn fill(&mut self, r: usize) {
        let pl = &self.p.playlist;
        let n = pl.len();
        if n == 0 {
            return;
        }
        let r = r.min(n - 1);
        if r < self.since && r < self.next {
            return; // worked out, and the marker after it too
        }
        let from = r.max(self.next);
        let end = (from..n).find(|&i| matches!(pl[i].kind, ItemKind::HourMarker { .. })).unwrap_or(r);
        while self.next < n && self.next <= end {
            let i = self.next;
            if let ItemKind::HourMarker { hour, minute, hard, wait } = pl[i].kind {
                let target = marker_target(hour, minute, self.t);
                let late = (self.since..i).find(|&r| self.out[r].is_some_and(|s| s.at > target) && self.p.row_span(&pl[r]) > 0.0);
                if let Some(r0) = late {
                    // rows that would start after the marker time are skipped
                    let resume = if hard { target } else { self.out[r0].unwrap().at };
                    for s in self.out[r0..i].iter_mut().flatten() {
                        s.skipped = true;
                    }
                    self.t = resume;
                } else if wait && self.t < target {
                    self.t = target;
                }
                self.out[i] = Some(Start { at: self.t, skipped: false });
                self.since = i + 1;
            } else {
                self.out[i] = Some(Start { at: self.t, skipped: false });
                self.t += span_ms(self.p.row_span(&pl[i]));
            }
            self.next += 1;
        }
    }
}

enum ScanMsg {
    Progress(usize),
    Done(Vec<Track>),
}

/// A playlist command row that stops the playlist where it is (STOP, or PAUSE).
fn halts(cmd: &str) -> bool {
    matches!(cmd.split_whitespace().next().map(|w| w.to_ascii_uppercase()).as_deref(), Some("STOP") | Some("PAUSE"))
}

/// The date-time a marker for hour:minute refers to, as seen from `reference`
/// (the nearest such time, so 0:00 seen from 23:50 is midnight tomorrow).
/// How far ahead scheduler hour markers are put in the playlist (minutes).
pub const MARKER_LOOKAHEAD_MINS: i64 = 30;

pub fn marker_target(hour: u32, minute: u32, reference: DateTime<Local>) -> DateTime<Local> {
    let naive = reference.date_naive().and_hms_opt(hour.min(23), minute.min(59), 0).unwrap_or_default();
    let mut t = Local.from_local_datetime(&naive).earliest().unwrap_or(reference);
    if t < reference - CDur::hours(12) {
        t += CDur::days(1);
    } else if t > reference + CDur::hours(12) {
        t -= CDur::days(1);
    }
    t
}

/// The first time after `t` (whole minute) that is one of `mins` minutes past an hour.
pub fn next_mark(t: DateTime<Local>, mins: &[u32]) -> DateTime<Local> {
    use chrono::Timelike;
    let base = t.with_second(0).and_then(|x| x.with_nanosecond(0)).unwrap_or(t);
    (1..=61).map(|k| base + CDur::minutes(k)).find(|x| mins.contains(&x.minute())).unwrap_or(base + CDur::days(1))
}

/// A line of an M3U: a RadioMaster special row, or a file that exists (and whether it is a voice track).
#[derive(Serialize, Deserialize)]
pub enum M3uRow {
    Row(PlEntry),
    File(PathBuf, bool),
}

/// Read an M3U and check which of its files exist (reads the disk; call it off the UI thread).
pub fn parse_m3u(path: &Path) -> Vec<M3uRow> {
    let Ok(text) = std::fs::read_to_string(path) else { return vec![] };
    let base = path.parent().map(|p| p.to_path_buf()).unwrap_or_default();
    let mut out = vec![];
    let mut voice = false;
    for line in text.lines().map(str::trim).filter(|l| !l.is_empty()) {
        if line == "#RADIOMASTER-VOICE" {
            voice = true;
            continue;
        }
        if let Some(e) = crate::items::from_m3u_comment(line) {
            out.push(M3uRow::Row(e));
            continue;
        }
        if line.starts_with('#') {
            continue;
        }
        let p = PathBuf::from(line);
        let p = if p.is_absolute() { p } else { base.join(p) };
        if p.exists() {
            out.push(M3uRow::File(p, voice));
        }
        voice = false;
    }
    out
}

/// File paths listed in an .m3u/.m3u8 file (relative paths resolved against its folder).
pub fn m3u_paths(path: &Path) -> Vec<PathBuf> {
    let Ok(text) = std::fs::read_to_string(path) else { return vec![] };
    let base = path.parent().map(|p| p.to_path_buf()).unwrap_or_default();
    text.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .map(|l| {
            let p = PathBuf::from(l);
            if p.is_absolute() {
                p
            } else {
                base.join(p)
            }
        })
        .collect()
}

pub struct Playout {
    pub cfg: Config,
    pub engine: Engine,
    pub library: Vec<Track>,
    pub library_ver: u64,
    lib_index: HashMap<PathBuf, usize>,
    pub scanning: bool,
    pub scan_progress: usize,
    scan_rx: Option<mpsc::Receiver<ScanMsg>>,
    /// rows of the playlist tab that is on air (or, inside `with_tab`, the tab being worked on)
    pub playlist: Vec<PlEntry>,
    pub current: Option<usize>,
    pub state: PlayState,
    pub status: Status,
    triggered_next: bool,
    pub handles: Vec<Option<EncoderHandle>>,
    pub plugins: crate::plugins::Plugins,
    /// hour of the last "hour" plugin event
    plugin_hour: u32,
    /// last state of each encoder, for "encoder" plugin events
    enc_states: Vec<String>,
    pub now_text: Arc<Mutex<String>>,
    pub azura: Arc<Mutex<AzuraState>>,
    azura_shared: Arc<Mutex<AzuraConfig>>,
    pub history: Vec<HistoryItem>,
    /// kind of the item being started (for the play history), when the file alone can't tell
    kind_hint: Option<&'static str>,
    fired: HashMap<usize, String>,
    /// songs since each song-count rule last went off (by rule id)
    songs_since: HashMap<u64, u32>,
    pub notify: Arc<Mutex<String>>,
    last_save: Instant,
    dsp_shared: DspConfig,
    /// minute each timed rule last went off (so it fires once), and when
    rule_fired: HashMap<u64, String>,
    rule_last: HashMap<u64, DateTime<Local>>,
    /// interrupting breaks counting down (on the server when this is a mirror)
    pub breaks: Vec<AdBreak>,
    auto_check: Instant,
    /// cue points per file (manual from the track editor, or computed by smart fading)
    pub cues: HashMap<PathBuf, Cues>,
    cues_dirty: bool,
    /// waveforms analysed so far (most recent kept)
    pub waves: HashMap<PathBuf, Arc<Waveform>>,
    wave_order: Vec<PathBuf>,
    pending: std::collections::HashSet<PathBuf>,
    analyze_tx: mpsc::Sender<PathBuf>,
    analyze_rx: mpsc::Receiver<(PathBuf, Option<Waveform>)>,
    /// background tag writes: (new tags, old tags, result)
    tag_tx: mpsc::Sender<(Track, Track, Result<(), String>)>,
    tag_rx: mpsc::Receiver<(Track, Track, Result<(), String>)>,
    /// cues of the track on air (what the smart trigger follows)
    pub active_cues: Option<Cues>,
    // ---- playlists
    pub tabs: Vec<PlTab>,
    /// index of the tab that is on air
    pub playing_tab: usize,
    /// set when playback starts from a list swapped in by `with_tab`: that tab goes on air
    adopt: bool,
    /// tab whose rows `with_tab` has swapped into `playlist` (its own slot holds the on-air rows meanwhile)
    swapped: Option<usize>,
    pending_tab: Option<usize>,
    // ---- what is on air
    /// file on air (None for streams, line input, pauses…)
    pub on_air: Option<Track>,
    /// text shown in the On Air box
    pub on_air_label: String,
    /// waiting (timed pause / early hour marker) until this time
    pub wait_until: Option<DateTime<Local>>,
    pub wait_label: String,
    /// the rest of a container that is playing
    sub_queue: VecDeque<Track>,
    /// a soft hour marker fired: continue from this row after the current track
    pending_jump: Option<usize>,
    marker_fired: HashMap<(u32, u32), NaiveDate>,
    /// hour markers from scheduler events already put in the playlist (hour, minute, day)
    markers_placed: std::collections::HashSet<(u32, u32, NaiveDate)>,
    /// the minute the scheduler's hour markers were last looked ahead for
    marker_scan: String,
    /// last time each file / artist was played (unix seconds) for repeat protection and "Last played"
    pub plays: HashMap<PathBuf, i64>,
    artist_plays: HashMap<String, i64>,
    plays_dirty: bool,
    // ---- log
    pub log: Vec<LogLine>,
    pub log_sink: LogSink,
    /// speech row already rendered ahead (row|text)
    speech_ready: String,
    // ---- RadioMaster Server
    /// set while this playout mirrors a RadioMaster Server: actions go to the server and nothing is saved here
    pub link: Option<crossbeam_channel::Sender<sync::Cmd>>,
    /// server-only computer and nobody signed in here: the local station is held (no scheduler,
    /// no automatic next track) so nothing goes on air from this computer
    pub held: bool,
    /// jingles playing on the server
    mirror_carts: Vec<PathBuf>,
    /// playlist files the server can't find (a mirror never checks this machine's disk)
    mirror_missing: std::collections::HashSet<PathBuf>,
    /// where a mirror asks the server for waveforms (instead of decoding files it doesn't have)
    remote_waves: Option<crossbeam_channel::Sender<PathBuf>>,
    /// the on-air position the server last reported and when it applies here (counted on between polls)
    mirror_pos: Option<(f32, Instant)>,
    /// the server's clock minus this machine's, in ms (0 when not mirroring)
    pub clock_offset_ms: i64,
    /// files that couldn't be analysed, and why
    wave_errors: HashMap<PathBuf, String>,
    /// lines ever written to the log (how the server's clients follow it)
    pub log_total: u64,
    // ---- show recording
    recorder: Option<crate::recorder::Recorder>,
    /// recording settings that changed, and when (applied once they stay put for a moment)
    rec_pending: Option<(crate::config::RecordCfg, Instant)>,
    /// the server's recorder (when this is a mirror)
    rec_mirror: Option<crate::recorder::RecStatus>,
    /// the last recorder problem written to the log
    rec_error: String,
    // ---- play modes
    /// stop when the item on air ends instead of going on (one-off; cleared when it fires or on Stop)
    pub stop_after: bool,
    /// playback stopped because of "Stop after this track": Play (or Resume) goes on with the row
    /// after the one that ended instead of starting that one again. Cleared when anything starts.
    pub resume_next: bool,
    /// the row Shuffle plays next (picked ahead so "Coming up next" can show it)
    pub shuffle_next: Option<usize>,
}

#[path = "sync.rs"]
pub mod sync;

impl Playout {
    #[allow(dead_code)] // (RadioMaster Server's and the tests')
    pub fn new(engine: Engine, cfg: Config) -> Self {
        Self::new_held(engine, cfg, false)
    }

    /// `held`: a server-only computer (see `Playout::held`); its encoders don't start with the app.
    pub fn new_held(engine: Engine, cfg: Config, held: bool) -> Self {
        std::thread::spawn(live::clean_speech_files);
        let log_sink: LogSink = Arc::new(Mutex::new(vec![]));
        let plugins = crate::plugins::Plugins::new(log_sink.clone(), &cfg.plugins_off, cfg.plugin_settings.clone());
        let library: Vec<Track> =
            std::fs::read_to_string(data_dir().join("library.json")).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default();
        let cues: HashMap<PathBuf, Cues> = std::fs::read_to_string(data_dir().join("cues.json"))
            .ok()
            .and_then(|s| serde_json::from_str::<Vec<(PathBuf, Cues)>>(&s).ok())
            .map(|v| v.into_iter().collect())
            .unwrap_or_default();
        let plays: HashMap<PathBuf, i64> =
            std::fs::read_to_string(data_dir().join("plays.json")).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default();
        let n_enc = cfg.encoders.len();
        let mut p = Self::build(engine, cfg, library, cues, plays, plugins, log_sink);
        p.reindex();
        p.load_tabs();
        p.held = held;
        for i in 0..n_enc {
            if p.cfg.encoders[i].start_with_app && !held {
                p.start_encoder(i);
            }
        }
        p
    }

    fn build(
        engine: Engine,
        cfg: Config,
        library: Vec<Track>,
        cues: HashMap<PathBuf, Cues>,
        plays: HashMap<PathBuf, i64>,
        plugins: crate::plugins::Plugins,
        log_sink: LogSink,
    ) -> Self {
        engine.set_dsp(&cfg.dsp);
        let dsp_shared = cfg.dsp.clone();
        let azura_shared = Arc::new(Mutex::new(cfg.azuracast.clone()));
        let azura = Arc::new(Mutex::new(AzuraState::default()));
        azuracast::spawn_poller(azura_shared.clone(), azura.clone());
        let n_enc = cfg.encoders.len();
        // background analyser: decodes files and builds waveforms for smart fading / the editor
        let (analyze_tx, job_rx) = mpsc::channel::<PathBuf>();
        let (res_tx, analyze_rx) = mpsc::channel::<(PathBuf, Option<Waveform>)>();
        let (tag_tx, tag_rx) = mpsc::channel();
        thread::spawn(move || {
            while let Ok(path) = job_rx.recv() {
                let w = Waveform::analyze(&path).ok();
                if res_tx.send((path, w)).is_err() {
                    break;
                }
            }
        });
        Playout {
            cfg,
            engine,
            library,
            library_ver: 1,
            lib_index: HashMap::new(),
            scanning: false,
            scan_progress: 0,
            scan_rx: None,
            playlist: vec![],
            current: None,
            state: PlayState::Stopped,
            status: Status::default(),
            triggered_next: false,
            handles: (0..n_enc).map(|_| None).collect(),
            now_text: Arc::new(Mutex::new(String::new())),
            azura,
            azura_shared,
            history: vec![],
            kind_hint: None,
            fired: HashMap::new(),
            songs_since: HashMap::new(),
            notify: Arc::new(Mutex::new(String::new())),
            last_save: Instant::now(),
            plugin_hour: chrono::Timelike::hour(&Local::now()),
            enc_states: vec![],
            dsp_shared,
            rule_fired: HashMap::new(),
            rule_last: HashMap::new(),
            breaks: vec![],
            auto_check: Instant::now(),
            cues,
            cues_dirty: false,
            waves: HashMap::new(),
            wave_order: vec![],
            pending: Default::default(),
            analyze_tx,
            analyze_rx,
            tag_tx,
            tag_rx,
            active_cues: None,
            tabs: vec![PlTab { name: "Main".into(), ..Default::default() }],
            playing_tab: 0,
            adopt: false,
            swapped: None,
            pending_tab: None,
            on_air: None,
            on_air_label: String::new(),
            wait_until: None,
            wait_label: String::new(),
            sub_queue: VecDeque::new(),
            pending_jump: None,
            marker_fired: HashMap::new(),
            markers_placed: std::collections::HashSet::new(),
            marker_scan: String::new(),
            plays,
            artist_plays: HashMap::new(),
            plays_dirty: false,
            log: vec![],
            log_sink,
            speech_ready: String::new(),
            plugins,
            link: None,
            held: false,
            mirror_carts: vec![],
            mirror_missing: Default::default(),
            remote_waves: None,
            mirror_pos: None,
            clock_offset_ms: 0,
            wave_errors: HashMap::new(),
            log_total: 0,
            recorder: None,
            rec_pending: None,
            rec_mirror: None,
            rec_error: String::new(),
            stop_after: false,
            resume_next: false,
            shuffle_next: None,
        }
    }

    /// Status-bar message; also written to the log.
    pub fn say(&self, s: impl Into<String>) {
        let s: String = s.into();
        *self.notify.lock() = s.clone();
        self.log_sink.lock().push(s);
    }

    fn drain_log(&mut self) {
        let msgs: Vec<String> = std::mem::take(&mut *self.log_sink.lock());
        for m in msgs {
            let l = m.to_lowercase();
            let error = ["fail", "error", "cannot", "could not", "unsupported", "unknown command"].iter().any(|k| l.contains(k));
            self.log.push(LogLine { time: Local::now().format("%H:%M:%S").to_string(), text: m, error });
            self.log_total += 1;
        }
        let n = self.log.len();
        if n > 500 {
            self.log.drain(0..n - 500);
        }
    }

    // ---------------------------------------------------------------- tick
    pub fn tick(&mut self) {
        if self.link.is_some() {
            // mirroring a server: the server plays and schedules, this copy only shows it
            self.drain_log();
            self.follow_mirror_pos();
            return;
        }
        if self.held {
            self.drain_log();
            return;
        }
        self.drain_scan();
        self.drain_tags();
        self.drain_tag_writes();
        self.drain_log();
        {
            let mut sh = self.azura_shared.lock();
            if *sh != self.cfg.azuracast {
                *sh = self.cfg.azuracast.clone();
            }
        }
        // video files whose sound needs ffmpeg use the one chosen in Settings
        crate::media::set_ffmpeg_choice(&self.cfg.ffmpeg_path);
        let st = self.engine.status();
        let ended = self.engine.take_ended();
        self.status = st.clone();

        self.drain_analysis();

        if let Some(t) = self.pending_tab.take() {
            self.put_tab_on_air(t);
        }

        if self.state == PlayState::Playing {
            let xf = self.cfg.crossfade_secs;
            let teaser = self.cfg.teaser_secs;
            if let Some(until) = self.wait_until {
                // timed pause or early hour marker: silence until the time comes
                if Local::now() >= until {
                    self.wait_until = None;
                    if !self.auto_next(Some(0.0)) {
                        self.state = PlayState::Stopped;
                    }
                }
            } else if ended {
                if !self.auto_next(Some(0.0)) {
                    self.state = PlayState::Stopped;
                }
            } else if self.holds_at_end() {
                // let the item on air play out; the end of it stops playback
            } else if let (Some(c), false, true) = (self.active_cues, self.triggered_next, teaser <= 0.0) {
                // cue-driven (smart or hand-edited) transition: bring the next track in at the mix point;
                // the outgoing track finishes on its own fade / cue out
                if st.pos >= c.mix && c.mix < c.cue_out - 0.01 {
                    self.triggered_next = true;
                    self.auto_next(None); // the outgoing track keeps its own fade
                }
            } else if teaser > 0.0 && !self.triggered_next && st.pos >= teaser {
                self.triggered_next = true;
                self.auto_next(Some(xf.min(2.0)));
            } else if self.active_cues.is_none() && xf > 0.05 && !self.triggered_next && st.total > xf + 1.0 && st.total - st.pos <= xf {
                self.triggered_next = true;
                self.auto_next(Some(xf));
            }
            if self.state == PlayState::Playing {
                self.plan_shuffle();
            }
            if self.state == PlayState::Playing && self.wait_until.is_none() {
                self.check_markers();
                self.prepare_next_speech();
            }
        }

        // scheduler
        let now = Local::now();
        let key = now.format("%Y%m%d%H%M").to_string();
        let due: Vec<(usize, Event)> = self
            .cfg
            .events
            .iter()
            .enumerate()
            .filter(|(i, e)| e.due(&now) && self.fired.get(i) != Some(&key))
            .map(|(i, e)| (i, e.clone()))
            .collect();
        for (i, e) in due {
            self.fired.insert(i, key.clone());
            self.run_event(&e);
        }

        self.timed_rules(now);
        self.place_markers(now);

        // DSP settings → engine
        if self.dsp_shared != self.cfg.dsp {
            self.dsp_shared = self.cfg.dsp.clone();
            self.engine.set_dsp(&self.dsp_shared);
        }

        // auto-playlist: keep the queue filled
        if self.cfg.auto_enabled && self.auto_check.elapsed().as_secs() >= 2 {
            self.auto_check = Instant::now();
            let start = self.current.map(|c| c + 1).unwrap_or(0);
            let mut rem: f32 = self.playlist.iter().skip(start).map(|e| e.est_secs()).sum();
            if self.state == PlayState::Playing {
                rem += (self.status.total - self.status.pos).max(0.0);
            }
            if rem < self.cfg.auto_min_mins as f32 * 60.0 && !self.library.is_empty() {
                let name = self.cfg.auto_template.clone();
                if self.generate_playlist(&name, true) == 0 {
                    self.cfg.auto_enabled = false;
                } else {
                    self.say("Auto-playlist: queue topped up");
                }
            }
        }

        // plugins: commands and messages they sent, the hourly event, encoder changes
        for (id, name, msg) in self.plugins.take_requests() {
            self.plugin_request(&id, &name, &msg);
        }
        let h = chrono::Timelike::hour(&now);
        if h != self.plugin_hour {
            self.plugin_hour = h;
            self.plugin_event("hour", json!({ "hour": h }));
        }
        let states: Vec<String> = self
            .handles
            .iter()
            .map(|h| match h {
                Some(h) => match &h.status.lock().state {
                    crate::stream::EncState::Live => "connected".to_string(),
                    crate::stream::EncState::Error(e) => format!("error: {e}"),
                    crate::stream::EncState::Connecting => "connecting".to_string(),
                    crate::stream::EncState::Idle => "stopped".to_string(),
                },
                None => "stopped".to_string(),
            })
            .collect();
        if states != self.enc_states {
            for (i, st) in states.iter().enumerate() {
                if self.enc_states.get(i) != Some(st) && st != "connecting" && !(self.enc_states.get(i).is_none() && st == "stopped") {
                    let name = self.cfg.encoders.get(i).map(|e| e.name.clone()).unwrap_or_default();
                    self.plugin_event("encoder", json!({ "encoder": i + 1, "name": name, "state": st }));
                }
            }
            self.enc_states = states;
        }

        self.follow_recording();

        if self.last_save.elapsed().as_secs() >= 60 {
            self.save_all();
        }
    }

    // ------------------------------------------------------------- show recording
    /// Start, stop or restart the show recorder to match the settings. A change is applied once it
    /// has stayed the same for a couple of seconds, so typing a folder name doesn't start a file
    /// per key press.
    fn follow_recording(&mut self) {
        let want = &self.cfg.recording;
        let running = self.recorder.as_ref().map(|r| (&r.cfg, r.ffmpeg.as_str()));
        let same = match running {
            Some((c, f)) => want.enabled && c == want && f == self.cfg.ffmpeg_path,
            None => !want.enabled,
        };
        if same {
            self.rec_pending = None;
        } else {
            match &self.rec_pending {
                Some((c, t)) if c == want && t.elapsed() >= std::time::Duration::from_secs(2) => {
                    self.rec_pending = None;
                    self.recorder = None; // stops it (the file it was writing is closed)
                    if want.enabled {
                        self.recorder = Some(crate::recorder::Recorder::start(want.clone(), &self.engine, self.cfg.ffmpeg_path.clone()));
                        self.say(format!("Show recording on: {}", want.folder_path().display()));
                    } else {
                        self.say("Show recording off");
                    }
                }
                Some((c, _)) if c == want => {}
                _ => self.rec_pending = Some((want.clone(), Instant::now())),
            }
        }
        let err = self.recorder.as_ref().map(|r| r.status.lock().error.clone()).unwrap_or_default();
        if err != self.rec_error {
            if !err.is_empty() {
                self.say(format!("Show recording: {err}"));
            }
            self.rec_error = err;
        }
    }

    /// What the show recorder is doing (the server's when this is a mirror); None when it is off.
    pub fn recording(&self) -> Option<crate::recorder::RecStatus> {
        if self.link.is_some() {
            return self.rec_mirror.clone();
        }
        self.recorder.as_ref().map(|r| r.status.lock().clone())
    }

    /// Stop recording here (this machine is connecting to a server, which records instead). It
    /// starts again by itself when this playout runs again with recording on.
    pub fn stop_recording(&mut self) {
        self.recorder = None;
    }

    /// Quitting: stop recording and wait for the last file to be closed (dropping the recorder
    /// only asks its thread to stop, and the process may end before it has).
    pub fn finish_recording(&mut self) {
        if let Some(r) = self.recorder.take() {
            r.finish(std::time::Duration::from_secs(12));
        }
    }

    pub fn save_all(&mut self) {
        if self.link.is_some() {
            return;
        }
        self.cfg.save();
        if self.cues_dirty {
            let v: Vec<(PathBuf, Cues)> = self.cues.iter().map(|(p, c)| (p.clone(), *c)).collect();
            write_json_in_background(data_dir().join("cues.json"), v, false);
            self.cues_dirty = false;
        }
        if self.plays_dirty {
            write_json_in_background(data_dir().join("plays.json"), self.plays.clone(), false);
            self.plays_dirty = false;
        }
        self.save_tabs();
        self.last_save = Instant::now();
    }

    // ------------------------------------------------------- playlist tabs
    fn load_tabs(&mut self) {
        let saved: Option<SavedTabs> = std::fs::read_to_string(data_dir().join("playlists.json"))
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .filter(|t: &SavedTabs| !t.tabs.is_empty());
        let Some(saved) = saved else {
            // first run with tabs: the old single playlist becomes "Main"
            self.load_m3u(&data_dir().join("last.m3u"));
            return;
        };
        let mut tabs: Vec<PlTab> = saved
            .tabs
            .into_iter()
            .map(|t| {
                let current = t.current.filter(|&c| c < t.entries.len());
                PlTab { name: t.name, entries: t.entries, current }
            })
            .collect();
        let playing = saved.playing.min(tabs.len() - 1);
        self.playlist = std::mem::take(&mut tabs[playing].entries);
        self.current = tabs[playing].current.take();
        self.tabs = tabs;
        self.playing_tab = playing;
    }

    pub fn save_tabs(&self) {
        if self.link.is_some() {
            return;
        }
        let tabs = self
            .tabs
            .iter()
            .enumerate()
            .map(|(i, t)| {
                // `slot` keeps this right while `with_tab` has another tab swapped in
                let (entries, current) = match self.slot(i) {
                    None => (&self.playlist, self.current),
                    Some(k) => (&self.tabs[k].entries, self.tabs[k].current),
                };
                SavedTab { name: t.name.clone(), entries: entries.clone(), current }
            })
            .collect();
        write_json_in_background(data_dir().join("playlists.json"), SavedTabs { tabs, playing: self.playing_tab }, false);
    }

    fn swap_tab(&mut self, v: usize) {
        std::mem::swap(&mut self.playlist, &mut self.tabs[v].entries);
        std::mem::swap(&mut self.current, &mut self.tabs[v].current);
    }

    /// Run `f` with tab `v` temporarily in place of the on-air list (so every playlist edit works on
    /// any tab). If `f` starts playback from it, tab `v` becomes the on-air tab. Calls may nest: a
    /// nested call for the tab already swapped in runs in place, any other tab is swapped in properly.
    pub fn with_tab<R>(&mut self, v: usize, f: impl FnOnce(&mut Self) -> R) -> R {
        if v >= self.tabs.len() {
            return f(self);
        }
        match self.swapped {
            // already working on tab v (e.g. a dialog drawn inside `with_tab` inserting rows)
            Some(s) if s == v => return f(self),
            Some(s) => {
                // put the on-air rows back where they belong, work on v, then swap s in again
                self.swap_tab(s);
                self.swapped = None;
                let r = self.with_tab(v, f);
                if s != self.playing_tab && s < self.tabs.len() {
                    self.swap_tab(s);
                    self.swapped = Some(s);
                }
                return r;
            }
            None => {}
        }
        if v == self.playing_tab {
            self.adopt = false;
            return f(self);
        }
        let old = self.playing_tab;
        self.swap_tab(v);
        self.swapped = Some(v);
        self.adopt = false;
        let r = f(self);
        self.swapped = None;
        if self.adopt {
            // tab v is now on air; the previous on-air list moves back into its own slot
            let e = std::mem::take(&mut self.tabs[v].entries);
            let c = self.tabs[v].current.take();
            self.tabs[old].entries = e;
            self.tabs[old].current = c;
            self.playing_tab = v;
        } else {
            self.swap_tab(v);
        }
        self.adopt = false;
        r
    }

    /// Slot in `tabs` that holds tab `i`'s rows, or None when they are in `playlist`.
    fn slot(&self, i: usize) -> Option<usize> {
        match self.swapped {
            Some(s) if i == s => None,
            Some(s) if i == self.playing_tab => Some(s),
            _ if i == self.playing_tab => None,
            _ => Some(i),
        }
    }

    /// Rows of any tab (read only).
    pub fn tab_rows(&self, i: usize) -> &[PlEntry] {
        match self.slot(i) {
            None => &self.playlist,
            Some(k) => self.tabs.get(k).map(|t| t.entries.as_slice()).unwrap_or(&[]),
        }
    }

    pub fn tab_len(&self, i: usize) -> usize {
        self.tab_rows(i).len()
    }

    pub fn tab_secs(&self, i: usize) -> f32 {
        self.tab_rows(i).iter().map(|x| x.est_secs()).sum()
    }

    pub fn new_tab(&mut self, name: Option<String>) -> usize {
        let used: std::collections::HashSet<String> = self.tabs.iter().map(|t| t.name.clone()).collect();
        let name = name.unwrap_or_else(|| (1..).map(|n| format!("PL{n}")).find(|n| !used.contains(n)).unwrap());
        self.tabs.push(PlTab { name, ..Default::default() });
        self.tabs.len() - 1
    }

    pub fn duplicate_tab(&mut self, i: usize) -> usize {
        let entries: Vec<PlEntry> = self.tab_rows(i).iter().map(|e| e.fresh()).collect();
        let name = format!("{} copy", self.tabs[i].name);
        self.tabs.push(PlTab { name, entries, current: None });
        self.tabs.len() - 1
    }

    /// Close a tab. The on-air tab and the last remaining tab can't be closed.
    pub fn close_tab(&mut self, i: usize) -> bool {
        if i == self.playing_tab || self.tabs.len() <= 1 || i >= self.tabs.len() {
            return false;
        }
        self.tabs.remove(i);
        if i < self.playing_tab {
            self.playing_tab -= 1;
        }
        true
    }

    /// Append rows to any tab (the on-air one included).
    pub fn append_to_tab(&mut self, i: usize, rows: Vec<PlEntry>) {
        match self.slot(i) {
            None => self.playlist.extend(rows),
            Some(k) => {
                if let Some(t) = self.tabs.get_mut(k) {
                    t.entries.extend(rows);
                }
            }
        }
    }

    /// Move tab `from` to position `to` in the tab strip.
    pub fn move_tab(&mut self, from: usize, to: usize) {
        if from >= self.tabs.len() || to >= self.tabs.len() || from == to {
            return;
        }
        let t = self.tabs.remove(from);
        self.tabs.insert(to, t);
        let p = self.playing_tab;
        self.playing_tab = if p == from {
            to
        } else if from < p && to >= p {
            p - 1
        } else if from > p && to <= p {
            p + 1
        } else {
            p
        };
    }

    /// Put another playlist on air, continuing from its first unplayed row.
    pub fn put_tab_on_air(&mut self, i: usize) {
        if self.forward(|_| sync::Cmd::TabOnAir { tab: i }) {
            return;
        }
        if i >= self.tabs.len() {
            return;
        }
        let xf = if self.state == PlayState::Playing { self.cfg.crossfade_secs } else { 0.0 };
        self.with_tab(i, |c| {
            let from = c.current.filter(|&r| r < c.playlist.len()).unwrap_or(0);
            let start = (from..c.playlist.len())
                .find(|&r| !c.playlist[r].played)
                .or_else(|| (0..c.playlist.len()).find(|&r| !c.playlist[r].played))
                .unwrap_or(0);
            c.play_index(start, xf);
        });
    }

    // ------------------------------------------------------------ transport
    fn next_index(&mut self) -> Option<usize> {
        let n = self.playlist.len();
        if let Some(m) = self.pending_jump.take() {
            if m < n {
                return Some(m);
            }
        }
        if self.cfg.shuffle {
            if let Some(i) = self.take_shuffle_pick() {
                return Some(i);
            }
            // every row has played: Loop starts a new shuffled round
            if self.cfg.loop_playlist && n > 0 {
                self.playlist.iter_mut().for_each(|e| e.played = false);
                if let Some(i) = self.take_shuffle_pick() {
                    return Some(i);
                }
            }
            return self.fill_from_library();
        }
        let nxt = match self.current {
            Some(c) if c + 1 < n => Some(c + 1),
            None if n > 0 => Some(0),
            _ => None,
        };
        if nxt.is_some() {
            return nxt;
        }
        if self.cfg.loop_playlist && n > 0 {
            self.playlist.iter_mut().for_each(|e| e.played = false);
            return Some(0);
        }
        self.fill_from_library()
    }

    /// "Auto-fill from library": a random library track added at the end.
    fn fill_from_library(&mut self) -> Option<usize> {
        if self.cfg.random_fill {
            if let Some(t) = self.library.choose(&mut rand::thread_rng()).cloned() {
                self.playlist.push(PlEntry::file(t));
                return Some(self.playlist.len() - 1);
            }
        }
        None
    }

    /// Rows Shuffle may pick: ones not played yet that play something. Commands, events, pauses,
    /// comments and hour rows keep their place and are never picked (hour markers still go off on
    /// time, as they do without Shuffle).
    fn shuffle_candidates(&self) -> Vec<usize> {
        self.playlist
            .iter()
            .enumerate()
            .filter(|&(i, e)| {
                !e.played
                    && Some(i) != self.current
                    && !matches!(
                        e.kind,
                        ItemKind::Command(_)
                            | ItemKind::Comment(_)
                            | ItemKind::Pause(_)
                            | ItemKind::HourMarker { .. }
                            | ItemKind::HourInfo { .. }
                            | ItemKind::Event { .. }
                    )
            })
            .map(|(i, _)| i)
            .collect()
    }

    /// The row Shuffle plays next: the one picked ahead if it can still play, or a new random pick.
    fn take_shuffle_pick(&mut self) -> Option<usize> {
        let cands = self.shuffle_candidates();
        match self.shuffle_next.take() {
            Some(i) if cands.contains(&i) => Some(i),
            _ => cands.choose(&mut rand::thread_rng()).copied(),
        }
    }

    /// Keep Shuffle's next pick up to date (so "Coming up next" and pre-analysis know it).
    fn plan_shuffle(&mut self) {
        if !self.cfg.shuffle {
            self.shuffle_next = None;
            return;
        }
        let cands = self.shuffle_candidates();
        if self.shuffle_next.is_some_and(|i| cands.contains(&i)) {
            return;
        }
        self.shuffle_next = cands.choose(&mut rand::thread_rng()).copied();
        if let Some(n) = self.shuffle_next.and_then(|i| self.playlist.get(i)).filter(|e| e.is_file()).map(|e| e.track.path.clone()) {
            self.request_analysis(&n);
        }
    }

    /// The row that plays after the one on air, as far as it can be known (None: the queue is
    /// empty, or Shuffle hasn't picked yet). Comments and hour markers are passed over.
    pub fn upcoming(&self) -> Option<usize> {
        if self.cfg.repeat_track && !self.resume_next && self.current.and_then(|c| self.playlist.get(c)).is_some_and(|e| e.is_file()) {
            return self.current;
        }
        if self.cfg.shuffle {
            return self.shuffle_next.filter(|&i| i < self.playlist.len());
        }
        let from = self.current.map(|i| i + 1).unwrap_or(0);
        (from..self.playlist.len()).find(|&i| !matches!(self.playlist[i].kind, ItemKind::Comment(_) | ItemKind::HourMarker { .. }))
    }

    /// Turn "Stop after this track" on or off.
    pub fn set_stop_after(&mut self, on: bool) {
        if self.forward(|_| sync::Cmd::StopAfter { on }) {
            self.stop_after = on;
            return;
        }
        if self.stop_after != on {
            self.stop_after = on;
            self.say(if on { "Playback will stop after this track" } else { "Playback will carry on after this track" });
        }
    }

    /// Turn "Stop after every track" (live assist) on or off. It's a station setting, so a
    /// connected app sends it to the server with the rest of the settings.
    pub fn set_stop_every(&mut self, on: bool) {
        if self.cfg.stop_every != on {
            self.cfg.stop_every = on;
            if self.link.is_none() {
                self.say(if on {
                    "Stop after every track is on: each item plays out and the next one waits for Play"
                } else {
                    "Stop after every track is off: the playlist carries on by itself"
                });
            }
        }
    }

    /// True when the item on air must play to its very end instead of mixing into the next row:
    /// Stop after this track / every track, or the next row is a STOP or PAUSE command
    /// (or a timed pause), which only makes sense once the item has finished.
    fn holds_at_end(&self) -> bool {
        if self.stop_after || self.cfg.stop_every {
            return true;
        }
        if !self.sub_queue.is_empty() || self.pending_jump.is_some() || self.cfg.repeat_track {
            return false;
        }
        self.upcoming().and_then(|i| self.playlist.get(i)).is_some_and(|e| match &e.kind {
            ItemKind::Command(c) => halts(c),
            ItemKind::Pause(_) => true,
            _ => false,
        })
    }

    /// The item on air ended (or reached its mix point) by itself: decide what comes next.
    /// Checked in this order, first match wins:
    /// 1. Stop after this track / every track: nothing more starts (the one-off flag turns itself
    ///    off, the every-track setting stays on);
    /// 2. a due soft hour marker (`pending_jump`) or the rest of a container (`sub_queue`);
    /// 3. Repeat track: the same file row again;
    /// 4. the usual next row (Shuffle, Loop and Auto-fill are handled in `next_index`).
    ///
    /// The Next button doesn't come through here, so it always moves on. False when nothing plays.
    fn auto_next(&mut self, old_fade: Option<f32>) -> bool {
        if self.stop_after || self.cfg.stop_every {
            // a container row still has files to play: those belong to the same item
            if self.cfg.stop_every && !self.stop_after {
                while let Some(t) = self.sub_queue.pop_front() {
                    if self.play_file(&t, old_fade) {
                        return true;
                    }
                }
            }
            self.stop_after = false;
            self.resume_next = true;
            self.say("Stopped after the track, as asked. Press Play or Resume to go on with the next one");
            return false;
        }
        // Repeat only replays a plain file row, and only when nothing else is owed first:
        // - `pending_jump`: a soft hour marker went off during this track and must take over now;
        // - `sub_queue`: the row on air is a container that still has files to play.
        // In both cases `advance_inner` plays those, and repeat resumes on the next file that ends.
        if self.cfg.repeat_track && self.pending_jump.is_none() && self.sub_queue.is_empty() {
            if let Some(c) = self.current.filter(|&c| self.playlist.get(c).is_some_and(|e| e.is_file())) {
                if self.start_index(c, old_fade) {
                    return true;
                }
            }
        }
        self.advance_inner(old_fade)
    }

    /// Move to the next playable item. Returns false if nothing could be started.
    pub fn advance(&mut self, xfade: f32) -> bool {
        self.advance_inner(Some(xfade))
    }

    fn advance_inner(&mut self, old_fade: Option<f32>) -> bool {
        self.wait_until = None;
        // the rest of a container comes first
        while let Some(t) = self.sub_queue.pop_front() {
            if self.play_file(&t, old_fade) {
                return true;
            }
        }
        // comments, commands and late hour markers are passed over without playing anything
        for _ in 0..256 {
            match self.next_index() {
                Some(i) => {
                    if self.start_index(i, old_fade) {
                        return true;
                    }
                    if self.halted_at_row() {
                        return false; // a STOP / PAUSE row: nothing more starts
                    }
                }
                None => return false,
            }
        }
        false
    }

    /// The row just started was a STOP or PAUSE command that stopped playback there
    /// (`start_index` clears `resume_next`, and the command sets it again).
    fn halted_at_row(&self) -> bool {
        self.state == PlayState::Stopped && self.resume_next
    }

    /// Play a row now (double-click / Play).
    pub fn play_index(&mut self, i: usize, xfade: f32) -> bool {
        if self.forward(|tab| sync::Cmd::PlayIndex { tab, row: i, xfade }) {
            return true;
        }
        self.sub_queue.clear();
        self.pending_jump = None;
        self.wait_until = None;
        if self.start_index(i, Some(xfade)) {
            return true;
        }
        if self.halted_at_row() {
            return true; // a STOP / PAUSE row did what it says
        }
        // the row itself plays nothing (comment, command…): carry on with what follows it
        self.advance(xfade)
    }

    fn start_index(&mut self, i: usize, old_fade: Option<f32>) -> bool {
        if i >= self.playlist.len() {
            return false;
        }
        self.current = Some(i);
        self.resume_next = false;
        self.playlist[i].played = true;
        let e = self.playlist[i].clone();
        let xf = old_fade.unwrap_or(0.0);
        self.kind_hint = None;
        let ok = match e.kind.clone() {
            ItemKind::Track | ItemKind::VoiceTrack => {
                self.kind_hint = matches!(e.kind, ItemKind::VoiceTrack).then_some("voice");
                if self.play_file(&e.track, old_fade) {
                    self.apply_rotations(i, &e.track);
                    if let Some(n) = self.playlist.get(i + 1).filter(|x| x.is_file()).map(|x| x.track.path.clone()) {
                        self.request_analysis(&n); // pre-analyse the next track
                    }
                    true
                } else {
                    false
                }
            }
            ItemKind::Url { url, secs } => {
                let src = live::url_source(&url, self.log_sink.clone());
                let spec = CueSpec { cue_out: (secs > 0.0).then_some(secs), ..Default::default() };
                self.engine.play_source(Box::new(src), None, secs, spec, Some(xf), true);
                self.kind_hint = Some("stream");
                self.started_other(e.title());
                true
            }
            ItemKind::LineIn { secs } => {
                let src = live::line_source(&self.cfg.audio_devices.input, self.log_sink.clone());
                let spec = CueSpec { cue_out: (secs > 0.0).then_some(secs), ..Default::default() };
                self.engine.play_source(Box::new(src), None, secs, spec, Some(xf), true);
                self.kind_hint = Some("live");
                self.started_other(e.title());
                true
            }
            // STOP / PAUSE rows stop the playlist there; Play (or Resume) goes on with the row after.
            // (Run as station commands they'd let the loop in `advance_inner` start the next row
            // straight away, and Play would land on the STOP row again.)
            ItemKind::Command(c) if halts(&c) => {
                self.say(format!("Command: {}", c.trim()));
                self.halt_here();
                false
            }
            ItemKind::Command(c) => {
                self.run_command(&c);
                false
            }
            ItemKind::Pause(secs) => {
                self.engine.stop(xf.max(0.3));
                self.start_wait(Local::now() + CDur::milliseconds((secs.max(0.0) * 1000.0) as i64), e.title());
                true
            }
            ItemKind::Teaser { count, secs } => {
                let parts: Vec<(PathBuf, f32)> = self
                    .playlist
                    .iter()
                    .skip(i + 1)
                    .filter(|x| x.is_file())
                    .take(count.max(1) as usize)
                    .map(|x| (x.track.path.clone(), x.track.duration * 0.35))
                    .collect();
                match live::teaser_source(&parts, secs) {
                    Ok(src) => {
                        self.engine.play_source(src, None, parts.len() as f32 * secs, CueSpec::default(), Some(xf), false);
                        self.kind_hint = Some("teaser");
                        self.started_other(e.title());
                        true
                    }
                    Err(err) => {
                        self.say(format!("Teaser skipped: {err}"));
                        false
                    }
                }
            }
            ItemKind::TimeAnnounce => {
                let text = live::announce_text(&self.cfg.announce.template, &Local::now());
                let a = &self.cfg.announce;
                let src = live::announce_source(
                    text.clone(),
                    a.folder.clone(),
                    a.voice.clone(),
                    a.rate,
                    data_dir().join("tmp").join("time.wav"),
                    self.log_sink.clone(),
                );
                self.engine.play_source(Box::new(src), None, 0.0, CueSpec::default(), Some(xf), true);
                self.kind_hint = Some("time");
                self.started_other(format!("Time announcement — {text}"));
                true
            }
            ItemKind::Comment(_) | ItemKind::HourInfo { .. } => false,
            ItemKind::Event { action, path, arg } => self.row_event(i, action, &path, arg, &e.title()),
            ItemKind::Tts { text, voice, rate, opts } => {
                let (said, v) = self.speech_for(&text, &voice, rate, &opts, i);
                let src = live::speech_source(said.clone(), v, opts, self.log_sink.clone());
                // speech has pauses between lines: never cut it short with silence trimming
                self.engine.play_source(Box::new(src), None, e.est_secs(), CueSpec::default(), Some(xf), true);
                self.kind_hint = Some("speech");
                self.started_other(format!("Speech — {}", said.lines().next().unwrap_or("")));
                true
            }
            ItemKind::Container { items, random } => {
                let mut files: Vec<PathBuf> = items.into_iter().filter(|p| p.exists()).collect();
                if files.is_empty() {
                    self.say(format!("{}: no playable files", e.title()));
                    false
                } else if random {
                    let pick = files.choose(&mut rand::thread_rng()).cloned().unwrap();
                    let t = self.entry_for(&pick).track;
                    self.play_file(&t, old_fade)
                } else {
                    let first = files.remove(0);
                    let t = self.entry_for(&first).track;
                    if self.play_file(&t, old_fade) {
                        self.sub_queue = files.iter().map(|p| self.entry_for(p).track).collect();
                        true
                    } else {
                        false
                    }
                }
            }
            ItemKind::TrackList { source } => match self.pick_from_list(&source) {
                Some(t) => self.play_file(&t, old_fade),
                None => {
                    self.say(format!("{}: nothing to play", e.title()));
                    false
                }
            },
            ItemKind::HourMarker { hour, minute, wait, .. } => {
                let now = Local::now();
                let target = marker_target(hour, minute, now);
                self.marker_fired.insert((hour, minute), target.date_naive());
                if wait && now < target {
                    self.engine.stop(xf.max(0.5));
                    self.start_wait(target, format!("Waiting for {}", e.title()));
                    true
                } else {
                    false
                }
            }
        };
        if ok {
            self.adopt = true; // started: if this list was swapped in by `with_tab`, it is now on air
        }
        ok
    }

    /// Start an audio file with its cue points (smart or hand-edited).
    fn play_file(&mut self, t: &Track, old_fade: Option<f32>) -> bool {
        let cues = self.cues_for(&t.path);
        let spec = match cues {
            Some(c) => CueSpec {
                cue_in: c.cue_in,
                cue_out: Some(c.cue_out),
                fade_in: c.fade_in,
                fade_out_at: Some(c.fade_out),
                gain_db: c.gain_db,
            },
            None => CueSpec { fade_in: old_fade.unwrap_or(0.0), ..Default::default() },
        };
        // a manual "play" (old_fade = Some) still lets the previous track fade normally
        if let Err(e) = self.engine.play_cued(&t.path, t.duration, spec, old_fade) {
            self.say(format!("Cannot play {}: {e}", t.path.display()));
            return false;
        }
        self.active_cues = cues;
        self.request_analysis(&t.path);
        let text = t.label();
        self.on_air = Some(t.clone());
        let kind = self.kind_hint.take().unwrap_or_else(|| self.kind_of(&t.path));
        self.after_start(text.clone());
        self.log_history(&text, kind, Some(&t.path), t.duration);
        self.push_metadata(&text);
        self.export_now(t);
        let now = Local::now().timestamp();
        self.plays.insert(t.path.clone(), now);
        if !t.artist.trim().is_empty() {
            self.artist_plays.insert(t.artist.trim().to_lowercase(), now);
        }
        self.plays_dirty = true;
        let advert =
            crate::plugin_ads::advert_for(&self.cfg, &t.path).map(|a| json!({ "id": a.id, "name": a.name, "advertiser": a.advertiser }));
        let data = json!({
            "title": t.title, "artist": t.artist, "album": t.album, "genre": t.genre, "year": t.year,
            "path": t.path.to_string_lossy(), "duration": t.duration, "text": text, "kind": kind, "advert": advert,
        });
        self.plugin_event("track_started", data);
        true
    }

    /// Send an event to the plugins.
    pub fn plugin_event(&mut self, event: &str, data: serde_json::Value) {
        let off = self.cfg.plugins_off.clone();
        self.plugins.emit(event, data, &off);
    }

    /// A JSON message (or station command) a plugin sent: see PLUGINS.md.
    fn plugin_request(&mut self, id: &str, name: &str, m: &serde_json::Value) {
        let text = |k: &str| m.get(k).and_then(|v| v.as_str()).unwrap_or_default().to_string();
        let off = self.cfg.plugins_off.clone();
        match m.get("do").and_then(|v| v.as_str()).unwrap_or_default() {
            "command" => {
                let cmd = text("text");
                self.say(format!("{name}: {cmd}"));
                self.run_command(&cmd);
            }
            "notify" => self.say(format!("{name}: {}", text("text"))),
            "get" => {
                let what = text("what");
                let data = self.plugin_state(&what, m);
                let request = m.get("request").cloned().unwrap_or(serde_json::Value::Null);
                self.plugins.send(id, "reply", json!({ "request": request, "what": what, "data": data }), &off);
            }
            "insert" => {
                // {"do":"insert","paths":[…],"at":"next"|"end","playlist":"name"}
                let paths: Vec<PathBuf> = m
                    .get("paths")
                    .and_then(|v| v.as_array())
                    .map(|a| a.iter().filter_map(|p| p.as_str()).map(PathBuf::from).filter(|p| p.exists()).collect())
                    .unwrap_or_default();
                if paths.is_empty() {
                    self.say(format!("{name}: insert: none of those files were found"));
                    return;
                }
                let tab = match text("playlist") {
                    t if t.is_empty() => Some(self.playing_tab),
                    t => self.tabs.iter().position(|x| x.name.eq_ignore_ascii_case(t.trim())),
                };
                let Some(tab) = tab else {
                    self.say(format!("{name}: insert: no playlist called \"{}\"", text("playlist")));
                    return;
                };
                let next = text("at") != "end";
                self.with_tab(tab, |p| if next { p.insert_next(paths) } else { p.add_paths(paths) });
            }
            what @ ("advert" | "remove_advert" | "ad_break" | "remove_ad_break") => {
                use crate::plugin_ads as pa;
                let done = match what {
                    "advert" => pa::set_advert(&mut self.cfg, m),
                    "remove_advert" => pa::remove_advert(&mut self.cfg, m),
                    "ad_break" => pa::set_break(&mut self.cfg, m),
                    _ => pa::remove_break(&mut self.cfg, m),
                };
                let data = match done {
                    Ok(d) => {
                        let verb = if d.get("removed").is_some() { "removed" } else { "saved" };
                        let kind = if what.ends_with("advert") { "advert" } else { "ad break" };
                        self.say(format!("{name}: {kind} {verb}: {}", d["name"].as_str().unwrap_or_default()));
                        if self.link.is_none() && !cfg!(test) {
                            self.cfg.save();
                        }
                        d
                    }
                    Err(e) => {
                        self.say(format!("{name}: {what}: {e}"));
                        json!({ "error": e })
                    }
                };
                if let Some(request) = m.get("request") {
                    self.plugins.send(id, "reply", json!({ "request": request, "what": what, "data": data }), &off);
                }
            }
            other => self.say(format!("{name}: unknown message \"{other}\"")),
        }
    }

    /// What a plugin can ask for with {"do":"get","what":…}.
    fn plugin_state(&self, what: &str, m: &serde_json::Value) -> serde_json::Value {
        let row = |p: &Self, i: usize, e: &PlEntry| {
            json!({
                "row": i,
                "title": e.track.title,
                "artist": e.track.artist,
                "label": e.title(),
                "path": if e.is_file() { e.track.path.to_string_lossy().to_string() } else { String::new() },
                "kind": if e.is_file() { p.kind_of(&e.track.path) } else { "item" },
                "duration": p.row_span(e),
                "played": e.played,
            })
        };
        match what {
            "status" => {
                let state = match self.state {
                    PlayState::Playing => "playing",
                    PlayState::Paused => "paused",
                    PlayState::Stopped => "stopped",
                };
                let t = self.on_air.clone().unwrap_or_default();
                json!({
                    "state": state,
                    "on_air": self.on_air_text(),
                    "title": t.title,
                    "artist": t.artist,
                    "album": t.album,
                    "path": t.path.to_string_lossy(),
                    "position": self.status.pos,
                    "duration": self.status.total,
                    "volume": (self.cfg.volume * 100.0).round(),
                    "playlist": self.tabs.get(self.playing_tab).map(|t| t.name.clone()).unwrap_or_default(),
                    "row": self.current,
                    "next": self.upcoming().and_then(|i| self.playlist.get(i)).map(|e| e.title()),
                    "stop_after": self.stop_after,
                    "stop_every": self.cfg.stop_every,
                    "shuffle": self.cfg.shuffle,
                    "repeat_track": self.cfg.repeat_track,
                    "loop": self.cfg.loop_playlist,
                })
            }
            "playlist" => {
                // the playlist on air, or the one named in "playlist"
                let name = m.get("playlist").and_then(|v| v.as_str()).unwrap_or_default();
                let tab = if name.is_empty() {
                    Some(self.playing_tab)
                } else {
                    self.tabs.iter().position(|t| t.name.eq_ignore_ascii_case(name.trim()))
                };
                match tab {
                    Some(t) => json!({
                        "name": self.tabs[t].name,
                        "on_air": t == self.playing_tab,
                        "current": if t == self.playing_tab { self.current } else { self.tabs[t].current },
                        "rows": self.tab_rows(t).iter().enumerate().map(|(i, e)| row(self, i, e)).collect::<Vec<_>>(),
                    }),
                    None => serde_json::Value::Null,
                }
            }
            "playlists" => json!(self
                .tabs
                .iter()
                .enumerate()
                .map(|(i, t)| json!({ "name": t.name, "on_air": i == self.playing_tab, "rows": self.tab_len(i) }))
                .collect::<Vec<_>>()),
            "history" => json!(self
                .history
                .iter()
                .rev()
                .take(100)
                .map(|h| json!({ "time": h.time, "text": h.text, "kind": h.kind }))
                .collect::<Vec<_>>()),
            "carts" => json!(self
                .cfg
                .carts
                .iter()
                .enumerate()
                .map(|(i, c)| json!({ "pad": i + 1, "label": c.label, "path": c.path }))
                .collect::<Vec<_>>()),
            "encoders" => json!(self
                .cfg
                .encoders
                .iter()
                .enumerate()
                .map(|(i, e)| json!({ "encoder": i + 1, "name": e.name, "state": self.enc_states.get(i).cloned().unwrap_or_else(|| "stopped".into()) }))
                .collect::<Vec<_>>()),
            "templates" => json!(self.cfg.templates.iter().map(|t| t.name.clone()).collect::<Vec<_>>()),
            "rules" => json!(self.cfg.ad_rules.iter().map(|r| r.name.clone()).collect::<Vec<_>>()),
            "adverts" => crate::plugin_ads::adverts(&self.cfg),
            "ad_breaks" => crate::plugin_ads::breaks(&self.cfg),
            "ad_plays" => crate::plugin_ads::plays(&self.cfg, &crate::plays::load(), m).unwrap_or_else(|e| json!({ "error": e })),
            "library" => {
                // {"search": "words"}: up to 200 tracks whose artist, title, album or genre has every word
                let words: Vec<String> = m
                    .get("search")
                    .and_then(|v| v.as_str())
                    .unwrap_or_default()
                    .to_lowercase()
                    .split_whitespace()
                    .map(String::from)
                    .collect();
                json!(self
                    .library
                    .iter()
                    .filter(|t| {
                        let hay = format!("{} {} {} {}", t.artist, t.title, t.album, t.genre).to_lowercase();
                        words.iter().all(|w| hay.contains(w.as_str()))
                    })
                    .take(200)
                    .map(|t| json!({ "title": t.title, "artist": t.artist, "album": t.album, "genre": t.genre, "year": t.year, "path": t.path.to_string_lossy(), "duration": t.duration }))
                    .collect::<Vec<_>>())
            }
            _ => json!({ "error": format!("unknown \"what\": {what} (status, playlist, playlists, history, carts, encoders, templates, rules, library, adverts, ad_breaks, ad_plays)") }),
        }
    }

    /// Something other than a file started (stream, line input, teaser…).
    fn started_other(&mut self, label: String) {
        self.active_cues = None;
        self.on_air = None;
        self.after_start(label.clone());
        let kind = self.kind_hint.take().unwrap_or("other");
        self.log_history(&label, kind, None, 0.0);
        self.push_metadata(&label);
        self.plugin_event("item_started", json!({ "text": label, "title": label }));
    }

    fn after_start(&mut self, label: String) {
        self.state = PlayState::Playing;
        self.triggered_next = false;
        self.wait_until = None;
        self.on_air_label = label.clone();
        *self.now_text.lock() = label.clone();
    }

    /// Whether a file is an advert, a jingle or a song (for the play history and reports).
    /// What a file is in the play history (and the reports): adverts from the Adverts list or an
    /// advert rule, jingles from the cart wall or a jingle rule, anything else is a song.
    pub fn kind_of(&self, path: &Path) -> &'static str {
        let in_rule = |adverts: bool| {
            self.cfg.ad_rules.iter().filter(|r| r.adverts == adverts && !(r.adverts && r.use_ad_list)).any(|r| {
                if !r.files.is_empty() {
                    r.files.iter().any(|f| Path::new(f) == path)
                } else {
                    !r.folder.trim().is_empty() && path.starts_with(r.folder.trim())
                }
            })
        };
        if self.cfg.ads.iter().any(|a| Path::new(&a.path) == path) || in_rule(true) {
            "advert"
        } else if self.cfg.carts.iter().any(|c| Path::new(&c.path) == path) || in_rule(false) {
            "jingle"
        } else {
            "song"
        }
    }

    fn start_wait(&mut self, until: DateTime<Local>, label: String) {
        self.active_cues = None;
        self.on_air = None;
        self.on_air_label = String::new();
        self.state = PlayState::Playing;
        self.triggered_next = false;
        self.wait_until = Some(until);
        self.wait_label = label;
    }

    /// Hour markers: when a marker's time arrives while earlier rows are still playing,
    /// a hard marker cuts in now and a soft one continues from the marker after the current track.
    fn check_markers(&mut self) {
        let now = Local::now();
        let from = self.current.map(|c| c + 1).unwrap_or(0);
        let Some((j, hour, minute, hard)) = (from..self.playlist.len()).find_map(|j| match self.playlist[j].kind {
            ItemKind::HourMarker { hour, minute, hard, .. } => Some((j, hour, minute, hard)),
            _ => None,
        }) else {
            return;
        };
        let target = marker_target(hour, minute, now);
        let late = now - target;
        if late < CDur::zero() || late > CDur::minutes(60) || self.marker_fired.get(&(hour, minute)) == Some(&target.date_naive()) {
            return;
        }
        self.marker_fired.insert((hour, minute), target.date_naive());
        if hard {
            self.say(format!("Hour marker {hour}:{minute:02}: cutting in on time"));
            self.sub_queue.clear();
            self.current = Some(j);
            self.playlist[j].played = true;
            let xf = self.cfg.crossfade_secs.max(1.5);
            if !self.advance(xf) {
                self.stop();
            }
        } else {
            self.say(format!("Hour marker {hour}:{minute:02}: continuing from the marker after this track"));
            self.sub_queue.clear();
            self.pending_jump = Some(j);
        }
    }

    /// Expected time from a row's start until the next row starts.
    pub fn row_span(&self, e: &PlEntry) -> f32 {
        match e.kind {
            ItemKind::Track | ItemKind::VoiceTrack => self.span_of(&e.track),
            _ => e.est_secs(),
        }
    }

    /// Approximate air time of every row of the list currently in `playlist`
    /// (`on_air` = it is the list that is playing). Hour markers wait or skip rows.
    pub fn projected_starts(&self, on_air: bool) -> Vec<Option<Start>> {
        let mut s = self.starts(on_air);
        s.fill(usize::MAX);
        s.out
    }

    /// Start times worked out only as far as they are asked for (`Starts::get`), so drawing the rows
    /// in view of a long playlist doesn't add up the whole list every frame.
    pub fn starts(&self, on_air: bool) -> Starts<'_> {
        let n = self.playlist.len();
        let mut out: Vec<Option<Start>> = vec![None; n];
        let now = self.now();
        if n == 0 {
            return Starts { p: self, out, next: 0, since: 0, t: now };
        }
        let st = &self.status;
        let live = on_air && matches!(self.state, PlayState::Playing | PlayState::Paused);
        let xf = self.cfg.crossfade_secs;
        let (first, t) = match self.current {
            Some(c) if live && c < n => {
                if let Some(u) = self.wait_until {
                    out[c] = Some(Start { at: u, skipped: false });
                    (c + 1, u.max(now))
                } else if st.has_track {
                    out[c] = Some(Start { at: now - span_ms(st.pos), skipped: false });
                    let next_at = match self.active_cues {
                        Some(cu) => cu.mix - st.pos,
                        None if st.total > 0.0 => st.total - st.pos - xf.min(st.total * 0.5),
                        None => self.playlist[c].est_secs() - st.pos,
                    };
                    let rest: f32 = self.sub_queue.iter().map(|t| self.span_of(t)).sum();
                    (c + 1, now + span_ms(next_at + rest))
                } else {
                    (c + 1, now)
                }
            }
            Some(c) if c < n => (c, now), // stopped: Play resumes here
            _ => (0, now),
        };
        Starts { p: self, out, next: first, since: first, t }
    }

    /// Where a row for time `h:m` belongs: before the first upcoming row that starts at or after it.
    pub fn row_for_time(&self, h: u32, m: u32, on_air: bool) -> usize {
        let starts = self.projected_starts(on_air);
        let target = marker_target(h, m, Local::now());
        let from = if on_air { self.current.map(|c| c + 1).unwrap_or(0) } else { 0 };
        (from..self.playlist.len()).find(|&i| starts[i].is_some_and(|s| !s.skipped && s.at >= target)).unwrap_or(self.playlist.len())
    }

    /// Keep automatic "next hour" rows where each new hour starts. Returns, when something moved,
    /// the new index of every old row (None = an automatic row that was removed).
    pub fn refresh_hour_info(&mut self, on_air: bool) -> Option<Vec<Option<usize>>> {
        let is_auto = |e: &PlEntry| matches!(e.kind, ItemKind::HourInfo { auto: true, .. });
        let starts = self.projected_starts(on_air);
        let from = if on_air && self.state != PlayState::Stopped { self.current.map(|c| c + 1).unwrap_or(0) } else { 0 };
        // wanted: (index of the real row it goes before, hour)
        let mut want: Vec<(usize, u32)> = vec![];
        let mut prev: Option<DateTime<Local>> = if on_air && self.state != PlayState::Stopped {
            self.current.and_then(|c| starts.get(c).copied().flatten()).map(|s| s.at)
        } else {
            None
        };
        for i in from..self.playlist.len() {
            let e = &self.playlist[i];
            if is_auto(e) || matches!(e.kind, ItemKind::HourMarker { .. } | ItemKind::HourInfo { .. }) {
                continue;
            }
            let Some(st) = starts[i].filter(|s| !s.skipped) else { continue };
            if let Some(p) = prev {
                let hour_of = |t: DateTime<Local>| (t.date_naive(), chrono::Timelike::hour(&t));
                if hour_of(p) != hour_of(st.at) {
                    // only one row per hour change, and none right after a manual marker for that hour
                    let manual =
                        i > 0 && matches!(self.playlist[i - 1].kind, ItemKind::HourMarker { .. } | ItemKind::HourInfo { auto: false, .. });
                    if !manual {
                        want.push((i, chrono::Timelike::hour(&st.at)));
                    }
                }
            }
            prev = Some(st.at);
        }
        // what is there now
        let mut have: Vec<(usize, u32)> = vec![];
        for (i, e) in self.playlist.iter().enumerate() {
            if let ItemKind::HourInfo { hour, auto: true } = e.kind {
                if let Some(next) = (i + 1..self.playlist.len()).find(|&j| !is_auto(&self.playlist[j])) {
                    have.push((next, hour));
                }
            }
        }
        let stray = self.playlist.iter().enumerate().any(|(i, e)| is_auto(e) && i < from);
        if want == have && !stray {
            return None;
        }
        // rebuild: drop automatic rows, then insert the wanted ones
        let old = std::mem::take(&mut self.playlist);
        let mut map: Vec<Option<usize>> = vec![None; old.len()];
        let mut out: Vec<PlEntry> = Vec::with_capacity(old.len() + want.len());
        let mut w = want.iter().peekable();
        for (i, e) in old.into_iter().enumerate() {
            if is_auto(&e) {
                continue;
            }
            while let Some(&&(at, hour)) = w.peek() {
                if at == i {
                    out.push(PlEntry::special(ItemKind::HourInfo { hour, auto: true }, "", 0.0));
                    w.next();
                } else {
                    break;
                }
            }
            map[i] = Some(out.len());
            out.push(e);
        }
        self.playlist = out;
        self.current = self.current.and_then(|c| map.get(c).copied().flatten());
        self.pending_jump = self.pending_jump.and_then(|j| map.get(j).copied().flatten());
        Some(map)
    }

    /// Remove every automatic hour row (when the option is turned off).
    pub fn clear_hour_info(&mut self) -> Option<Vec<Option<usize>>> {
        if !self.playlist.iter().any(|e| matches!(e.kind, ItemKind::HourInfo { auto: true, .. })) {
            return None;
        }
        let old = std::mem::take(&mut self.playlist);
        let mut map = vec![None; old.len()];
        for (i, e) in old.into_iter().enumerate() {
            if !matches!(e.kind, ItemKind::HourInfo { auto: true, .. }) {
                map[i] = Some(self.playlist.len());
                self.playlist.push(e);
            }
        }
        self.current = self.current.and_then(|c| map.get(c).copied().flatten());
        self.pending_jump = self.pending_jump.and_then(|j| map.get(j).copied().flatten());
        Some(map)
    }

    /// Move the rows in `sel` so they sit just before row `to` (an index in the list before the
    /// move; `len` = the end). Returns the rows' new indices.
    pub fn move_rows(&mut self, sel: &BTreeSet<usize>, to: usize) -> BTreeSet<usize> {
        let n = self.playlist.len();
        let picked: Vec<usize> = sel.iter().copied().filter(|&i| i < n).collect();
        if picked.is_empty() {
            return BTreeSet::new();
        }
        let mut order: Vec<usize> = (0..n).filter(|i| !sel.contains(i)).collect();
        let at = order.iter().position(|&i| i >= to).unwrap_or(order.len());
        order.splice(at..at, picked.iter().copied());
        let mut slots: Vec<Option<PlEntry>> = std::mem::take(&mut self.playlist).into_iter().map(Some).collect();
        self.playlist = order.iter().map(|&i| slots[i].take().unwrap()).collect();
        let pos = |o: usize| order.iter().position(|&i| i == o);
        self.current = self.current.and_then(pos);
        self.pending_jump = self.pending_jump.and_then(pos);
        (at..at + picked.len()).collect()
    }

    /// Seconds until the next hour marker in the on-air list (if any).
    pub fn secs_to_next_marker(&self) -> Option<i64> {
        let from = self.current.map(|c| c + 1).unwrap_or(0);
        let i = (from..self.playlist.len()).find(|&i| matches!(self.playlist[i].kind, ItemKind::HourMarker { .. }))?;
        self.starts(true).get(i).map(|s| (s.at - self.now()).num_seconds().max(0))
    }

    /// Fill in a speech row's text: the time placeholders plus {next}, {next_artist}, {next_title},
    /// {last}, {last_artist}, {last_title} and {station}.
    /// What a speech row will say (placeholders filled in) and with which voice settings.
    pub fn speech_for(&self, text: &str, voice: &str, rate: i32, opts: &crate::items::SpeechOpts, row: usize) -> (String, live::Voice) {
        let mut said = self.fill_speech(text, row);
        if opts.spell_numbers {
            said = live::spell_digits(&said);
        }
        let name = if voice.is_empty() { self.cfg.announce.voice.clone() } else { voice.to_string() };
        (said, live::Voice { name, rate, pitch: opts.pitch, line_pause_ms: opts.line_pause_ms })
    }

    /// Render the next speech row ahead of time so it starts without a gap.
    fn prepare_next_speech(&mut self) {
        let Some(c) = self.current else { return };
        let Some((i, e)) =
            self.playlist.iter().enumerate().skip(c + 1).find(|(_, e)| !matches!(e.kind, ItemKind::Comment(_) | ItemKind::HourInfo { .. }))
        else {
            return;
        };
        let ItemKind::Tts { text, voice, rate, opts } = &e.kind else { return };
        if self.status.total <= 0.0 || self.status.total - self.status.pos > 25.0 {
            return;
        }
        let (said, v) = self.speech_for(text, voice, *rate, opts, i);
        let key = format!("{i}|{said}");
        if self.speech_ready == key {
            return;
        }
        self.speech_ready = key;
        let sink = self.log_sink.clone();
        std::thread::spawn(move || {
            if let Err(e) = live::speech_file(&said, &v) {
                sink.lock().push(format!("Text to speech: {e}"));
            }
        });
    }

    pub fn fill_speech(&self, text: &str, row: usize) -> String {
        let now = Local::now();
        let mut out = live::announce_text(text, &now);
        let next = self.playlist.iter().skip(row + 1).find(|e| e.is_file()).map(|e| e.track.clone());
        let last = self.playlist[..row.min(self.playlist.len())].iter().rev().find(|e| e.is_file()).map(|e| e.track.clone());
        let parts = |t: &Option<Track>| t.as_ref().map(|t| (t.label(), t.artist.clone(), t.title.clone())).unwrap_or_default();
        let (n, na, nt) = parts(&next);
        let (l, la, lt) = parts(&last);
        let station = self.cfg.encoders.first().map(|e| e.stream_name.clone()).unwrap_or_default();
        for (k, v) in [
            ("{next}", n),
            ("{next_artist}", na),
            ("{next_title}", nt),
            ("{last}", l),
            ("{last_artist}", la),
            ("{last_title}", lt),
            ("{station}", station),
        ] {
            out = out.replace(k, &v);
        }
        out
    }

    /// Text for the On Air box.
    pub fn on_air_text(&self) -> String {
        if let Some(u) = self.wait_until {
            let left = (u - self.now()).num_seconds().max(0);
            return format!("{} ({:02}:{:02}:{:02})", self.wait_label, left / 3600, (left / 60) % 60, left % 60);
        }
        if self.state == PlayState::Stopped || !self.status.has_track {
            return String::new();
        }
        self.on_air_label.clone()
    }

    // ------------------------------------------------------------- commands
    /// Station commands for "Add command…" rows, the scheduler, remote controls and plugins:
    /// STOP, PAUSE, PLAY, RESUME, NEXT, PREV, SEEK <secs>, STOPAFTER [ON|OFF], STOPEVERY [ON|OFF], VOLUME <0-100>, CART <n>,
    /// ENCODER START <n>, ENCODER STOP <n>, LOAD <file.m3u>, INSERT <file>, ADD <file>,
    /// PLAYLIST <tab name>, GENERATE / APPEND <template>, RULE <name>, PLUGIN <plugin> <action>,
    /// RUN <program and arguments>.
    pub fn run_command(&mut self, cmd: &str) {
        if self.forward(|tab| sync::Cmd::Command { tab, text: cmd.to_string() }) {
            return;
        }
        let c = cmd.trim();
        let up = c.to_uppercase();
        let words: Vec<&str> = c.split_whitespace().collect();
        let arg = |n: usize| words.get(n).copied().unwrap_or("");
        let rest = |n: usize| -> String { words.iter().skip(n).copied().collect::<Vec<_>>().join(" ") };
        self.say(format!("Command: {c}"));
        match words.first().map(|w| w.to_uppercase()).as_deref() {
            Some("STOP") => self.stop(),
            Some("PAUSE") => {
                if self.state == PlayState::Playing {
                    self.pause_toggle();
                }
            }
            Some("VOLUME") => match arg(1).trim_end_matches('%').parse::<f32>() {
                Ok(v) => self.set_volume((v / 100.0).clamp(0.0, 1.0)),
                Err(_) => self.say("Unknown command: VOLUME needs a number 0-100"),
            },
            Some("ENCODER") => {
                let n = arg(2).parse::<usize>().unwrap_or(1).max(1) - 1;
                if up.starts_with("ENCODER START") {
                    self.start_encoder(n);
                } else if up.starts_with("ENCODER STOP") {
                    self.stop_encoder(n);
                } else {
                    self.say("Unknown command: use ENCODER START <n> or ENCODER STOP <n>");
                }
            }
            Some("LOAD") => {
                let p = PathBuf::from(rest(1));
                if p.exists() {
                    self.load_m3u(&p); // replaces this list; playback continues from its first row
                } else {
                    self.say(format!("LOAD: file not found: {}", p.display()));
                }
            }
            Some("PLAYLIST") => {
                let name = rest(1);
                match self.tabs.iter().position(|t| t.name.eq_ignore_ascii_case(name.trim())) {
                    Some(t) => self.pending_tab = Some(t),
                    None => self.say(format!("PLAYLIST: no playlist called \"{name}\"")),
                }
            }
            Some("GENERATE") | Some("APPEND") => {
                // GENERATE <template> = new playlist, APPEND <template> = add after the playlist
                let append = words.first().is_some_and(|w| w.eq_ignore_ascii_case("APPEND"));
                let name = rest(1);
                match self.cfg.templates.iter().find(|t| t.name.eq_ignore_ascii_case(name.trim())).map(|t| t.name.clone()) {
                    Some(n) => {
                        let k = self.generate_playlist(&n, append);
                        self.say(format!("{k} tracks from template '{n}'"));
                    }
                    None => self.say(format!("{}: no template called \"{name}\"", if append { "APPEND" } else { "GENERATE" })),
                }
            }
            Some("JINGLES") | Some("ADVERTS") | Some("RULE") => {
                // RULE <name>: queue that advert / jingle rule's files after the song on air
                let name = rest(1);
                match self.cfg.ad_rules.iter().find(|r| r.name.eq_ignore_ascii_case(name.trim())).map(|r| r.id) {
                    Some(id) => {
                        self.fire_rule(id, None);
                    }
                    None => self.say(format!("RULE: no advert / jingle rule called \"{name}\"")),
                }
            }
            Some("PLAY") => self.play_pressed(None),
            Some("RESUME") => {
                if self.state == PlayState::Paused {
                    self.pause_toggle();
                } else if self.state == PlayState::Stopped && self.resume_next {
                    self.play_pressed(None);
                }
            }
            Some("NEXT") => self.next(),
            Some("PREV") | Some("PREVIOUS") => self.prev(),
            Some("SEEK") => match arg(1).parse::<f32>() {
                Ok(s) => self.seek(s.max(0.0)),
                Err(_) => self.say("Unknown command: SEEK needs a number of seconds"),
            },
            Some("STOPAFTER") => self.set_stop_after(!arg(1).eq_ignore_ascii_case("OFF")),
            Some("STOPEVERY") => self.set_stop_every(!arg(1).eq_ignore_ascii_case("OFF")),
            Some("CART") => match arg(1).parse::<usize>() {
                Ok(n) if n >= 1 => self.trigger_cart(n - 1),
                _ => self.say("Unknown command: CART needs a pad number (1 is the first pad)"),
            },
            Some("INSERT") | Some("ADD") => {
                // INSERT <file> = play it next, ADD <file> = add it after the playlist
                let p = PathBuf::from(rest(1));
                if !p.exists() {
                    self.say(format!("{}: file not found: {}", arg(0).to_uppercase(), p.display()));
                } else if arg(0).eq_ignore_ascii_case("INSERT") {
                    self.insert_next(vec![p]);
                } else {
                    self.add_paths(vec![p]);
                }
            }
            Some("PLUGIN") => {
                // PLUGIN <plugin> <action>: sends that plugin an "action" event
                match self.plugins.find(&rest(1)) {
                    Some((id, action)) => {
                        let off = self.cfg.plugins_off.clone();
                        self.plugins.action(&id, &action, "command", json!({}), &off);
                    }
                    None => self.say(format!("PLUGIN: no plugin called \"{}\"", rest(1))),
                }
            }
            Some("RUN") => {
                let line = rest(1);
                thread::spawn(move || {
                    #[cfg(windows)]
                    let _ = std::process::Command::new("cmd").args(["/C", &line]).status();
                    #[cfg(not(windows))]
                    let _ = std::process::Command::new("sh").args(["-c", &line]).status();
                });
            }
            _ => self.say(format!("Unknown command: {c}")),
        }
    }

    // ------------------------------------------------------------ track lists
    /// Pick a track from a folder or .m3u for a Track List row, honouring repeat protection.
    fn pick_from_list(&mut self, source: &str) -> Option<Track> {
        let p = Path::new(source.trim());
        let files: Vec<PathBuf> = if p.is_dir() {
            library::audio_files_cached(p)
        } else if p.extension().is_some_and(|e| e.eq_ignore_ascii_case("m3u") || e.eq_ignore_ascii_case("m3u8")) {
            m3u_paths(p).into_iter().filter(|f| f.exists()).collect()
        } else {
            vec![]
        };
        if files.is_empty() {
            return None;
        }
        let now = Local::now().timestamp();
        let tmin = self.cfg.repeat.track_mins as i64 * 60;
        let amin = self.cfg.repeat.artist_mins as i64 * 60;
        let mut cands: Vec<&PathBuf> = files.iter().filter(|f| self.plays.get(*f).is_none_or(|&t| now - t >= tmin)).collect();
        let mut rng = rand::thread_rng();
        if cands.is_empty() {
            // everything played recently: take the least recently played ones
            let mut all: Vec<&PathBuf> = files.iter().collect();
            all.sort_by_key(|f| self.plays.get(*f).copied().unwrap_or(0));
            cands = all.into_iter().take(5).collect();
        }
        cands.shuffle(&mut rng);
        for f in cands.iter().take(60) {
            let t = self.entry_for(f).track;
            let a = t.artist.trim().to_lowercase();
            if a.is_empty() || self.artist_plays.get(&a).is_none_or(|&x| now - x >= amin) {
                return Some(t);
            }
        }
        cands.first().map(|f| self.entry_for(f).track)
    }

    /// (times played this session, last played) for a track, from the play history.
    pub fn last_played_of(&self, path: &Path) -> (usize, Option<String>) {
        let label = self
            .lib_index
            .get(path)
            .map(|&i| self.library[i].label())
            .or_else(|| self.playlist.iter().find(|e| e.track.path == path).map(|e| e.track.label()));
        let Some(label) = label else { return (0, None) };
        let hits: Vec<&HistoryItem> = self.history.iter().filter(|h| h.text == label).collect();
        (hits.len(), hits.last().map(|h| h.time.clone()))
    }

    // ------------------------------------------------------------ fading
    /// Cue points to use for a file: hand-edited ones always, analysed ones in Smart mode.
    pub fn cues_for(&self, path: &Path) -> Option<Cues> {
        let c = self.cues.get(path)?;
        (c.manual || self.cfg.fade.mode == FadeMode::Smart).then_some(*c)
    }

    /// Seconds from a track's start until the next one starts (used for start-time estimates).
    pub fn span_of(&self, t: &Track) -> f32 {
        match self.cues_for(&t.path) {
            Some(c) => c.span(),
            None => {
                let d = t.duration;
                (d - self.cfg.crossfade_secs.min(d * 0.5)).max(0.0)
            }
        }
    }

    pub fn request_analysis(&mut self, path: &Path) {
        if self.waves.contains_key(path) || self.pending.contains(path) || path.as_os_str().is_empty() {
            return;
        }
        self.pending.insert(path.to_path_buf());
        self.wave_errors.remove(path);
        match &self.remote_waves {
            Some(tx) => {
                let _ = tx.send(path.to_path_buf());
            }
            None => {
                let _ = self.analyze_tx.send(path.to_path_buf());
            }
        }
    }

    /// Why a file couldn't be analysed (None while it is being analysed, or once it has been).
    pub fn wave_error(&self, path: &Path) -> Option<&str> {
        self.wave_errors.get(path).map(String::as_str)
    }

    /// Keep a waveform (and the cues worked out for it), dropping the oldest beyond 48.
    fn keep_wave(&mut self, path: PathBuf, w: Waveform) {
        self.waves.insert(path.clone(), Arc::new(w));
        self.wave_order.retain(|p| p != &path);
        self.wave_order.push(path);
        while self.wave_order.len() > 48 {
            let old = self.wave_order.remove(0);
            self.waves.remove(&old);
        }
    }

    /// The time here, or on the server when this is a mirror (so every clock shows the station's time).
    pub fn now(&self) -> DateTime<Local> {
        Local::now() + CDur::milliseconds(self.clock_offset_ms)
    }

    /// Whether a playlist row's file is missing: on this machine, or on the server for a mirror.
    pub fn row_missing(&self, e: &PlEntry) -> bool {
        if !e.is_file() {
            return false;
        }
        if self.link.is_some() {
            self.mirror_missing.contains(&e.track.path)
        } else {
            library::file_missing(&e.track.path)
        }
    }

    fn on_air_path(&self) -> Option<PathBuf> {
        self.on_air.as_ref().map(|t| t.path.clone())
    }

    fn drain_analysis(&mut self) {
        while let Ok((path, wave)) = self.analyze_rx.try_recv() {
            self.pending.remove(&path);
            match wave {
                Some(w) => self.adopt_wave(path, w),
                None => {
                    self.wave_errors.insert(path, "this file can't be read or decoded".into());
                }
            }
        }
    }

    /// Take a finished analysis: smart cues for the file (unless set by hand), and the track on air
    /// picks them up if it started before they existed.
    pub fn adopt_wave(&mut self, path: PathBuf, w: Waveform) {
        {
            if !self.cues.get(&path).is_some_and(|c| c.manual) {
                let c = smart_cues(&w, &self.cfg.fade);
                self.cues.insert(path.clone(), c);
                self.cues_dirty = true;
            }
            self.keep_wave(path.clone(), w);
            // the track on air was analysed after it started: hand its cues to the engine now
            if self.on_air_path().as_deref() == Some(path.as_path()) && self.active_cues.is_none() && !self.triggered_next {
                if let Some(c) = self.cues_for(&path) {
                    self.engine.set_active_cues(
                        &path,
                        CueSpec {
                            cue_in: c.cue_in,
                            cue_out: Some(c.cue_out),
                            fade_in: 0.0,
                            fade_out_at: Some(c.fade_out),
                            gain_db: c.gain_db,
                        },
                    );
                    self.active_cues = Some(c);
                }
            }
        }
    }

    /// Store hand-edited cues (from the track editor).
    pub fn set_manual_cues(&mut self, path: &Path, mut c: Cues, duration: f32) {
        let mirror = self.forward(|_| sync::Cmd::SetCues { path: path.to_path_buf(), cues: c, duration });
        c.manual = true;
        c.clamp(duration);
        self.cues.insert(path.to_path_buf(), c);
        if mirror {
            return; // (kept here too, so the editor shows them; the server saves them)
        }
        self.cues_dirty = true;
        self.refresh_active_cues(path);
    }

    /// Whether this file has cue points set by hand.
    pub fn manual_cues_for(&self, path: &Path) -> bool {
        self.cues.get(path).is_some_and(|c| c.manual)
    }

    /// Forget hand-edited cues; smart analysis takes over again.
    pub fn clear_manual_cues(&mut self, path: &Path) {
        let mirror = self.forward(|_| sync::Cmd::ClearCues { path: path.to_path_buf() });
        if let Some(w) = self.waves.get(path).cloned() {
            self.cues.insert(path.to_path_buf(), smart_cues(&w, &self.cfg.fade));
        } else {
            self.cues.remove(path);
        }
        if mirror {
            return;
        }
        self.cues_dirty = true;
        self.refresh_active_cues(path);
    }

    /// Recompute every analysed (non-manual) track after the smart settings changed.
    pub fn reanalyse_cues(&mut self) {
        if self.forward(|_| sync::Cmd::ReanalyseCues) {
            return;
        }
        let fc = self.cfg.fade.clone();
        for (p, w) in &self.waves {
            if !self.cues.get(p).is_some_and(|c| c.manual) {
                self.cues.insert(p.clone(), smart_cues(w, &fc));
            }
        }
        self.cues_dirty = true;
    }

    fn refresh_active_cues(&mut self, path: &Path) {
        if self.on_air_path().as_deref() == Some(path) && !self.triggered_next {
            self.active_cues = self.cues_for(path);
            if let Some(c) = self.active_cues {
                self.engine.set_active_cues(
                    path,
                    CueSpec { cue_in: c.cue_in, cue_out: Some(c.cue_out), fade_in: 0.0, fade_out_at: Some(c.fade_out), gain_db: c.gain_db },
                );
            }
        }
    }

    /// The files a song-count rule plays from.
    /// Files a rule can choose from: the Adverts list (only adverts in their dates and days),
    /// the hand-picked files, or the folder.
    fn rule_pool(&self, r: &crate::config::AdRule) -> Vec<PathBuf> {
        if r.adverts && r.use_ad_list {
            let now = Local::now();
            self.cfg
                .ads
                .iter()
                .filter(|a| r.plays_ad(a) && a.active(&now) && !a.path.is_empty())
                .map(|a| PathBuf::from(&a.path))
                .filter(|p| p.exists())
                .collect()
        } else if !r.files.is_empty() {
            r.files.iter().map(PathBuf::from).filter(|p| p.exists()).collect()
        } else if !r.folder.trim().is_empty() {
            library::audio_files_cached(Path::new(&r.folder))
        } else {
            vec![]
        }
    }

    /// Whether a file belongs to an advert / jingle rule or the Adverts list (those don't count as songs).
    fn is_rule_file(&self, path: &Path) -> bool {
        self.cfg.ads.iter().any(|a| Path::new(&a.path) == path)
            || self
                .cfg
                .ad_rules
                .iter()
                .any(|r| (!r.folder.trim().is_empty() && path.starts_with(r.folder.trim())) || r.files.iter().any(|f| Path::new(f) == path))
    }

    /// Timed advert / jingle rules (every N minutes, set times). Rules that queue go after the
    /// track on air; rules that cut in start a countdown `warn_secs` before their minute and
    /// interrupt the track on air when it reaches zero.
    fn timed_rules(&mut self, now: DateTime<Local>) {
        use chrono::Timelike;
        let key_of = |t: &DateTime<Local>| t.format("%Y%m%d%H%M").to_string();
        let key = key_of(&now);
        let queue: Vec<u64> = self
            .cfg
            .ad_rules
            .iter()
            .filter(|r| !r.cuts_in() && self.rule_fired.get(&r.id) != Some(&key) && r.due_now(&now, self.rule_last.get(&r.id).copied()))
            .map(|r| r.id)
            .collect();
        // rules due in the same minute play in list order, one after the other
        let mut after = self.current;
        for id in queue {
            self.rule_fired.insert(id, key.clone());
            self.rule_last.insert(id, now);
            let n = self.fire_rule(id, after);
            if n > 0 {
                after = Some(after.map_or(n - 1, |a| a + n));
            }
        }
        self.nearest_breaks(now, after);

        // cutting in: look ahead over the countdown for the next minute the rule is due
        let minute = now.with_second(0).and_then(|t| t.with_nanosecond(0)).unwrap_or(now);
        let mut start = vec![];
        for (k, r) in self.cfg.ad_rules.iter().enumerate() {
            if !r.cuts_in() || self.breaks.iter().any(|b| b.rule == r.id) {
                continue;
            }
            let until = now + CDur::seconds(r.warn_secs.min(crate::config::MAX_WARN_SECS) as i64);
            let last = self.rule_last.get(&r.id).copied();
            let mut t = minute;
            while t <= until {
                if self.rule_fired.get(&r.id) != Some(&key_of(&t)) && r.due_now(&t, last) {
                    start.push((k, t));
                    break;
                }
                t += CDur::minutes(1);
            }
        }
        for (k, t) in start {
            let (id, name, adverts) = {
                let r = &self.cfg.ad_rules[k];
                (r.id, r.name.clone(), r.adverts)
            };
            self.rule_fired.insert(id, key_of(&t));
            self.rule_last.insert(id, t);
            let files = self.pick_rule(k);
            if files.is_empty() {
                continue;
            }
            let titles = files.iter().map(|p| self.entry_for(p).track.label()).collect();
            if t > now {
                self.say(format!("{name}: cuts in at {}", t.format(self.cfg.time_fmt(false))));
            }
            self.breaks.push(AdBreak { rule: id, name, adverts, at: t.timestamp(), files, titles });
        }

        // countdowns that reached zero
        let ts = now.timestamp();
        if self.breaks.iter().any(|b| b.at <= ts) {
            let (due, wait): (Vec<AdBreak>, Vec<AdBreak>) = std::mem::take(&mut self.breaks).into_iter().partition(|b| b.at <= ts);
            self.breaks = wait;
            for b in due {
                self.start_break(b);
            }
        }
    }

    /// Rules that start at the song change nearest their time: near the end of the song on air,
    /// fire a break that falls due during the next song when its time is nearer the end of this
    /// song than the end of the next one. It goes in straight after the song on air, so the
    /// songs after it (scheduled ones and requests) are pushed back, not dropped.
    fn nearest_breaks(&mut self, now: DateTime<Local>, mut after: Option<usize>) {
        use chrono::Timelike;
        if self.state != PlayState::Playing || self.wait_until.is_some() || self.triggered_next || self.stop_after {
            return;
        }
        let Some(c) = self.current else { return };
        let song = |e: &PlEntry| e.is_file() && !self.is_rule_file(&e.track.path);
        if !self.playlist.get(c).is_some_and(song) || self.status.total <= 0.0 {
            return;
        }
        // the next song (what follows a break that's already queued doesn't count)
        let Some(next_len) = self.playlist.get(c + 1).filter(|e| song(e)).map(|e| e.est_secs()).filter(|l| *l > 0.0) else {
            return;
        };
        // where this song hands over to the next one
        let change = match self.active_cues {
            Some(q) if q.mix < q.cue_out - 0.01 => q.mix,
            _ => self.status.total - self.cfg.crossfade_secs.max(0.0),
        };
        let left = change - self.status.pos;
        if !(0.0..=NEAREST_LOOKAHEAD_SECS).contains(&left) {
            return;
        }
        let ms = |s: f32| CDur::milliseconds((s * 1000.0) as i64);
        let end = now + ms(left);
        let next_end = end + ms(next_len);
        let key_of = |t: &DateTime<Local>| t.format("%Y%m%d%H%M").to_string();
        let mut early = vec![];
        for r in self.cfg.ad_rules.iter().filter(|r| r.starts_nearest()) {
            let last = self.rule_last.get(&r.id).copied();
            // the first minute the rule is due after this song ends, within the next song
            let Some(mut t) = end.with_second(0).and_then(|t| t.with_nanosecond(0)) else { continue };
            if t < end {
                t += CDur::minutes(1);
            }
            while t <= next_end {
                if r.due_now(&t, last) {
                    if self.rule_fired.get(&r.id) != Some(&key_of(&t)) && t - end < next_end - t {
                        early.push((r.id, t));
                    }
                    break;
                }
                t += CDur::minutes(1);
            }
        }
        for (id, t) in early {
            self.rule_fired.insert(id, key_of(&t));
            self.rule_last.insert(id, t);
            let n = self.fire_rule(id, after.or(Some(c)));
            if n > 0 {
                after = Some(after.unwrap_or(c) + n);
            }
        }
    }

    /// Put a break's files after the track on air and cut to them (when something is playing
    /// that isn't itself an advert or jingle).
    fn start_break(&mut self, b: AdBreak) {
        let Some(k) = self.cfg.ad_rules.iter().position(|r| r.id == b.rule) else { return };
        let on_air_is_break = self.on_air.as_ref().is_some_and(|t| self.is_rule_file(&t.path));
        let cut = self.state == PlayState::Playing && self.wait_until.is_none() && !on_air_is_break;
        if self.queue_rule(k, b.files, None) > 0 && cut {
            self.next();
        }
    }

    /// The presenter's answer to a break's countdown.
    pub fn break_action(&mut self, rule: u64, act: BreakAct) {
        if self.forward(|_| sync::Cmd::Break { rule, act }) {
            return;
        }
        let Some(i) = self.breaks.iter().position(|b| b.rule == rule) else { return };
        match act {
            BreakAct::PlayNow => {
                let b = self.breaks.remove(i);
                self.start_break(b);
            }
            BreakAct::Snooze { mins } => {
                let mins = mins.clamp(1, 120);
                let b = &mut self.breaks[i];
                b.at = Local::now().timestamp() + mins as i64 * 60;
                let name = b.name.clone();
                self.say(format!("{name}: snoozed for {mins} min"));
            }
            BreakAct::Skip => {
                let b = self.breaks.remove(i);
                self.say(format!("{}: skipped this time", b.name));
            }
        }
    }

    /// Run rule `id` now: pick its files and put them after `after` (or after the on-air row).
    /// Returns how many were queued.
    /// Rows for an hour marker at `hour:minute`, followed by a row that plays rule `rule` (0 = no
    /// rule) when playback reaches it. The rule row carries a rough length so the times after
    /// it come out right.
    pub fn marker_rows(&self, hour: u32, minute: u32, hard: bool, wait: bool, rule: u64) -> Vec<PlEntry> {
        let mut v = vec![PlEntry::special(ItemKind::HourMarker { hour, minute, hard, wait }, "", 0.0)];
        if let Some(r) = self.cfg.ad_rules.iter().find(|r| r.id == rule && rule != 0) {
            let secs = self.rule_est_secs(r.id);
            v.push(PlEntry::special(
                ItemKind::Event { action: ActionKind::RunRule, path: String::new(), arg: r.id as f32 },
                r.name.clone(),
                secs,
            ));
        }
        v
    }

    /// About how long a rule plays for (opener and closer included). Reads tags: not per frame.
    fn rule_est_secs(&self, id: u64) -> f32 {
        use crate::config::RotPick;
        let own = |id: u64| -> f32 {
            let Some(r) = self.cfg.ad_rules.iter().find(|r| r.id == id) else { return 0.0 };
            let pool = self.rule_pool(r);
            if pool.is_empty() {
                return 0.0;
            }
            let total = self.files_secs(&pool);
            match r.pick {
                RotPick::All => total,
                _ => total / pool.len() as f32 * (r.count.max(1) as usize).min(pool.len()) as f32,
            }
        };
        let Some(r) = self.cfg.ad_rules.iter().find(|r| r.id == id) else { return 0.0 };
        let other = |o: u64| if o != 0 && o != id { own(o) } else { 0.0 };
        let all = own(id) + other(r.open_rule) + other(r.close_rule);
        if r.max_mins > 0 {
            all.min(r.max_mins as f32 * 60.0)
        } else {
            all
        }
    }

    /// The upcoming row index of an hour marker for `hour:minute`, if the playlist has one.
    fn upcoming_marker(&self, hour: u32, minute: u32) -> Option<usize> {
        let from = self.current.unwrap_or(0);
        (from..self.playlist.len()).find(|&i| {
            !self.playlist[i].played
                && matches!(self.playlist[i].kind, ItemKind::HourMarker { hour: h, minute: m, .. } if h == hour && m == minute)
        })
    }

    /// Scheduler hour markers: about half an hour ahead, put each one in the on-air playlist
    /// after the row that will be playing when its time comes (once a minute, while playing).
    fn place_markers(&mut self, now: DateTime<Local>) {
        use chrono::Timelike;
        let key = now.format("%Y%m%d%H%M").to_string();
        if self.marker_scan == key {
            return;
        }
        self.marker_scan = key;
        if self.state != PlayState::Playing || self.wait_until.is_some() {
            return;
        }
        let mut want: Vec<(DateTime<Local>, u64, bool)> = vec![];
        for e in self.cfg.events.iter().filter(|e| e.action == ActionKind::HourMarker) {
            for t in e.upcoming(&now, MARKER_LOOKAHEAD_MINS) {
                want.push((t, e.arg as u64, e.play_now));
            }
        }
        if want.is_empty() {
            return;
        }
        want.sort_by_key(|w| w.0);
        let yesterday = now.date_naive().pred_opt().unwrap_or(now.date_naive());
        self.markers_placed.retain(|k| k.2 >= yesterday);
        for (t, rule, hard) in want {
            let (h, m) = (t.hour(), t.minute());
            let k = (h, m, t.date_naive());
            if self.markers_placed.contains(&k) {
                continue;
            }
            if let Some(j) = self.upcoming_marker(h, m) {
                // the playlist already has a marker for that time (e.g. from a template): the rule follows it
                let rows: Vec<PlEntry> = self.marker_rows(h, m, hard, false, rule).into_iter().skip(1).collect();
                self.insert_rows(j + 1, rows);
                self.markers_placed.insert(k);
                continue;
            }
            let at = self.row_for_time(h, m, true);
            if at >= self.playlist.len() {
                continue; // the playlist doesn't reach that time yet: look again next minute
            }
            let rows = self.marker_rows(h, m, hard, false, rule);
            self.insert_rows(at, rows);
            self.markers_placed.insert(k);
            self.say(format!("Hour marker {h}:{m:02} put in the playlist"));
        }
    }

    /// A scheduler hour marker went off: if it isn't in the playlist already (it was added
    /// too late, or the playlist was replaced), it goes in after the track on air now.
    fn marker_now(&mut self, now: DateTime<Local>, rule: u64, hard: bool) {
        use chrono::Timelike;
        let (h, m) = (now.hour(), now.minute());
        if self.marker_fired.get(&(h, m)) == Some(&now.date_naive()) || self.upcoming_marker(h, m).is_some() {
            return;
        }
        let at = self.current.map(|c| c + 1).unwrap_or(0);
        let rows = self.marker_rows(h, m, hard, false, rule);
        self.insert_rows(at, rows);
        self.marker_fired.insert((h, m), now.date_naive());
        self.markers_placed.insert((h, m, now.date_naive()));
        if hard && self.state == PlayState::Playing {
            self.next();
        }
    }

    pub fn fire_rule(&mut self, id: u64, after: Option<usize>) -> usize {
        if self.forward(|tab| sync::Cmd::FireRule { tab, id, after }) {
            return 0;
        }
        let Some(k) = self.cfg.ad_rules.iter().position(|r| r.id == id) else { return 0 };
        let picked = self.pick_rule(k);
        self.queue_rule(k, picked, after)
    }

    /// The files rule `k` plays this time (empty, with a message, when it has none): its opener,
    /// its own files (kept to about `max_mins` with the opener and closer) and its closer.
    fn pick_rule(&mut self, k: usize) -> Vec<PathBuf> {
        let r = &self.cfg.ad_rules[k];
        let (id, max_mins) = (r.id, r.max_mins);
        let other = |rid: u64| (rid != 0 && rid != id).then(|| self.cfg.ad_rules.iter().position(|x| x.id == rid)).flatten();
        let (open, close) = (other(r.open_rule), other(r.close_rule));
        let open = open.map(|j| self.pick_own(j, None)).unwrap_or_default();
        let close = close.map(|j| self.pick_own(j, None)).unwrap_or_default();
        let budget = (max_mins > 0).then(|| max_mins as f32 * 60.0 - self.files_secs(&open) - self.files_secs(&close));
        let own = self.pick_own(k, budget);
        if own.is_empty() {
            return vec![];
        }
        open.into_iter().chain(own).chain(close).collect()
    }

    /// How long these files play, in seconds (as far as their tags say).
    fn files_secs(&self, files: &[PathBuf]) -> f32 {
        files.iter().map(|p| self.entry_for(p).est_secs()).sum()
    }

    /// Rule `k`'s own files this time. With a `budget` (seconds) they stop once the next one
    /// wouldn't fit (at least one plays); "all of them" then carries on from the first one left
    /// out next time, so every advert gets its turn.
    fn pick_own(&mut self, k: usize, budget: Option<f32>) -> Vec<PathBuf> {
        use crate::config::RotPick;
        let r = self.cfg.ad_rules[k].clone();
        let pool = self.rule_pool(&r);
        if pool.is_empty() {
            self.say(format!("{}: nothing to play (check its folder / files)", r.name));
            return vec![];
        }
        let n = pool.len();
        let start = r.next % n;
        let rotated = |want: usize| -> Vec<PathBuf> { (0..want).map(|j| pool[(start + j) % n].clone()).collect() };
        let cands: Vec<PathBuf> = match r.pick {
            RotPick::All if budget.is_some() => rotated(n),
            RotPick::All => pool.clone(),
            RotPick::Random => pool.choose_multiple(&mut rand::thread_rng(), (r.count.max(1) as usize).min(n)).cloned().collect(),
            RotPick::InOrder => rotated((r.count.max(1) as usize).min(n)),
        };
        let picked = match budget {
            Some(b) => {
                let mut used = 0.0;
                let mut v = vec![];
                for p in cands {
                    let d = self.entry_for(&p).est_secs();
                    if !v.is_empty() && used + d > b {
                        break;
                    }
                    used += d;
                    v.push(p);
                }
                v
            }
            None => cands,
        };
        if r.pick == RotPick::InOrder || r.pick == RotPick::All && budget.is_some() {
            self.cfg.ad_rules[k].next = (start + picked.len()) % n;
        }
        picked
    }

    /// Put rule `k`'s picked files after `after` (or after the on-air row). Returns how many.
    fn queue_rule(&mut self, k: usize, picked: Vec<PathBuf>, after: Option<usize>) -> usize {
        if picked.is_empty() {
            return 0;
        }
        let r = &self.cfg.ad_rules[k];
        let (name, adverts) = (r.name.clone(), r.adverts);
        let n = picked.len();
        let rows: Vec<PlEntry> = picked.iter().map(|p| self.entry_for(p)).collect();
        let at = after.or(self.current).map(|c| c + 1).unwrap_or(0);
        self.insert_rows(at, rows);
        self.say(format!("{name}: {n} {} queued", if adverts { "advert(s)" } else { "jingle(s)" }));
        n
    }

    /// Song-count rules: after every N songs, insert adverts / jingles after the row that just started.
    fn apply_rotations(&mut self, idx: usize, t: &Track) {
        use crate::config::Trigger;
        // an advert or jingle doesn't count as a song
        if self.is_rule_file(&t.path) {
            return;
        }
        let now = Local::now();
        let due: Vec<u64> = self
            .cfg
            .ad_rules
            .iter()
            .filter(|r| r.trigger == Trigger::Songs && r.in_force(&now))
            .filter_map(|r| {
                let c = self.songs_since.entry(r.id).or_insert(0);
                *c += 1;
                (*c >= r.every_songs.max(1)).then_some(r.id)
            })
            .collect();
        // later rules go after earlier ones
        let mut after = idx;
        for id in due {
            let n = self.fire_rule(id, Some(after));
            if n > 0 {
                self.songs_since.insert(id, 0);
                after += n;
            }
        }
    }

    pub fn play_pressed(&mut self, selected: Option<usize>) {
        if self.forward(|tab| sync::Cmd::PlayPressed { tab, selected }) {
            return;
        }
        match self.state {
            PlayState::Paused => {
                self.engine.set_paused(false);
                self.state = PlayState::Playing;
                self.plugin_event("resumed", json!({}));
            }
            // stopped by "Stop after this track": go on with what follows the row that ended
            // (unless another row was picked), rather than starting that row again
            PlayState::Stopped if self.resume_next && selected.is_none_or(|s| Some(s) == self.current) => self.resume(),
            _ => {
                let i = selected.or(self.current).unwrap_or(0);
                if !self.play_index(i, 0.0) {
                    self.say("Nothing to play — add tracks to the playlist");
                }
            }
        }
    }

    /// Go on after "Stop after this track" stopped playback: the row after the one that ended
    /// (Shuffle, Loop and Auto-fill are followed as usual; Repeat track isn't, this once).
    fn resume(&mut self) {
        self.sub_queue.clear();
        self.pending_jump = None;
        self.wait_until = None;
        if !self.advance(0.0) && !self.halted_at_row() {
            self.resume_next = false;
            self.say("Nothing more to play — add tracks to the playlist");
        }
    }

    pub fn pause_toggle(&mut self) {
        if self.forward(|_| sync::Cmd::PauseToggle) {
            return;
        }
        match self.state {
            PlayState::Playing => {
                self.engine.set_paused(true);
                self.state = PlayState::Paused;
                self.plugin_event("paused", json!({}));
            }
            PlayState::Paused => {
                self.engine.set_paused(false);
                self.state = PlayState::Playing;
                self.plugin_event("resumed", json!({}));
            }
            _ => {}
        }
    }

    /// A STOP or PAUSE row was reached: stop there, and let Play go on with the row after it.
    fn halt_here(&mut self) {
        self.stop();
        self.stop_after = false;
        self.resume_next = true;
        self.say("The playlist stopped at a STOP / PAUSE row. Press Play or Resume to go on with the next one");
    }

    pub fn stop(&mut self) {
        if self.forward(|_| sync::Cmd::Stop) {
            return;
        }
        self.engine.stop(1.0);
        if self.state != PlayState::Stopped {
            self.plugin_event("playback_stopped", json!({}));
        }
        self.state = PlayState::Stopped;
        self.wait_until = None;
        self.sub_queue.clear();
        self.pending_jump = None;
        self.stop_after = false;
    }

    pub fn next(&mut self) {
        if self.forward(|_| sync::Cmd::Next) {
            return;
        }
        let xf = self.cfg.crossfade_secs;
        if !self.advance(xf) {
            self.stop();
        }
    }

    pub fn prev(&mut self) {
        if self.forward(|_| sync::Cmd::Prev) {
            return;
        }
        if let Some(c) = self.current {
            if c > 0 {
                let xf = self.cfg.crossfade_secs;
                self.play_index(c - 1, xf);
            }
        }
    }

    pub fn set_volume(&mut self, v: f32) {
        if self.forward(|_| sync::Cmd::Volume { v }) {
            self.cfg.volume = v;
            return;
        }
        self.cfg.volume = v;
        self.engine.set_volume(v);
    }

    /// Fire a cart pad; pressing a pad that is already playing stops it.
    pub fn trigger_cart(&mut self, idx: usize) {
        if self.forward(|_| sync::Cmd::Cart { idx }) {
            return;
        }
        if let Some(p) = self.cfg.carts.get(idx).map(|c| c.path.clone()) {
            if !p.is_empty() {
                if self.engine.stop_carts(Some(Path::new(&p)), 0.4) > 0 {
                    return;
                }
                match self.engine.trigger_cart(Path::new(&p)) {
                    Err(e) => self.say(format!("Cart error: {e}")),
                    Ok(()) => {
                        // jingles from the cart wall go into the play history (and the jingle report)
                        let t = self.entry_for(Path::new(&p)).track;
                        self.log_history(&t.label(), "jingle", Some(&t.path), t.duration);
                        let label = self.cfg.carts.get(idx).map(|c| c.label.clone()).unwrap_or_default();
                        self.plugin_event(
                            "cart",
                            json!({ "pad": idx + 1, "label": label, "title": t.title, "artist": t.artist, "path": t.path.to_string_lossy() }),
                        );
                    }
                }
            }
        }
    }

    /// Stop every jingle that is playing (quick fade).
    pub fn stop_carts(&self) {
        if self.forward(|_| sync::Cmd::StopCarts) {
            return;
        }
        let n = self.engine.stop_carts(None, 0.4);
        if n > 0 {
            self.say(format!("Stopped {n} jingle(s)"));
        }
    }

    // ------------------------------------------------------------- playlist
    /// A row for a file with its tags (from the library, or read now).
    pub fn entry_for(&self, p: &Path) -> PlEntry {
        let track = match self.lib_index.get(p) {
            Some(&i) => self.library[i].clone(),
            None => library::read_track(p),
        };
        PlEntry::file(track)
    }

    /// A row for a file without waiting for the disk: files outside the library show their file
    /// name until their tags have been read in the background (`drain_tags` fills them in).
    pub fn entry_quick(&self, p: &Path) -> PlEntry {
        match self.lib_index.get(p) {
            Some(&i) => PlEntry::file(self.library[i].clone()),
            None => {
                library::read_tags_later(p);
                PlEntry::file(Track::placeholder(p))
            }
        }
    }

    /// Put tags read in the background into the rows still showing just a file name.
    fn drain_tags(&mut self) {
        let read = library::tags_read();
        if read.is_empty() {
            return;
        }
        let by_path: HashMap<&PathBuf, &Track> = read.iter().map(|t| (&t.path, t)).collect();
        let tabs = self.tabs.iter_mut().map(|t| &mut t.entries);
        for e in std::iter::once(&mut self.playlist).chain(tabs).flatten() {
            if e.is_file() && e.track.is_placeholder() {
                if let Some(t) = by_path.get(&e.track.path) {
                    e.track = (*t).clone();
                }
            }
        }
    }

    /// Library tracks as they are; folders become their audio files (remembered between calls).
    fn expand(&self, paths: Vec<PathBuf>) -> Vec<PathBuf> {
        let mut out = vec![];
        for p in paths {
            if self.lib_index.contains_key(&p) {
                out.push(p);
            } else if p.is_dir() {
                out.extend(library::audio_files_cached(&p));
            } else if library::is_audio(&p) {
                out.push(p);
            }
        }
        out
    }

    pub fn add_paths(&mut self, paths: Vec<PathBuf>) {
        for p in self.expand(paths) {
            let e = self.entry_quick(&p);
            self.playlist.push(e);
        }
    }

    pub fn insert_next(&mut self, paths: Vec<PathBuf>) {
        let at = self.current.map(|c| c + 1).unwrap_or(0);
        let rows: Vec<PlEntry> = self.expand(paths).iter().map(|p| self.entry_quick(p)).collect();
        self.insert_rows(at, rows);
    }

    /// Insert rows at `at` (clamped), keeping the on-air row pointer right.
    pub fn insert_rows(&mut self, at: usize, rows: Vec<PlEntry>) {
        let at = at.min(self.playlist.len());
        let n = rows.len();
        self.playlist.splice(at..at, rows);
        if let Some(c) = self.current {
            if at <= c {
                self.current = Some(c + n);
            }
        }
        if let Some(j) = self.pending_jump {
            if at <= j {
                self.pending_jump = Some(j + n);
            }
        }
    }

    pub fn remove(&mut self, sel: &BTreeSet<usize>) {
        for &i in sel.iter().rev() {
            if i < self.playlist.len() {
                self.playlist.remove(i);
                self.current = match self.current {
                    Some(c) if c == i => None,
                    Some(c) if c > i => Some(c - 1),
                    o => o,
                };
                self.pending_jump = match self.pending_jump {
                    Some(j) if j == i => None,
                    Some(j) if j > i => Some(j - 1),
                    o => o,
                };
            }
        }
    }

    pub fn move_sel(&mut self, sel: &BTreeSet<usize>, up: bool) -> BTreeSet<usize> {
        let mut new = BTreeSet::new();
        let idx: Vec<usize> = if up { sel.iter().cloned().collect() } else { sel.iter().rev().cloned().collect() };
        let n = self.playlist.len();
        for i in idx {
            let j = if up {
                i.checked_sub(1)
            } else if i + 1 < n {
                Some(i + 1)
            } else {
                None
            };
            match j {
                Some(j) if !new.contains(&j) => {
                    self.playlist.swap(i, j);
                    if self.current == Some(i) {
                        self.current = Some(j);
                    } else if self.current == Some(j) {
                        self.current = Some(i);
                    }
                    new.insert(j);
                }
                _ => {
                    new.insert(i);
                }
            }
        }
        new
    }

    pub fn clear_playlist(&mut self) {
        self.playlist.clear();
        self.current = None;
        self.pending_jump = None;
    }

    pub fn shuffle(&mut self) {
        let start = self.current.map(|c| c + 1).unwrap_or(0).min(self.playlist.len());
        self.playlist[start..].shuffle(&mut rand::thread_rng());
    }

    /// Keep the on-air row pointing at the same row after the list was reordered.
    fn keep_current<F: FnOnce(&mut Vec<PlEntry>)>(&mut self, f: F) {
        let cur = self.current.and_then(|c| self.playlist.get(c)).map(|e| (e.track.path.clone(), e.title()));
        f(&mut self.playlist);
        self.current = cur.and_then(|(p, t)| self.playlist.iter().position(|e| e.track.path == p && e.title() == t));
        self.pending_jump = None;
    }

    pub fn sort_by(&mut self, by: &str) {
        let by = by.to_string();
        self.keep_current(|pl| match by.as_str() {
            "artist" => pl.sort_by_key(|e| (e.track.artist.to_lowercase(), e.track.title.to_lowercase())),
            "title" => pl.sort_by_key(|e| e.track.title.to_lowercase()),
            _ => pl.sort_by(|a, b| a.est_secs().total_cmp(&b.est_secs())),
        });
    }

    pub fn reverse(&mut self) {
        self.keep_current(|pl| pl.reverse());
    }

    /// Remove repeated files (keeps the first of each). Returns how many were removed.
    pub fn remove_duplicates(&mut self) -> usize {
        let before = self.playlist.len();
        let mut seen = std::collections::HashSet::new();
        self.keep_current(|pl| pl.retain(|e| !e.is_file() || seen.insert(e.track.path.clone())));
        before - self.playlist.len()
    }

    /// Remove rows that have already played (not the one on air).
    pub fn remove_played(&mut self) -> usize {
        let cur = self.current;
        let sel: BTreeSet<usize> = self.playlist.iter().enumerate().filter(|(i, e)| e.played && Some(*i) != cur).map(|(i, _)| i).collect();
        self.remove(&sel);
        sel.len()
    }

    /// Remove file rows whose file no longer exists.
    pub fn remove_missing(&mut self) -> usize {
        let sel: BTreeSet<usize> =
            self.playlist.iter().enumerate().filter(|(_, e)| e.is_file() && !e.track.path.exists()).map(|(i, _)| i).collect();
        self.remove(&sel);
        sel.len()
    }

    pub fn total_secs(&self) -> f32 {
        self.playlist.iter().map(|e| e.est_secs()).sum()
    }

    pub fn save_m3u(&self, path: &Path) {
        let mut s = String::from("#EXTM3U\n");
        for e in &self.playlist {
            s += &e.to_m3u();
        }
        let _ = std::fs::write(path, s);
    }

    /// Rows stored in an M3U (RadioMaster special rows included).
    pub fn read_m3u(&self, path: &Path) -> Vec<PlEntry> {
        self.m3u_rows(parse_m3u(path))
    }

    /// Playlist rows for what `parse_m3u` read.
    pub fn m3u_rows(&self, rows: Vec<M3uRow>) -> Vec<PlEntry> {
        rows.into_iter()
            .map(|r| match r {
                M3uRow::Row(e) => e,
                M3uRow::File(p, voice) => {
                    let mut e = self.entry_quick(&p);
                    if voice {
                        e.kind = ItemKind::VoiceTrack;
                    }
                    e
                }
            })
            .collect()
    }

    pub fn load_m3u(&mut self, path: &Path) {
        let rows = self.read_m3u(path);
        if rows.is_empty() && !path.exists() {
            return;
        }
        self.replace_rows(rows);
    }

    /// Replace the whole list (as loading an M3U does).
    pub fn replace_rows(&mut self, rows: Vec<PlEntry>) {
        self.playlist = rows;
        self.current = None;
        self.pending_jump = None;
    }

    // -------------------------------------------------------------- library
    fn reindex(&mut self) {
        self.lib_index = self.library.iter().enumerate().map(|(i, t)| (t.path.clone(), i)).collect();
        self.library_ver += 1;
    }

    pub fn start_scan(&mut self) {
        if self.forward(|_| sync::Cmd::Rescan) {
            return;
        }
        if self.scanning {
            return;
        }
        let folders = self.cfg.library_folders.clone();
        let (tx, rx) = mpsc::channel();
        self.scan_rx = Some(rx);
        self.scanning = true;
        self.scan_progress = 0;
        thread::spawn(move || {
            let mut out = vec![];
            for f in folders {
                for p in library::audio_files_in(Path::new(&f)) {
                    out.push(Track::from_path(&p));
                    if out.len() % 25 == 0 {
                        let _ = tx.send(ScanMsg::Progress(out.len()));
                    }
                }
            }
            let _ = tx.send(ScanMsg::Done(out));
        });
    }

    fn drain_scan(&mut self) {
        let mut done = None;
        if let Some(rx) = &self.scan_rx {
            while let Ok(m) = rx.try_recv() {
                match m {
                    ScanMsg::Progress(n) => self.scan_progress = n,
                    ScanMsg::Done(v) => done = Some(v),
                }
            }
        }
        if let Some(v) = done {
            self.library = v;
            self.reindex();
            self.save_library();
            self.scanning = false;
            self.scan_rx = None;
            self.say(format!("Library scan complete: {} tracks", self.library.len()));
        }
    }

    /// Save edited tags: the library, every playlist row and the on-air track show them at once, the
    /// file's own tags are written on a background thread, and library.json is saved so the edit
    /// survives a restart. If the file can't be written, the old tags come back.
    pub fn update_tags(&mut self, t: Track) {
        if self.forward(|_| sync::Cmd::WriteTags { track: t.clone() }) {
            return;
        }
        let old = self
            .lib_index
            .get(&t.path)
            .map(|&i| self.library[i].clone())
            .or_else(|| self.playlist_track(&t.path))
            .unwrap_or_else(|| Track::from_path(&t.path));
        self.apply_track(&t);
        let tx = self.tag_tx.clone();
        thread::spawn(move || {
            let r = library::write_tags(&t).map_err(|e| e.to_string());
            let _ = tx.send((t, old, r));
        });
    }

    /// Results of background tag writes.
    fn drain_tag_writes(&mut self) {
        while let Ok((t, old, r)) = self.tag_rx.try_recv() {
            let name = t.path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
            match r {
                Ok(()) => self.say(format!("Tags saved to {name}")),
                Err(e) => {
                    self.apply_track(&old);
                    self.say(format!("Tag write failed for {name}: {e}"));
                }
            }
        }
    }

    /// The track of a playlist row (any tab) that plays this file.
    fn playlist_track(&self, p: &Path) -> Option<Track> {
        std::iter::once(&self.playlist)
            .chain(self.tabs.iter().map(|t| &t.entries))
            .flatten()
            .find(|e| e.is_file() && e.track.path == p)
            .map(|e| e.track.clone())
    }

    /// Show a track's tags everywhere the file is used, and save the library and playlists.
    fn apply_track(&mut self, t: &Track) {
        if let Some(&i) = self.lib_index.get(&t.path) {
            self.library[i] = t.clone();
            self.library_ver += 1;
            self.save_library();
        }
        let tabs = self.tabs.iter_mut().map(|t| &mut t.entries);
        for e in std::iter::once(&mut self.playlist).chain(tabs).flatten() {
            if e.is_file() && e.track.path == t.path {
                e.track = t.clone();
            }
        }
        if let Some(o) = self.on_air.as_mut().filter(|o| o.path == t.path) {
            *o = t.clone();
        }
        self.save_tabs();
    }

    // ------------------------------------------------------- library cleanup
    /// Write library.json on the background writer.
    pub fn save_library(&self) {
        if self.link.is_some() {
            return;
        }
        if let Ok(s) = serde_json::to_string(&self.library) {
            write_in_background(data_dir().join("library.json"), s);
        }
    }

    /// Every file row in every playlist tab (the playing one included), as (path, label).
    pub fn playlist_files(&self) -> Vec<(PathBuf, String)> {
        let tabs = self.tabs.iter().map(|t| &t.entries);
        std::iter::once(&self.playlist)
            .chain(tabs)
            .flatten()
            .filter(|e| e.is_file())
            .map(|e| (e.track.path.clone(), e.track.label()))
            .collect()
    }

    /// Point everything that uses a file (library, playlist rows in every tab, cue points, play
    /// counts) at another one. `pairs`: old path, and the new file with its tags (read off the UI
    /// thread). When the new file is already in the library the old entry goes.
    pub fn relink(&mut self, pairs: Vec<(PathBuf, Track)>) {
        let tracks: HashMap<PathBuf, Track> = pairs
            .iter()
            .map(|(_, t)| (t.path.clone(), self.lib_index.get(&t.path).map(|&i| self.library[i].clone()).unwrap_or_else(|| t.clone())))
            .collect();
        let pairs: Vec<(PathBuf, PathBuf)> = pairs.into_iter().map(|(from, t)| (from, t.path)).collect();
        let map: HashMap<&PathBuf, &PathBuf> = pairs.iter().map(|(a, b)| (a, b)).collect();
        let in_lib: std::collections::HashSet<PathBuf> =
            pairs.iter().filter(|(_, to)| self.lib_index.contains_key(to)).map(|(_, to)| to.clone()).collect();
        self.library.retain(|t| map.get(&t.path).is_none_or(|to| !in_lib.contains(*to)));
        for t in self.library.iter_mut() {
            if let Some(to) = map.get(&t.path) {
                t.path = (*to).clone();
            }
        }
        self.reindex();
        let tabs = self.tabs.iter_mut().map(|t| &mut t.entries);
        for e in std::iter::once(&mut self.playlist).chain(tabs).flatten().filter(|e| e.is_file()) {
            if let Some(to) = map.get(&e.track.path) {
                e.track = tracks[*to].clone();
            }
        }
        for (from, to) in &pairs {
            if !self.cues.contains_key(to) {
                if let Some(c) = self.cues.remove(from) {
                    self.cues.insert(to.clone(), c);
                    self.cues_dirty = true;
                }
            }
            if let Some(n) = self.plays.remove(from) {
                let e = self.plays.entry(to.clone()).or_insert(n);
                *e = (*e).max(n);
                self.plays_dirty = true;
            }
        }
        self.save_library();
        self.save_all();
    }

    /// Take files out of the library (the files themselves are left alone).
    pub fn forget_tracks(&mut self, paths: &std::collections::HashSet<PathBuf>) {
        self.library.retain(|t| !paths.contains(&t.path));
        self.reindex();
        self.save_library();
    }

    /// Remove the playlist rows (in every tab) that play these files. Returns how many went.
    pub fn remove_rows_for(&mut self, paths: &std::collections::HashSet<PathBuf>) -> usize {
        let gone = |e: &PlEntry| e.is_file() && paths.contains(&e.track.path);
        let before: usize = self.playlist.len() + self.tabs.iter().map(|t| t.entries.len()).sum::<usize>();
        let sel: BTreeSet<usize> =
            self.playlist.iter().enumerate().filter(|(i, e)| gone(e) && Some(*i) != self.current).map(|(i, _)| i).collect();
        self.remove(&sel);
        for t in self.tabs.iter_mut() {
            let cur = t.current.and_then(|c| t.entries.get(c)).map(|e| (e.track.path.clone(), e.title()));
            t.entries.retain(|e| !gone(e));
            t.current = cur.and_then(|(p, n)| t.entries.iter().position(|e| e.track.path == p && e.title() == n));
        }
        let after: usize = self.playlist.len() + self.tabs.iter().map(|t| t.entries.len()).sum::<usize>();
        self.save_all();
        before - after
    }

    /// Tags the cleanup tool has written: show them in the library and the playlists.
    pub fn tags_written(&mut self, tracks: Vec<Track>) {
        for t in tracks {
            if let Some(&i) = self.lib_index.get(&t.path) {
                self.library[i] = t.clone();
            }
            let tabs = self.tabs.iter_mut().map(|t| &mut t.entries);
            for e in std::iter::once(&mut self.playlist).chain(tabs).flatten().filter(|e| e.is_file() && e.track.path == t.path) {
                e.track = t.clone();
            }
        }
        self.library_ver += 1;
        self.save_library();
        self.save_all();
    }

    // ------------------------------------------------------------- encoders
    pub fn start_encoder(&mut self, i: usize) {
        if self.forward(|_| sync::Cmd::EncoderStart { i }) {
            return;
        }
        if i >= self.cfg.encoders.len() {
            return;
        }
        if self.handles[i].as_ref().map(|h| h.is_running()).unwrap_or(false) {
            return;
        }
        self.handles[i] = Some(EncoderHandle::start(
            self.cfg.encoders[i].clone(),
            self.engine.clone(),
            self.now_text.clone(),
            self.cfg.ffmpeg_path.clone(),
        ));
    }

    pub fn stop_encoder(&mut self, i: usize) {
        if self.forward(|_| sync::Cmd::EncoderStop { i }) {
            return;
        }
        if let Some(Some(h)) = self.handles.get(i) {
            h.stop();
        }
    }

    pub fn add_encoder(&mut self) {
        self.cfg.encoders.push(Default::default());
        self.handles.push(None);
    }

    pub fn remove_encoder(&mut self, i: usize) {
        self.stop_encoder(i);
        self.cfg.encoders.remove(i);
        self.handles.remove(i);
    }

    fn push_metadata(&self, text: &str) {
        for (i, h) in self.handles.iter().enumerate() {
            if let Some(h) = h {
                if h.is_running() && self.cfg.encoders[i].send_metadata {
                    let (c, t) = (self.cfg.encoders[i].clone(), text.to_string());
                    thread::spawn(move || {
                        let _ = stream::send_metadata(&c, &t);
                    });
                }
            }
        }
    }

    // ------------------------------------------------- generator / ads / misc
    pub fn generate_playlist(&mut self, name: &str, append: bool) -> usize {
        if self.forward(|tab| sync::Cmd::Generate { tab, name: name.to_string(), append }) {
            return 0;
        }
        let Some(rows) = self.generated_rows(name, append) else { return 0 };
        let n = rows.iter().filter(|r| r.is_file()).count();
        if !append {
            self.clear_playlist();
        }
        self.playlist.extend(rows);
        n
    }

    /// When rows added now would start on air: after the playlist (`append`), or now.
    pub fn generate_start(&self, append: bool) -> DateTime<Local> {
        if !append || self.playlist.is_empty() {
            return self.now();
        }
        let k = self.playlist.len();
        let starts = self.projected_starts(true);
        let last = &self.playlist[k - 1];
        starts[k - 1].map(|s| s.at).unwrap_or_else(Local::now) + CDur::milliseconds((self.row_span(last) * 1000.0) as i64)
    }

    /// The playlist rows template `name` makes, laid out from when they would start (None: it
    /// made nothing; the reason is in the log).
    pub fn generated_rows(&mut self, name: &str, append: bool) -> Option<Vec<PlEntry>> {
        let Some(tpl) = self.cfg.templates.iter().find(|t| t.name == name).cloned() else {
            self.say(format!("Template '{name}' not found"));
            return None;
        };
        // advert / jingle rules used as pattern steps: their files join the pool
        let mut lib = self.library.clone();
        let mut preset: HashMap<String, Vec<usize>> = HashMap::new();
        let sources = tpl.pattern.iter().chain(tpl.dayparts.iter().flat_map(|d| d.pattern.iter())).map(|p| &p.category);
        let sources: Vec<String> = sources.cloned().collect();
        for src in &sources {
            let Some(id) = src.strip_prefix("rule:").and_then(|s| s.parse::<u64>().ok()) else { continue };
            if preset.contains_key(src) {
                continue;
            }
            let Some(r) = self.cfg.ad_rules.iter().find(|r| r.id == id).cloned() else { continue };
            let start = lib.len();
            for p in self.rule_pool(&r) {
                lib.push(self.entry_for(&p).track);
            }
            preset.insert(src.clone(), (start..lib.len()).collect());
        }
        let mut t = self.generate_start(append);
        let span = |tr: &Track| self.span_of(tr);
        let made = crate::generator::generate(&tpl, &self.cfg.categories, &lib, &preset, t.naive_local(), &span);
        if made.is_empty() {
            self.say("Generator produced nothing — scan the library and check category filters");
            return None;
        }
        let mut rows = vec![];
        let mins = tpl.marker_mins();
        for track in made {
            let span = self.span_of(&track);
            let row = PlEntry::file(track);
            let after = t + CDur::milliseconds((span * 1000.0) as i64);
            let mark = next_mark(t, &mins);
            rows.push(row);
            t = after;
            // this row runs over a marker time: the playlist gives way there once it ends
            if tpl.hour_markers && mark <= after {
                use chrono::Timelike;
                let extra = self.marker_rows(mark.hour(), mark.minute(), false, true, tpl.marker_rule);
                t += CDur::milliseconds((extra.iter().map(|r| r.est_secs()).sum::<f32>() * 1000.0) as i64);
                rows.extend(extra);
            }
        }
        Some(rows)
    }

    /// Put rows made by `generated_rows` (e.g. a preview the user liked) into the playlist.
    pub fn use_generated(&mut self, rows: Vec<PlEntry>, append: bool) {
        if !append {
            self.clear_playlist();
        }
        self.playlist.extend(rows);
    }

    fn export_now(&self, t: &Track) {
        let e = self.cfg.export.clone();
        if e.text_file.is_empty() && e.xml_file.is_empty() && e.http_url.is_empty() {
            return;
        }
        let (a, ti) = (t.artist.clone(), t.title.clone());
        thread::spawn(move || {
            let esc = |s: &str| s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;");
            if !e.text_file.is_empty() {
                let _ = std::fs::write(&e.text_file, format!("{a} - {ti}"));
            }
            if !e.xml_file.is_empty() {
                let _ = std::fs::write(
                    &e.xml_file,
                    format!(
                        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<nowplaying><artist>{}</artist><title>{}</title></nowplaying>\n",
                        esc(&a),
                        esc(&ti)
                    ),
                );
            }
            if !e.http_url.is_empty() {
                let url = e.http_url.replace("{artist}", &urlencoding::encode(&a)).replace("{title}", &urlencoding::encode(&ti));
                let _ = ureq::get(&url).timeout(std::time::Duration::from_secs(6)).call();
            }
        });
    }

    pub fn seek(&mut self, secs: f32) {
        if self.forward(|_| sync::Cmd::Seek { secs }) {
            return;
        }
        if let Err(e) = self.engine.seek(secs) {
            self.say(format!("Seek failed: {e}"));
        }
    }

    /// Jump `delta` seconds forward (back when negative) in the track on air.
    pub fn seek_by(&mut self, delta: f32) {
        // (the engine's own position is fresher than `status` when keys repeat; a mirror only has `status`)
        let st = if self.link.is_some() { self.status.clone() } else { self.engine.status() };
        if st.has_track {
            self.seek((st.pos + delta).clamp(0.0, st.total.max(0.0)));
        }
    }

    pub fn render_playlist(&self, out: PathBuf) {
        let paths: Vec<PathBuf> = self.playlist.iter().filter(|e| e.is_file()).map(|e| e.track.path.clone()).collect();
        let notify = self.notify.clone();
        thread::spawn(move || {
            let n2 = notify.clone();
            let res = crate::engine::render_wav(&paths, &out, &move |k, n| {
                *n2.lock() = format!("Rendering playlist… track {}/{}", k + 1, n);
            });
            *notify.lock() = match res {
                Ok(()) => format!("Rendered playlist to {}", out.display()),
                Err(e) => format!("Render failed: {e}"),
            };
        });
    }

    /// Playlist as CSV (time, type, title, length).
    pub fn export_csv(&self, out: &Path) -> std::io::Result<()> {
        let starts = self.projected_starts(true);
        let mut s = String::from("Start,Type,Artist,Title,Length,File\n");
        let q = |x: &str| format!("\"{}\"", x.replace('"', "'"));
        for (i, e) in self.playlist.iter().enumerate() {
            let at = starts.get(i).copied().flatten().map(|s| s.at.format("%H:%M:%S").to_string()).unwrap_or_default();
            s += &format!(
                "{},{},{},{},{},{}\n",
                at,
                e.type_label(),
                q(&e.track.artist),
                q(&if e.is_file() { e.track.title.clone() } else { e.title() }),
                e.length_text(),
                q(&if e.is_file() { e.track.path.display().to_string() } else { String::new() })
            );
        }
        std::fs::write(out, s)
    }

    // ------------------------------------------------------ history/events
    fn log_history(&mut self, text: &str, kind: &'static str, path: Option<&Path>, secs: f32) {
        let time = Local::now().format("%Y-%m-%d %H:%M:%S").to_string();
        let q = |s: &str| s.replace('"', "'").replace(['\n', '\r'], " ");
        let path = path.map(|p| p.to_string_lossy().to_string()).unwrap_or_default();
        let line = format!("\"{}\",\"{}\",\"{kind}\",\"{}\",\"{:.1}\"\n", time, q(text), q(&path), secs.max(0.0));
        append_in_background(data_dir().join("history.csv"), line);
        self.history.push(HistoryItem { time, text: text.to_string(), kind });
        if self.history.len() > 500 {
            self.history.remove(0);
        }
        self.log_sink.lock().push(format!("Started: {text}"));
    }

    /// Playback reached an Event row (`i`). Returns true when playback must not carry on to the
    /// next row: the event put another playlist on air, or stopped.
    fn row_event(&mut self, i: usize, action: ActionKind, path: &str, arg: f32, title: &str) -> bool {
        let path = path.trim();
        self.say(format!("Playlist {}", title.replacen("Event:", "event:", 1)));
        match action {
            ActionKind::LoadPlaylistAndPlay => {
                if Path::new(path).exists() {
                    self.load_m3u(Path::new(path)); // carries on from the new list's first row
                } else {
                    self.say(format!("Event: file not found: {path}"));
                }
            }
            ActionKind::PlayFile | ActionKind::InsertNext => {
                if Path::new(path).exists() {
                    let rows: Vec<PlEntry> = self.expand(vec![PathBuf::from(path)]).iter().map(|p| self.entry_quick(p)).collect();
                    self.insert_rows(i + 1, rows);
                } else {
                    self.say(format!("Event: file not found: {path}"));
                }
            }
            ActionKind::Stop => {
                self.stop();
                return true;
            }
            ActionKind::StartEncoder => self.start_encoder(arg as usize),
            ActionKind::StopEncoder => self.stop_encoder(arg as usize),
            ActionKind::SetVolume => self.set_volume(arg.clamp(0.0, 1.0)),
            ActionKind::GenerateReplace | ActionKind::GenerateAppend => {
                // a new playlist carries on from its first row; added tracks follow on after the list
                let n = self.generate_playlist(path, action == ActionKind::GenerateAppend);
                if n > 0 {
                    self.say(format!("Event: {n} tracks from template '{path}'"));
                }
            }
            ActionKind::RunRule => {
                self.fire_rule(arg as u64, Some(i));
            }
            ActionKind::SwitchPlaylist => self.run_command(&format!("PLAYLIST {path}")),
            ActionKind::Command => self.run_command(path),
            ActionKind::RestartPlaylist => {
                self.playlist.iter_mut().for_each(|e| e.played = false);
                self.pending_jump = Some(0);
            }
            // only scheduler events do these (playlist event rows don't carry an item)
            ActionKind::InsertItem | ActionKind::HourMarker => {}
        }
        // another playlist goes on air next tick: don't start this list's next row in between
        self.pending_tab.is_some() || self.state == PlayState::Stopped
    }

    pub fn run_event(&mut self, e: &Event) {
        if self.forward(|_| sync::Cmd::Event { event: e.clone() }) {
            return;
        }
        let xf = self.cfg.crossfade_secs;
        self.say(format!("Scheduler: {}", e.name));
        match e.action {
            ActionKind::LoadPlaylistAndPlay => {
                self.load_m3u(Path::new(&e.path));
                self.play_index(0, xf);
            }
            ActionKind::PlayFile => {
                self.insert_next(vec![PathBuf::from(&e.path)]);
                self.next();
            }
            ActionKind::InsertNext => self.insert_next(vec![PathBuf::from(&e.path)]),
            ActionKind::Stop => self.stop(),
            ActionKind::StartEncoder => self.start_encoder(e.arg as usize),
            ActionKind::StopEncoder => self.stop_encoder(e.arg as usize),
            ActionKind::SetVolume => self.set_volume(e.arg.clamp(0.0, 1.0)),
            ActionKind::GenerateReplace | ActionKind::GenerateAppend => {
                let append = e.action == ActionKind::GenerateAppend;
                let was_playing = self.state == PlayState::Playing;
                let n = self.generate_playlist(e.path.trim(), append);
                if n > 0 {
                    self.say(format!("Scheduler: {n} tracks from template '{}'", e.path.trim()));
                    if !append && was_playing {
                        self.play_index(0, xf); // a fresh playlist carries on playing
                    }
                }
            }
            ActionKind::RunRule => {
                self.fire_rule(e.arg as u64, None);
            }
            ActionKind::SwitchPlaylist => self.run_command(&format!("PLAYLIST {}", e.path.trim())),
            ActionKind::Command => self.run_command(e.path.trim()),
            ActionKind::RestartPlaylist => {
                self.playlist.iter_mut().for_each(|r| r.played = false);
                self.play_index(0, xf);
            }
            ActionKind::HourMarker => self.marker_now(Local::now(), e.arg as u64, e.play_now),
            ActionKind::InsertItem => {
                let Some(mut row) = e.item.clone() else {
                    self.say(format!("Scheduler: '{}' has nothing to insert", e.name));
                    return;
                };
                row.played = false;
                let at = self.current.map(|c| c + 1).unwrap_or(0);
                // the last one hasn't played yet (e.g. playback is stopped): don't pile them up
                let waiting = self.playlist.get(at).is_some_and(|r| !r.played && r.kind == row.kind && r.track.title == row.track.title);
                if !waiting {
                    self.insert_rows(at, vec![row]);
                }
                if e.play_now {
                    if self.state == PlayState::Stopped {
                        self.play_index(at, xf);
                    } else {
                        self.next();
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Timelike;

    fn playout() -> Playout {
        // keep test files out of the real settings folder
        std::env::set_var("XDG_CONFIG_HOME", std::env::temp_dir().join("rm_test_cfg"));
        Playout::new(Engine::new_detached(), Config::default())
    }

    fn file(name: &str, secs: f32) -> PlEntry {
        PlEntry::file(Track {
            path: PathBuf::from(format!("/nonexistent/{name}.mp3")),
            title: name.into(),
            duration: secs,
            ..Default::default()
        })
    }

    fn marker(t: DateTime<Local>, hard: bool, wait: bool) -> PlEntry {
        PlEntry::special(ItemKind::HourMarker { hour: t.hour(), minute: t.minute(), hard, wait }, "", 0.0)
    }

    #[test]
    fn plays_from_rules_are_logged_as_adverts_and_jingles() {
        use crate::config::AdRule;
        let mut p = playout();
        p.cfg.ad_rules = vec![
            AdRule { id: 1, adverts: true, folder: "/ads".into(), ..Default::default() },
            AdRule { id: 2, adverts: false, files: vec!["/j/id.mp3".into()], ..Default::default() },
        ];
        assert_eq!(p.kind_of(Path::new("/ads/sponsor.mp3")), "advert");
        assert_eq!(p.kind_of(Path::new("/j/id.mp3")), "jingle");
        assert_eq!(p.kind_of(Path::new("/music/song.mp3")), "song");
    }

    #[test]
    fn adverts_every_n_songs_in_order() {
        use crate::config::{AdRule, RotPick};
        let mut p = playout();
        let dir = std::env::temp_dir().join("rm_test_ads");
        let _ = std::fs::create_dir_all(&dir);
        let ads: Vec<String> = (0..3)
            .map(|i| {
                let f = dir.join(format!("ad{i}.wav"));
                crate::engine::write_wav(&f, &vec![0.0; 4410 * 2], 2, 44100).unwrap();
                f.to_string_lossy().to_string()
            })
            .collect();
        p.cfg.ad_rules = vec![AdRule {
            id: 7,
            name: "Adverts".into(),
            enabled: true,
            adverts: true,
            files: ads.clone(),
            every_songs: 2,
            count: 2,
            pick: RotPick::InOrder,
            ..Default::default()
        }];
        for i in 0..4 {
            p.playlist.push(file(&format!("song{i}"), 200.0));
        }
        let song = p.playlist[0].track.clone();
        p.apply_rotations(0, &song); // 1st song: nothing yet
        assert_eq!(p.playlist.len(), 4);
        p.apply_rotations(1, &song); // 2nd song: two adverts after row 1
        let names: Vec<String> = p.playlist.iter().map(|e| e.track.path.file_name().unwrap().to_string_lossy().to_string()).collect();
        assert_eq!(&names[2..4], ["ad0.wav", "ad1.wav"]);
        // an advert starting doesn't count as a song
        let ad = p.playlist[2].track.clone();
        p.apply_rotations(2, &ad);
        p.apply_rotations(3, &ad);
        assert_eq!(p.playlist.len(), 6);
        // next time it carries on where it stopped
        p.apply_rotations(4, &song);
        p.apply_rotations(5, &song);
        let names: Vec<String> = p.playlist.iter().map(|e| e.track.path.file_name().unwrap().to_string_lossy().to_string()).collect();
        assert_eq!(&names[6..8], ["ad2.wav", "ad0.wav"]);
    }

    #[test]
    fn rules_play_only_the_adverts_chosen_from_the_list() {
        use crate::config::{Ad, AdRule};
        let mut p = playout();
        let dir = std::env::temp_dir().join("rm_test_ad_list");
        let _ = std::fs::create_dir_all(&dir);
        p.cfg.ads = (0..3)
            .map(|i| {
                let f = dir.join(format!("spot{i}.wav"));
                crate::engine::write_wav(&f, &vec![0.0; 4410 * 2], 2, 44100).unwrap();
                Ad { id: i + 1, name: format!("Spot {i}"), path: f.to_string_lossy().to_string(), ..Default::default() }
            })
            .collect();
        let mut r = AdRule { adverts: true, use_ad_list: true, ..Default::default() };
        let names = |p: &Playout, r: &AdRule| -> Vec<String> {
            p.rule_pool(r).iter().map(|f| f.file_name().unwrap().to_string_lossy().to_string()).collect()
        };
        assert_eq!(names(&p, &r), ["spot0.wav", "spot1.wav", "spot2.wav"], "rules saved before stay on the whole list");
        r.ad_choose = true;
        r.ad_ids = vec![3, 1];
        assert_eq!(names(&p, &r), ["spot0.wav", "spot2.wav"]);
        p.cfg.ad_rules = vec![r.clone()];
        p.cfg.remove_ad(0);
        assert_eq!(p.cfg.ad_rules[0].ad_ids, [3], "a deleted advert leaves the rules");
        r.ad_ids.clear();
        assert!(names(&p, &r).is_empty(), "nothing ticked plays nothing");
    }

    #[test]
    fn plugins_make_ad_breaks_that_play_their_adverts() {
        let mut p = playout();
        let dir = std::env::temp_dir().join("rm_test_plugin_break");
        let _ = std::fs::create_dir_all(&dir);
        let f = dir.join("acme.wav");
        crate::engine::write_wav(&f, &vec![0.0; 4410 * 2], 2, 44100).unwrap();
        let msg = |s: &str| serde_json::from_str::<serde_json::Value>(s).unwrap();
        p.plugin_request("x", "x", &msg(&format!(r#"{{"do":"advert","path":{:?},"advertiser":"Acme"}}"#, f.to_string_lossy())));
        let id = p.cfg.ads.last().unwrap().id;
        p.plugin_request("x", "x", &msg(&format!(r#"{{"do":"ad_break","name":"Plugin break","times":["23:59"],"adverts":[{id}]}}"#)));
        let r = p.cfg.ad_rules.iter().find(|r| r.name == "Plugin break").unwrap().clone();
        assert!(r.is_break() && r.enabled);
        assert_eq!(p.rule_pool(&r), vec![f]);
        assert_eq!(p.plugin_state("ad_breaks", &serde_json::Value::Null)[0]["adverts"], json!([id]));
        p.plugin_request("x", "x", &msg(&format!(r#"{{"do":"remove_ad_break","id":{}}}"#, r.id)));
        assert!(p.cfg.ad_rules.iter().all(|x| x.id != r.id));
    }

    #[test]
    fn interrupting_breaks_count_down_and_cut_in() {
        use crate::config::{AdRule, Trigger};
        let mut p = playout();
        let dir = std::env::temp_dir().join("rm_test_breaks");
        let _ = std::fs::create_dir_all(&dir);
        let ad = dir.join("break.wav");
        crate::engine::write_wav(&ad, &vec![0.0; 4410 * 2], 2, 44100).unwrap();
        let rule = |id: u64, h: u32, m: u32, interrupt: bool| AdRule {
            id,
            name: format!("Break {id}"),
            enabled: true,
            adverts: true,
            trigger: Trigger::Times,
            times: vec![(h, m)],
            files: vec![ad.to_string_lossy().to_string()],
            interrupt,
            warn_secs: 30,
            ..Default::default()
        };
        p.cfg.ad_rules = vec![rule(1, 14, 30, true), rule(2, 15, 0, true), rule(3, 16, 0, false)];
        for i in 0..3 {
            p.playlist.push(file(&format!("song{i}"), 200.0));
        }
        p.current = Some(0);
        let at = |h, m, s| Local.with_ymd_and_hms(2026, 10, 20, h, m, s).unwrap();

        p.timed_rules(at(14, 29, 20));
        assert!(p.breaks.is_empty(), "too early for the countdown");
        p.timed_rules(at(14, 29, 31));
        assert_eq!(p.breaks.len(), 1, "the countdown starts 30 s before");
        assert_eq!((p.breaks[0].rule, p.breaks[0].at), (1, at(14, 30, 0).timestamp()));
        assert_eq!(p.breaks[0].titles.len(), 1);
        p.timed_rules(at(14, 29, 45));
        assert_eq!(p.breaks.len(), 1, "one countdown per break");
        assert_eq!(p.playlist.len(), 3, "nothing queued before zero");
        p.timed_rules(at(14, 30, 0));
        assert!(p.breaks.is_empty());
        assert_eq!(p.playlist.len(), 4);
        assert_eq!(p.playlist[1].track.path, ad, "the break goes straight after the track on air");
        p.timed_rules(at(14, 30, 40));
        assert!(p.breaks.is_empty() && p.playlist.len() == 4, "once per time");

        // skipped: nothing plays at 15:00
        p.timed_rules(at(14, 59, 40));
        assert_eq!(p.breaks.len(), 1);
        p.break_action(2, BreakAct::Skip);
        assert!(p.breaks.is_empty());
        p.timed_rules(at(15, 0, 0));
        assert!(p.breaks.is_empty() && p.playlist.len() == 4);

        // a rule that waits for the song on air gets no countdown
        p.timed_rules(at(15, 59, 45));
        assert!(p.breaks.is_empty());
        p.timed_rules(at(16, 0, 0));
        assert_eq!(p.playlist.len(), 5);
    }

    /// Real files (rules only play files that exist) with the lengths the library gives them.
    fn timed_files(p: &mut Playout, dir: &str, files: &[(&str, f32)]) -> Vec<String> {
        let dir = std::env::temp_dir().join(dir);
        let _ = std::fs::create_dir_all(&dir);
        files
            .iter()
            .map(|(name, secs)| {
                let f = dir.join(format!("{name}.wav"));
                crate::engine::write_wav(&f, &vec![0.0; 441 * 2], 2, 44100).unwrap();
                p.lib_index.insert(f.clone(), p.library.len());
                p.library.push(Track { path: f.clone(), title: name.to_string(), duration: *secs, ..Default::default() });
                f.to_string_lossy().to_string()
            })
            .collect()
    }

    fn titles(p: &Playout) -> Vec<String> {
        p.playlist.iter().map(|e| e.track.title.clone()).collect()
    }

    #[test]
    fn hourly_breaks_open_close_and_keep_to_their_length() {
        use crate::config::{AdRule, RotPick};
        let mut p = playout();
        let sj = timed_files(&mut p, "rm_test_hourly_sj", &[("SJ", 10.0)]);
        let lj = timed_files(&mut p, "rm_test_hourly_lj", &[("LJ", 10.0)]);
        let ads = timed_files(&mut p, "rm_test_hourly_ads", &[("ad1", 60.0), ("ad2", 120.0), ("ad3", 90.0), ("ad4", 60.0)]);
        let jingle = |id: u64, files: Vec<String>| AdRule { id, name: format!("J{id}"), enabled: false, files, ..Default::default() };
        let mut brk = AdRule::new_hourly_breaks(1, vec![10, 40], 5);
        (brk.use_ad_list, brk.files, brk.pick, brk.open_rule, brk.close_rule) = (false, ads, RotPick::All, 2, 3);
        p.cfg.ad_rules = vec![brk, jingle(2, sj), jingle(3, lj)];
        assert!(p.cfg.ad_rules[0].summary().contains("every hour at :10, :40"));

        // songs the station manager scheduled, and a listener request
        for name in ["on air", "scheduled 1", "request", "scheduled 2"] {
            p.playlist.push(file(name, 200.0));
        }
        p.current = Some(0);
        let at = |h, m, s| Local.with_ymd_and_hms(2026, 12, 10, h, m, s).unwrap();
        p.timed_rules(at(5, 10, 0));
        assert_eq!(p.playlist.len(), 4, "not before 06:00");
        p.timed_rules(at(7, 9, 0));
        assert_eq!(p.playlist.len(), 4);
        p.timed_rules(at(7, 10, 0));
        // opener, adverts up to 5 min (10 + 60 + 120 + 90 + 10 = 290 s; ad4 would make it 350 s), closer
        assert_eq!(titles(&p), ["on air", "SJ", "ad1", "ad2", "ad3", "LJ", "scheduled 1", "request", "scheduled 2"]);
        p.timed_rules(at(7, 10, 30));
        assert_eq!(p.playlist.len(), 9, "once at :10");
        // the advert left out goes first next time
        p.timed_rules(at(7, 40, 0));
        assert_eq!(&titles(&p)[1..6], ["SJ", "ad4", "ad1", "ad2", "LJ"]);
        assert_eq!(p.playlist.len(), 14, "nothing scheduled or requested is dropped");
        assert_eq!(&titles(&p)[11..], ["scheduled 1", "request", "scheduled 2"]);
    }

    #[test]
    fn breaks_start_at_the_nearest_song_change() {
        use crate::config::AdRule;
        let mut p = playout();
        let ads = timed_files(&mut p, "rm_test_nearest", &[("ad", 30.0)]);
        let mut brk = AdRule::new_hourly_breaks(1, vec![10], 0);
        (brk.use_ad_list, brk.files) = (false, ads);
        p.cfg.ad_rules = vec![brk];
        p.cfg.crossfade_secs = 0.0;
        for name in ["on air", "next", "after"] {
            p.playlist.push(file(name, 240.0));
        }
        p.current = Some(0);
        p.state = PlayState::Playing;
        p.status.total = 240.0;
        let at = |h, m, s| Local.with_ymd_and_hms(2026, 12, 10, h, m, s).unwrap();

        // the song on air ends at 08:09:00 and the next one would end at 08:13:00: 08:10 is nearer
        // to 08:09, so the break goes in now, before the next song
        p.status.pos = 230.0;
        p.timed_rules(at(8, 8, 50));
        assert_eq!(titles(&p), ["on air", "ad", "next", "after"]);
        p.timed_rules(at(8, 10, 0));
        assert_eq!(p.playlist.len(), 4, "not again when the time comes");

        // ends at 09:07:00, next one at 09:11:00: 09:10 is nearer the end of the next song, so it waits
        p.current = Some(2);
        p.playlist.push(file("later", 240.0));
        p.timed_rules(at(9, 6, 50));
        assert_eq!(p.playlist.len(), 5);
        // …and goes in after the song on air when the time comes, as usual
        p.timed_rules(at(9, 10, 0));
        assert_eq!(titles(&p), ["on air", "ad", "next", "ad", "after", "later"]);
    }

    #[test]
    fn dragging_rows_keeps_the_on_air_row() {
        let mut p = playout();
        for i in 0..6 {
            p.playlist.push(file(&format!("t{i}"), 60.0));
        }
        p.current = Some(1);
        let sel: BTreeSet<usize> = [3, 4].into_iter().collect();
        let new = p.move_rows(&sel, 1);
        let names: Vec<String> = p.playlist.iter().map(|e| e.track.title.clone()).collect();
        assert_eq!(names, ["t0", "t3", "t4", "t1", "t2", "t5"]);
        assert_eq!(new, [1, 2].into_iter().collect());
        assert_eq!(p.current, Some(3), "the playing row moved down with the insert");
        // to the end
        let sel: BTreeSet<usize> = [0].into_iter().collect();
        p.move_rows(&sel, 6);
        assert_eq!(p.playlist.last().unwrap().track.title, "t0");
    }

    #[test]
    fn hour_lines_go_where_the_hour_changes() {
        let mut p = playout();
        // 30 rows of 5 minutes = 2.5 hours from now (stopped: starts are projected from now)
        for i in 0..30 {
            p.playlist.push(file(&format!("t{i}"), 300.0 + p.cfg.crossfade_secs.min(150.0)));
        }
        let map = p.refresh_hour_info(false).expect("lines added");
        assert_eq!(map.len(), 30);
        let lines: Vec<usize> = p
            .playlist
            .iter()
            .enumerate()
            .filter(|(_, e)| matches!(e.kind, ItemKind::HourInfo { auto: true, .. }))
            .map(|(i, _)| i)
            .collect();
        assert!(lines.len() >= 2 && lines.len() <= 3, "{lines:?}");
        // each line's following row starts in a new hour
        let starts = p.projected_starts(false);
        for &l in &lines {
            let (a, b) = (starts[l - 1].unwrap().at, starts[l + 1].unwrap().at);
            assert_ne!(a.format("%H").to_string(), b.format("%H").to_string());
        }
        // nothing to do the second time
        assert!(p.refresh_hour_info(false).is_none());
        assert!(p.clear_hour_info().is_some());
        assert_eq!(p.playlist.len(), 30);
    }

    #[test]
    #[ignore]
    fn bench_projected_starts() {
        let mut p = playout();
        let now = Local::now();
        for i in 0..2000 {
            p.playlist.push(file(&format!("t{i}"), 200.0));
            if i % 15 == 0 {
                p.playlist.push(marker(now + chrono::Duration::minutes(i as i64 * 3), false, true));
            }
        }
        let t = std::time::Instant::now();
        for _ in 0..20 {
            std::hint::black_box(p.projected_starts(true));
        }
        eprintln!("projected_starts x{} rows: {:?} each", p.playlist.len(), t.elapsed() / 20);
    }

    #[test]
    fn rows_added_without_tags_get_them_in_the_background() {
        let dir = std::env::temp_dir().join("rm_test_quick_rows");
        let _ = std::fs::create_dir_all(&dir);
        let wav = dir.join("two_seconds.wav");
        crate::engine::write_wav(&wav, &vec![0.0; 44100 * 2 * 2], 2, 44100).unwrap();
        std::fs::write(dir.join("list.m3u"), "#EXTM3U\ntwo_seconds.wav\nmissing.wav\n").unwrap();
        let mut p = playout();
        let rows = p.m3u_rows(parse_m3u(&dir.join("list.m3u")));
        assert_eq!(rows.len(), 1, "files that don't exist are left out");
        assert!(rows[0].track.is_placeholder());
        assert_eq!(rows[0].track.title, "two_seconds");
        p.insert_rows(0, rows);
        let t0 = Instant::now();
        while p.playlist[0].track.duration == 0.0 && t0.elapsed() < std::time::Duration::from_secs(10) {
            std::thread::sleep(std::time::Duration::from_millis(20));
            p.drain_tags();
            // tests run side by side and another test's playout may have taken the result: ask again
            library::read_tags_later(&wav);
        }
        assert!((p.playlist[0].track.duration - 2.0).abs() < 0.1, "got {}", p.playlist[0].track.duration);
    }

    #[test]
    fn marker_target_is_the_nearest_time() {
        let base = Local.with_ymd_and_hms(2026, 10, 17, 23, 50, 0).unwrap();
        assert_eq!(marker_target(0, 0, base), Local.with_ymd_and_hms(2026, 10, 18, 0, 0, 0).unwrap());
        let early = Local.with_ymd_and_hms(2026, 10, 17, 0, 10, 0).unwrap();
        assert_eq!(marker_target(23, 0, early), Local.with_ymd_and_hms(2026, 10, 16, 23, 0, 0).unwrap());
    }

    #[test]
    fn markers_wait_skip_and_cut() {
        let mut p = playout();
        p.cfg.crossfade_secs = 3.0;
        p.cfg.fade.mode = FadeMode::Fixed;
        let now = Local::now();
        // a marker 4–5 minutes ahead (whole minute)
        let m = now + CDur::minutes(5);
        let target = marker_target(m.hour(), m.minute(), now);

        // early: the marker waits for its time
        p.playlist = vec![file("A", 60.0), marker(target, false, true), file("B", 60.0)];
        let s = p.projected_starts(false);
        assert_eq!(s[1].unwrap().at, target);
        assert_eq!(s[2].unwrap().at, target, "the row after a waiting marker starts on the hour");

        // late, soft marker: rows starting after the marker time are skipped, the marker
        // follows the track that is playing when the time comes
        let rows = |hard| {
            vec![file("A", 120.0), file("B", 120.0), file("C", 120.0), file("D", 120.0), marker(target, hard, true), file("E", 60.0)]
        };
        p.playlist = rows(false);
        let s = p.projected_starts(false);
        assert!(s[3].unwrap().skipped && !s[2].unwrap().skipped, "only D starts after the marker time");
        assert_eq!(s[4].unwrap().at, s[3].unwrap().at, "soft marker: after C finishes");

        // hard marker: cuts in exactly on time
        p.playlist = rows(true);
        let s = p.projected_starts(false);
        assert!(s[3].unwrap().skipped);
        assert_eq!(s[4].unwrap().at, target);
        assert_eq!(s[5].unwrap().at, target);
    }

    #[test]
    fn start_times_worked_out_on_demand_match_the_whole_list() {
        let mut p = playout();
        p.cfg.crossfade_secs = 3.0;
        p.cfg.fade.mode = FadeMode::Fixed;
        let now = Local::now();
        let at = |mins: i64| {
            let m = now + CDur::minutes(mins);
            marker_target(m.hour(), m.minute(), now)
        };
        // soft, hard and waiting markers, some reached late (rows before them skipped), some early
        p.playlist = vec![];
        for (k, (mins, hard, wait)) in
            [(5, false, true), (9, true, true), (40, false, true), (41, true, false), (90, false, false)].into_iter().enumerate()
        {
            for j in 0..4 {
                p.playlist.push(file(&format!("{k}-{j}"), 100.0 + j as f32 * 20.0));
            }
            p.playlist.push(marker(at(mins), hard, wait));
        }
        p.playlist.push(file("last", 60.0));
        let full = p.projected_starts(false);
        assert!(full.iter().flatten().any(|s| s.skipped), "the list has skipped rows to check");
        let same = |a: Option<Start>, b: Option<Start>| match (a, b) {
            (Some(a), Some(b)) => a.skipped == b.skipped && (a.at - b.at).num_milliseconds().abs() < 1000,
            (a, b) => a.is_none() && b.is_none(),
        };
        // each row on its own, and rows asked for out of order (scrolled down, then back up)
        for (r, &want) in full.iter().enumerate() {
            assert!(same(p.starts(false).get(r), want), "row {r}");
        }
        let mut s = p.starts(false);
        for r in (12..20).chain(0..full.len()).chain(30..40) {
            assert!(same(s.get(r), full.get(r).copied().flatten()), "row {r} out of order");
        }
    }

    #[test]
    fn playing_from_another_tab_puts_it_on_air() {
        let mut p = playout();
        let wav = std::env::temp_dir().join("rm_tab_test.wav");
        let tone: Vec<f32> = vec![0.1; crate::engine::SR as usize * 2];
        crate::engine::write_wav(&wav, &tone, 2, crate::engine::SR).unwrap();
        p.playlist = vec![file("main1", 60.0)];
        let t = p.new_tab(Some("Evening".into()));
        p.with_tab(t, |c| c.add_paths(vec![wav.clone()]));
        assert_eq!(p.playing_tab, 0);
        assert_eq!(p.playlist.len(), 1, "editing another tab leaves the on-air list alone");
        assert_eq!(p.tab_len(t), 1);
        // a row that fails to play does not take the tab on air
        p.with_tab(t, |c| c.playlist.insert(0, file("missing", 30.0)));
        assert_eq!(p.playing_tab, 0);
        p.put_tab_on_air(t);
        assert_eq!(p.playing_tab, t, "playing a row of the tab puts that tab on air");
        assert_eq!(p.on_air.as_ref().map(|x| x.path.clone()), Some(wav));
        assert_eq!(p.tab_rows(0).len(), 1, "the old list is kept in its own tab");
    }

    #[test]
    fn nested_with_tab_edits_the_viewed_tab() {
        let mut p = playout();
        p.playlist = vec![file("main1", 60.0)];
        let t = p.new_tab(Some("Evening".into()));
        let u = p.new_tab(Some("Night".into()));
        // a dialog drawn inside `with_tab` inserts into the same tab with another `with_tab`
        p.with_tab(t, |c| {
            assert_eq!(c.tab_len(t), 0);
            assert_eq!(c.tab_len(0), 1, "the on-air tab is still readable while another is swapped in");
            c.with_tab(t, |c| c.insert_rows(0, vec![file("eve1", 60.0)]));
            c.append_to_tab(0, vec![file("main2", 60.0)]);
            c.with_tab(u, |c| c.insert_rows(0, vec![file("night1", 60.0)]));
            c.with_tab(0, |c| c.insert_rows(0, vec![file("main0", 60.0)]));
            assert_eq!(c.tab_len(t), 1);
        });
        assert_eq!(p.playing_tab, 0);
        assert_eq!(p.playlist.iter().map(|e| e.title()).collect::<Vec<_>>(), ["main0", "main1", "main2"]);
        assert_eq!(p.tab_rows(t).iter().map(|e| e.title()).collect::<Vec<_>>(), ["eve1"]);
        assert_eq!(p.tab_rows(u).iter().map(|e| e.title()).collect::<Vec<_>>(), ["night1"]);
    }

    #[test]
    fn track_editor_tags_reach_the_file_and_library() {
        let mut p = playout();
        let wav = std::env::temp_dir().join("rm_tag_test.wav");
        crate::engine::write_wav(&wav, &vec![0.1; crate::engine::SR as usize], 2, crate::engine::SR).unwrap();
        p.library = vec![Track::from_path(&wav)];
        p.reindex();
        let t = p.new_tab(Some("Evening".into()));
        p.with_tab(t, |c| c.add_paths(vec![wav.clone()]));
        let mut edited = p.library[0].clone();
        (edited.artist, edited.title, edited.album) = ("Some Artist".into(), "New Title".into(), "Album".into());
        p.update_tags(edited);
        // shown everywhere straight away
        assert_eq!(p.library[0].title, "New Title");
        assert_eq!(p.tab_rows(t)[0].track.title, "New Title");
        let wait = || std::thread::sleep(std::time::Duration::from_millis(20));
        for _ in 0..250 {
            p.drain_tag_writes();
            if p.notify.lock().contains("Tags saved") {
                break;
            }
            wait();
        }
        let back = Track::from_path(&wav);
        assert_eq!((back.artist.as_str(), back.title.as_str(), back.album.as_str()), ("Some Artist", "New Title", "Album"));

        // a file that can't be written gets its old tags back
        let gone = Track { path: PathBuf::from("/nonexistent/rm_gone.mp3"), title: "Old".into(), ..Default::default() };
        p.library.push(gone.clone());
        p.reindex();
        p.update_tags(Track { title: "New".into(), ..gone });
        for _ in 0..250 {
            p.drain_tag_writes();
            if p.notify.lock().contains("Tag write failed") {
                break;
            }
            wait();
        }
        assert_eq!(p.library.last().unwrap().title, "Old");
    }

    #[test]
    fn scheduler_inserts_a_playlist_item_next() {
        let mut p = playout();
        p.playlist = vec![file("a", 180.0), file("b", 180.0)];
        p.current = Some(0);
        let e =
            Event { action: ActionKind::InsertItem, item: Some(PlEntry::special(ItemKind::TimeAnnounce, "", 4.0)), ..Default::default() };
        p.run_event(&e);
        assert_eq!(p.playlist.len(), 3);
        assert!(matches!(p.playlist[1].kind, ItemKind::TimeAnnounce), "goes in after the track on air");
        // it hasn't played yet when the next one comes round: no second copy
        p.run_event(&e);
        assert_eq!(p.playlist.len(), 3);
        // an event without an item does nothing
        p.run_event(&Event { action: ActionKind::InsertItem, ..Default::default() });
        assert_eq!(p.playlist.len(), 3);
    }

    /// a rule whose two files (2 s each) exist, so it has something to play
    fn rule_with_files(p: &mut Playout, id: u64, dir: &str) {
        let dir = std::env::temp_dir().join(dir);
        let _ = std::fs::create_dir_all(&dir);
        let mut files = vec![];
        for n in ["a", "b"] {
            let f = dir.join(format!("{n}.wav"));
            crate::engine::write_wav(&f, &vec![0.1; crate::engine::SR as usize * 4], 2, crate::engine::SR).unwrap();
            files.push(f.to_string_lossy().to_string());
        }
        p.cfg.ad_rules.push(crate::config::AdRule { id, name: "Break".into(), files, ..Default::default() });
    }

    #[test]
    fn template_markers_at_set_minutes_play_a_rule() {
        use crate::config::{Category, PatternItem, Template};
        let mut p = playout();
        rule_with_files(&mut p, 7, "rm_test_tpl_markers");
        p.library = (0..30)
            .map(|i| Track {
                path: PathBuf::from(format!("/m/t{i}.mp3")),
                artist: format!("A{i}"),
                title: format!("T{i}"),
                duration: 200.0,
                ..Default::default()
            })
            .collect();
        p.cfg.categories = vec![Category { name: "Music".into(), ..Default::default() }];
        let tpl = Template {
            name: "Breaks".into(),
            minutes: 180,
            pattern: vec![PatternItem { category: "Music".into(), count: 1 }],
            hour_markers: true,
            marker_minutes: vec![40, 10],
            marker_rule: 7,
            ..Default::default()
        };
        p.cfg.templates = vec![tpl.clone(), Template { name: "Off".into(), hour_markers: false, ..tpl }];
        let rows = p.generated_rows("Breaks", false).unwrap();
        let marks: Vec<usize> =
            rows.iter().enumerate().filter(|(_, r)| matches!(r.kind, ItemKind::HourMarker { .. })).map(|(i, _)| i).collect();
        assert!((5..=7).contains(&marks.len()), "two a hour over three hours ({})", marks.len());
        for &i in &marks {
            let ItemKind::HourMarker { minute, hard, .. } = rows[i].kind else { unreachable!() };
            assert!((minute == 10 || minute == 40) && !hard);
            assert!(
                matches!(rows[i + 1].kind, ItemKind::Event { action: ActionKind::RunRule, arg, .. } if arg as u64 == 7),
                "the rule follows each marker"
            );
            assert!(rows[i + 1].est_secs() > 1.0, "the rule row knows roughly how long it takes");
        }
        // switched off: no markers, as before
        let rows = p.generated_rows("Off", false).unwrap();
        assert!(rows.iter().all(|r| r.is_file()));
    }

    #[test]
    fn scheduler_markers_go_in_ahead_and_once() {
        use crate::scheduler::Event;
        let mut p = playout();
        rule_with_files(&mut p, 3, "rm_test_sched_markers");
        p.playlist = (0..12).map(|i| file(&format!("S{i}"), 180.0)).collect();
        p.current = Some(0);
        p.state = PlayState::Playing;
        let now = Local::now();
        let at = now + CDur::minutes(10);
        p.cfg.events = vec![Event { hour: at.hour(), minute: at.minute(), action: ActionKind::HourMarker, arg: 3.0, ..Default::default() }];
        p.place_markers(now);
        let k = p.upcoming_marker(at.hour(), at.minute()).expect("marker placed ahead");
        assert!((3..=6).contains(&k), "after the song playing at that time (row {k})");
        assert!(matches!(p.playlist[k + 1].kind, ItemKind::Event { action: ActionKind::RunRule, .. }));
        let n = p.playlist.len();
        p.marker_scan.clear();
        p.place_markers(now);
        assert_eq!(p.playlist.len(), n, "only once");
        // the time comes and the marker is already there: nothing more goes in
        p.marker_now(at, 3, false);
        assert_eq!(p.playlist.len(), n);

        // not placed (e.g. the playlist was replaced): it goes in after the track on air
        p.playlist = (0..3).map(|i| file(&format!("R{i}"), 180.0)).collect();
        p.current = Some(0);
        p.marker_now(at + CDur::minutes(1), 0, false);
        assert!(matches!(p.playlist[1].kind, ItemKind::HourMarker { .. }));
        assert_eq!(p.playlist.len(), 4, "no rule picked: just the marker");
    }

    #[test]
    fn generated_rows_follow_the_clock_and_go_in() {
        use crate::config::{Category, PatternItem, Template};
        let mut p = playout();
        p.library = (0..30)
            .map(|i| Track {
                path: PathBuf::from(format!("/m/t{i}.mp3")),
                artist: format!("A{i}"),
                title: format!("T{i}"),
                duration: 200.0,
                ..Default::default()
            })
            .collect();
        p.cfg.categories = vec![Category { name: "Music".into(), ..Default::default() }];
        p.cfg.templates = vec![Template {
            name: "Clock".into(),
            minutes: 130,
            pattern: vec![PatternItem { category: "Music".into(), count: 1 }],
            hour_markers: true,
            ..Default::default()
        }];
        let rows = p.generated_rows("Clock", false).unwrap();
        let marks = rows.iter().filter(|r| matches!(r.kind, ItemKind::HourMarker { .. })).count();
        assert!((2..=3).contains(&marks), "one per top of the hour in 130 minutes ({marks})");
        assert!(p.playlist.is_empty(), "a preview changes nothing");
        p.use_generated(rows.clone(), false);
        assert_eq!(p.playlist.len(), rows.len());
        let before = p.playlist.len();
        let n = p.generate_playlist("Clock", true);
        assert!(n > 0 && p.playlist.len() > before + n - 1, "appended after the list");
    }

    #[test]
    fn playlist_events_return_to_main_and_loop() {
        let mut p = playout();
        let dir = std::env::temp_dir().join("rm_test_events");
        let _ = std::fs::create_dir_all(&dir);
        let wav = |name: &str| {
            let f = dir.join(format!("{name}.wav"));
            crate::engine::write_wav(&f, &vec![0.1; crate::engine::SR as usize * 2], 2, crate::engine::SR).unwrap();
            p.entry_for(&f)
        };
        let ev = |action, path: &str| PlEntry::special(ItemKind::Event { action, path: path.into(), arg: 0.0 }, "", 0.0);
        let (m1, m2, e1) = (wav("main1"), wav("main2"), wav("evening1"));
        p.playlist = vec![m1.clone(), m2.clone(), ev(ActionKind::RestartPlaylist, "")];
        let evening = p.new_tab(Some("Evening".into()));
        p.with_tab(evening, |c| c.playlist = vec![e1.clone(), ev(ActionKind::SwitchPlaylist, "Main")]);
        let on_air = |p: &Playout| p.on_air.as_ref().map(|t| t.path.clone());

        // main is playing its first track when the scheduler puts the evening show on air
        assert!(p.play_index(0, 0.0));
        p.put_tab_on_air(evening);
        assert_eq!(p.playing_tab, evening);
        assert_eq!(on_air(&p), Some(e1.track.path.clone()));

        // the evening show ends on its event row: main comes back instead of dead air
        assert!(p.advance(0.0), "the event row holds playback for the switch");
        assert_eq!(p.pending_tab, Some(0));
        p.tick();
        assert_eq!(p.playing_tab, 0);
        assert!(p.state == PlayState::Playing);
        assert_eq!(on_air(&p), Some(m2.track.path.clone()), "main carries on where it left off");

        // main's last row plays it again from the top
        assert!(p.advance(0.0));
        assert_eq!(p.current, Some(0));
        assert_eq!(on_air(&p), Some(m1.track.path.clone()));
        assert!(!p.playlist[1].played, "a fresh loop");

        // a file event queues its file right after the row
        p.playlist = vec![m1.clone(), ev(ActionKind::InsertNext, &e1.track.path.to_string_lossy()), m2.clone()];
        assert!(p.play_index(0, 0.0));
        assert!(p.advance(0.0));
        assert_eq!(on_air(&p), Some(e1.track.path.clone()));
        assert_eq!(p.playlist.len(), 4);

        // a stop event ends playback
        p.playlist = vec![m1.clone(), ev(ActionKind::Stop, "")];
        assert!(p.play_index(0, 0.0));
        p.advance(0.0);
        assert!(p.state == PlayState::Stopped);
    }

    #[test]
    fn station_commands() {
        let mut p = playout();
        p.run_command("VOLUME 40");
        assert!((p.cfg.volume - 0.4).abs() < 1e-6);
        let t = p.new_tab(Some("Night".into()));
        p.run_command("playlist night");
        assert_eq!(p.pending_tab, Some(t));
        p.run_command("FLY TO THE MOON");
        p.drain_log();
        assert!(p.log.iter().any(|l| l.error && l.text.contains("Unknown command")));
    }

    #[test]
    fn shuffle_picks_unplayed_rows_that_play_something() {
        let mut p = playout();
        p.cfg.shuffle = true;
        p.playlist = vec![
            file("a", 60.0),
            PlEntry::special(ItemKind::Command("STOP".into()), "", 0.0),
            file("b", 60.0),
            PlEntry::special(ItemKind::Comment("note".into()), "", 0.0),
            file("c", 60.0),
        ];
        p.current = Some(0);
        p.playlist[0].played = true;
        let mut seen = vec![];
        for _ in 0..2 {
            let i = p.next_index().expect("an unplayed track");
            assert!(i == 2 || i == 4, "only tracks are picked, not {i}");
            assert!(!seen.contains(&i), "a row isn't picked twice in a round");
            p.playlist[i].played = true;
            p.current = Some(i);
            seen.push(i);
        }
        assert_eq!(p.next_index(), None, "the round is over and Loop is off");
        p.cfg.loop_playlist = true;
        assert!(p.next_index().is_some_and(|i| p.playlist[i].is_file()), "Loop starts a new round");
        // the pick made ahead is the one that plays
        p.playlist.iter_mut().for_each(|e| e.played = false);
        p.current = None;
        p.state = PlayState::Playing;
        p.plan_shuffle();
        let ahead = p.upcoming();
        assert!(ahead.is_some());
        assert_eq!(p.next_index(), ahead);
    }

    #[test]
    fn repeat_track_and_stop_after_this_track() {
        let mut p = playout();
        let wav = std::env::temp_dir().join("rm_repeat_test.wav");
        crate::engine::write_wav(&wav, &vec![0.1; crate::engine::SR as usize], 2, crate::engine::SR).unwrap();
        let entry = |t: &str| PlEntry::file(Track { title: t.into(), ..Track::from_path(&wav) });
        p.playlist = vec![entry("one"), entry("two"), entry("three")];
        assert!(p.play_index(0, 0.0));
        p.state = PlayState::Playing;
        // Repeat track plays the same row again when it ends…
        p.cfg.repeat_track = true;
        assert_eq!(p.upcoming(), Some(0));
        assert!(p.auto_next(Some(0.0)));
        assert_eq!(p.current, Some(0));
        // …unless a soft hour marker is due: that comes first
        p.pending_jump = Some(2);
        assert!(p.auto_next(Some(0.0)));
        assert_eq!(p.current, Some(2), "the due marker row beats the repeat");
        assert!(p.play_index(0, 0.0));
        assert!(p.auto_next(Some(0.0)));
        assert_eq!(p.current, Some(0), "and repeat carries on once the marker is done");
        // the rest of a container plays before a repeat too
        p.sub_queue.push_back(Track { title: "part2".into(), ..Track::from_path(&wav) });
        assert!(p.auto_next(Some(0.0)));
        assert!(p.sub_queue.is_empty(), "the container's next file played");
        assert_eq!(p.on_air.as_ref().map(|t| t.title.as_str()), Some("part2"));
        // Next still moves on
        p.next();
        assert_eq!(p.current, Some(1));
        p.cfg.repeat_track = false;
        assert_eq!(p.upcoming(), Some(2));
        // Stop after this track: nothing more starts, and it turns itself off (it wins over Repeat)
        p.cfg.repeat_track = true;
        p.set_stop_after(true);
        assert!(!p.auto_next(Some(0.0)));
        assert!(!p.stop_after);
        assert_eq!(p.current, Some(1));
        // …and Play then goes on with the next row instead of starting the same one again (#69),
        // even with Repeat track on
        p.state = PlayState::Stopped;
        assert!(p.resume_next);
        assert_eq!(p.upcoming(), Some(2));
        p.play_pressed(None);
        assert_eq!(p.current, Some(2));
        assert!(!p.resume_next);
        // picking a row by hand still plays that row
        p.set_stop_after(true);
        assert!(!p.auto_next(Some(0.0)));
        p.state = PlayState::Stopped;
        p.play_pressed(Some(0));
        assert_eq!(p.current, Some(0));
        p.cfg.repeat_track = false;
        // Stop clears it too
        p.set_stop_after(true);
        p.stop();
        assert!(!p.stop_after);
    }

    #[test]
    fn stop_after_every_track_stays_on() {
        let mut p = playout();
        let wav = std::env::temp_dir().join("rm_stop_every_test.wav");
        crate::engine::write_wav(&wav, &vec![0.1; crate::engine::SR as usize], 2, crate::engine::SR).unwrap();
        let entry = |t: &str| PlEntry::file(Track { title: t.into(), ..Track::from_path(&wav) });
        p.playlist = vec![entry("one"), entry("two"), entry("three")];
        p.set_stop_every(true);
        assert!(p.play_index(0, 0.0));
        p.state = PlayState::Playing;
        assert!(p.holds_at_end(), "no mix into the next track");
        for next in 1..3 {
            assert!(!p.auto_next(Some(0.0)), "stops when the item ends");
            p.state = PlayState::Stopped;
            assert!(p.cfg.stop_every, "and stays on");
            assert!(p.resume_next);
            assert_eq!(p.upcoming(), Some(next), "the next row is cued");
            p.play_pressed(None);
            assert_eq!(p.current, Some(next));
            p.state = PlayState::Playing;
        }
        // Stop doesn't turn it off; the switch (or STOPEVERY OFF) does
        p.stop();
        assert!(p.cfg.stop_every);
        p.run_command("STOPEVERY OFF");
        assert!(!p.cfg.stop_every);
        p.run_command("STOPEVERY");
        assert!(p.cfg.stop_every);
        // the settings key may be changed by a presenter on a server
        let new = Config { stop_every: true, ..Config::default() };
        assert_eq!(sync::cfg_denied(&Config::default(), &new, &crate::auth::Perms::presenter()), None);
    }

    #[test]
    fn stop_and_pause_rows_stop_the_playlist() {
        let wav = std::env::temp_dir().join("rm_stop_row_test.wav");
        crate::engine::write_wav(&wav, &vec![0.1; crate::engine::SR as usize], 2, crate::engine::SR).unwrap();
        let entry = |t: &str| PlEntry::file(Track { title: t.into(), ..Track::from_path(&wav) });
        for cmd in ["STOP", "pause"] {
            let mut p = playout();
            p.playlist = vec![
                entry("one"),
                PlEntry::special(ItemKind::Command(cmd.into()), "", 0.0),
                PlEntry::special(ItemKind::Comment("note".into()), "", 0.0),
                entry("two"),
            ];
            assert!(p.play_index(0, 0.0));
            p.state = PlayState::Playing;
            // the track on air plays out rather than mixing into the command
            assert!(p.holds_at_end(), "{cmd}: hold to the end");
            // the track ends: the row stops playback and nothing else starts
            assert!(!p.auto_next(Some(0.0)), "{cmd}: nothing starts");
            assert_eq!(p.state, PlayState::Stopped, "{cmd}");
            assert_eq!(p.current, Some(1), "{cmd}");
            // Play goes on after the row instead of landing on it again
            p.play_pressed(None);
            assert_eq!(p.current, Some(3), "{cmd}: Play carries on after the row");
            // Next onto the row stops there too, and double-clicking it does what it says
            assert!(p.play_index(0, 0.0));
            p.state = PlayState::Playing;
            p.next();
            assert_eq!((p.state, p.current), (PlayState::Stopped, Some(1)), "{cmd}: Next onto the row");
            assert!(p.play_index(1, 0.0));
            assert_eq!(p.state, PlayState::Stopped, "{cmd}: double-clicked row");
        }
        // STOP and PAUSE sent as station commands (scheduler, remote) are unchanged
        let mut p = playout();
        p.run_command("STOP");
        assert!(!p.resume_next);
    }
}
