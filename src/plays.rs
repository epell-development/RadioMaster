//! The play history (history.csv): one line per item that went on air, read back for reports
//! and for plugins (advert proof of play).

use chrono::NaiveDateTime;

/// One line of the play history.
#[derive(Clone, Debug)]
pub struct Play {
    pub at: NaiveDateTime,
    pub text: String,
    pub kind: String,
    pub path: String,
    pub secs: f32,
}

/// Read history.csv. Lines from before v0.2.4 only have time and text: their kind is guessed.
pub fn parse(csv: &str) -> Vec<Play> {
    let mut out = vec![];
    for line in csv.lines() {
        let line = line.trim();
        let Some(inner) = line.strip_prefix('"').and_then(|l| l.strip_suffix('"')) else { continue };
        let f: Vec<&str> = inner.split("\",\"").collect();
        let Some(at) = f.first().and_then(|t| NaiveDateTime::parse_from_str(t, "%Y-%m-%d %H:%M:%S").ok()) else { continue };
        let text = f.get(1).copied().unwrap_or("").to_string();
        let kind = match f.get(2) {
            Some(k) if !k.is_empty() => k.to_string(),
            _ if text.starts_with("Speech —") => "speech".into(),
            _ if text.starts_with("Time announcement") => "time".into(),
            _ => "song".into(),
        };
        out.push(Play {
            at,
            text,
            kind,
            path: f.get(3).copied().unwrap_or("").to_string(),
            secs: f.get(4).and_then(|s| s.parse().ok()).unwrap_or(0.0),
        });
    }
    out
}

pub fn load() -> Vec<Play> {
    parse(&std::fs::read_to_string(crate::config::data_dir().join("history.csv")).unwrap_or_default())
}
