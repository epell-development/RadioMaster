//! What plugins can do with adverts: add, change and remove adverts in the Adverts list, make ad
//! breaks and choose which adverts play in them, and read advert proof of play from the play
//! history. The playout calls these for the plugin messages `advert`, `remove_advert`,
//! `ad_break`, `remove_ad_break` and for `get` of `adverts`, `ad_breaks` and `ad_plays`.

use crate::config::{Ad, AdRule, Config, RotPick, Trigger};
use crate::plays::Play;
use chrono::{Duration, Local, NaiveDate};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::path::Path;

/// Most plays one `ad_plays` reply lists (the totals always count every play).
const MAX_PLAYS: usize = 5000;

const DAY_NAMES: [&str; 7] = ["mon", "tue", "wed", "thu", "fri", "sat", "sun"];

fn text(m: &Value, k: &str) -> Option<String> {
    m.get(k).and_then(Value::as_str).map(|s| s.trim().to_string())
}

fn num(m: &Value, k: &str) -> Result<Option<u32>, String> {
    match m.get(k) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v.as_u64().map(|n| Some(n.min(u32::MAX as u64) as u32)).ok_or(format!("\"{k}\" must be a whole number")),
    }
}

fn flag(m: &Value, k: &str) -> Result<Option<bool>, String> {
    match m.get(k) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v.as_bool().map(Some).ok_or(format!("\"{k}\" must be true or false")),
    }
}

fn ids(m: &Value, k: &str) -> Result<Option<Vec<u64>>, String> {
    match m.get(k) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Array(a)) => {
            a.iter().map(|v| v.as_u64().ok_or(format!("\"{k}\" must be a list of ids"))).collect::<Result<_, _>>().map(Some)
        }
        Some(v) => v.as_u64().map(|n| Some(vec![n])).ok_or(format!("\"{k}\" must be a list of ids")),
    }
}

/// A date (YYYY-MM-DD, or "" for no limit).
fn date(m: &Value, k: &str) -> Result<Option<String>, String> {
    match text(m, k) {
        None => Ok(None),
        Some(s) if s.is_empty() => Ok(Some(s)),
        Some(s) => {
            NaiveDate::parse_from_str(&s, "%Y-%m-%d").map(|_| Some(s)).map_err(|_| format!("\"{k}\" must be a date like 2026-12-31"))
        }
    }
}

/// Days of the week: seven true/false values (Monday first), or day names ["mon", "fri"].
fn days(m: &Value) -> Result<Option<[bool; 7]>, String> {
    let bad = || "\"days\" must be seven true/false values (Monday first) or day names like [\"mon\", \"sat\"]".to_string();
    let Some(v) = m.get("days").filter(|v| !v.is_null()) else { return Ok(None) };
    let a = v.as_array().ok_or_else(bad)?;
    let mut out = [false; 7];
    if a.len() == 7 && a.iter().all(Value::is_boolean) {
        for (o, b) in out.iter_mut().zip(a) {
            *o = b.as_bool().unwrap_or(false);
        }
        return Ok(Some(out));
    }
    for d in a {
        let d = d.as_str().ok_or_else(bad)?.trim().to_lowercase();
        let i = DAY_NAMES.iter().position(|n| d.starts_with(n)).ok_or_else(bad)?;
        out[i] = true;
    }
    Ok(Some(out))
}

fn day_names(d: &[bool; 7]) -> Vec<&'static str> {
    DAY_NAMES.iter().zip(d).filter(|(_, on)| **on).map(|(n, _)| *n).collect()
}

fn ad_json(cfg: &Config, a: &Ad) -> Value {
    json!({
        "id": a.id,
        "name": a.name,
        "advertiser": a.advertiser,
        "enabled": a.enabled,
        "path": a.path,
        "start_date": a.start_date,
        "end_date": a.end_date,
        "days": day_names(&a.days),
        "active_today": a.active(&Local::now()),
        "breaks": cfg.ad_rules.iter().filter(|r| r.is_break() && r.ad_ids.contains(&a.id)).map(|r| r.id).collect::<Vec<_>>(),
    })
}

fn hhmm(t: &(u32, u32)) -> String {
    format!("{:02}:{:02}", t.0, t.1)
}

fn break_json(r: &AdRule) -> Value {
    let when = match r.trigger {
        Trigger::Songs => "songs",
        Trigger::Minutes => "minutes",
        Trigger::Times if r.hourly => "hourly",
        Trigger::Times => "times",
    };
    json!({
        "id": r.id,
        "name": r.name,
        "enabled": r.enabled,
        "when": when,
        "every_songs": r.every_songs,
        "every_mins": r.every_mins,
        "times": r.times.iter().map(hhmm).collect::<Vec<_>>(),
        "minutes": r.minutes,
        "nearest": r.nearest,
        "max_mins": r.max_mins,
        // false: it plays every advert in the list (or a folder / chosen files), not chosen ones
        "chosen": r.is_break(),
        "adverts": if r.is_break() { r.ad_ids.clone() } else { vec![] },
        "from_date": r.from_date,
        "to_date": r.to_date,
        "days": day_names(&r.days),
        "from_hour": r.from_hour,
        "to_hour": r.to_hour,
    })
}

/// `get` `adverts`: the Adverts list.
pub fn adverts(cfg: &Config) -> Value {
    json!(cfg.ads.iter().map(|a| ad_json(cfg, a)).collect::<Vec<_>>())
}

/// `get` `ad_breaks`: every advert rule (ad breaks and other advert rules).
pub fn breaks(cfg: &Config) -> Value {
    json!(cfg.ad_rules.iter().filter(|r| r.adverts).map(break_json).collect::<Vec<_>>())
}

/// The advert in the Adverts list whose file is `path`.
pub fn advert_for<'a>(cfg: &'a Config, path: &Path) -> Option<&'a Ad> {
    cfg.ads.iter().find(|a| !a.path.is_empty() && Path::new(&a.path) == path)
}

/// `{"do": "advert", …}`: add an advert to the Adverts list, or change the one with `id`.
pub fn set_advert(cfg: &mut Config, m: &Value) -> Result<Value, String> {
    let breaks_in = ids(m, "breaks")?;
    if let Some(b) = &breaks_in {
        if let Some(bad) = b.iter().find(|id| !cfg.ad_rules.iter().any(|r| r.id == **id && r.adverts)) {
            return Err(format!("no ad break with id {bad}"));
        }
    }
    let path = text(m, "path");
    if let Some(p) = path.as_deref().filter(|p| !p.is_empty()) {
        if !Path::new(p).exists() {
            return Err(format!("file not found: {p}"));
        }
    }
    let (start, end, d, enabled) = (date(m, "start_date")?, date(m, "end_date")?, days(m)?, flag(m, "enabled")?);
    let i = match m.get("id").filter(|v| !v.is_null()) {
        Some(v) => {
            let id = v.as_u64().ok_or("\"id\" must be an advert id")?;
            cfg.ads.iter().position(|a| a.id == id).ok_or(format!("no advert with id {id}"))?
        }
        None => {
            let p = path.clone().filter(|p| !p.is_empty()).ok_or("a new advert needs a \"path\" (its audio file)")?;
            let mut a = cfg.new_ad();
            a.name = Path::new(&p).file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or(a.name);
            cfg.ads.push(a);
            cfg.ads.len() - 1
        }
    };
    let a = &mut cfg.ads[i];
    if let Some(v) = text(m, "name").filter(|s| !s.is_empty()) {
        a.name = v;
    }
    if let Some(v) = text(m, "advertiser") {
        a.advertiser = v;
    }
    if let Some(v) = path.filter(|p| !p.is_empty()) {
        a.path = v;
    }
    if let Some(v) = enabled {
        a.enabled = v;
    }
    if let Some(v) = start {
        a.start_date = v;
    }
    if let Some(v) = end {
        a.end_date = v;
    }
    if let Some(v) = d {
        a.days = v;
    }
    let id = a.id;
    if let Some(b) = breaks_in {
        for r in cfg.ad_rules.iter_mut().filter(|r| b.contains(&r.id)) {
            make_break(r);
            if !r.ad_ids.contains(&id) {
                r.ad_ids.push(id);
            }
        }
    }
    Ok(ad_json(cfg, &cfg.ads[i]))
}

/// `{"do": "remove_advert", "id": …}`: take an advert out of the list (and out of every break).
pub fn remove_advert(cfg: &mut Config, m: &Value) -> Result<Value, String> {
    let id = m.get("id").and_then(Value::as_u64).ok_or("\"id\" must be an advert id")?;
    let i = cfg.ads.iter().position(|a| a.id == id).ok_or(format!("no advert with id {id}"))?;
    let name = cfg.ads[i].name.clone();
    cfg.remove_ad(i);
    Ok(json!({ "id": id, "name": name, "removed": true }))
}

/// A rule that plays only the adverts chosen for it from the Adverts list. An advert rule that
/// played every advert in the list keeps doing so until adverts are chosen for it.
fn make_break(r: &mut AdRule) {
    if !r.ad_choose {
        r.ad_ids.clear();
    }
    r.adverts = true;
    r.use_ad_list = true;
    r.ad_choose = true;
}

/// "HH:MM" times for a break.
fn times(m: &Value) -> Result<Option<Vec<(u32, u32)>>, String> {
    let bad = || "\"times\" must be a list of times like [\"10:00\", \"14:30\"]".to_string();
    let Some(v) = m.get("times").filter(|v| !v.is_null()) else { return Ok(None) };
    let a = v.as_array().ok_or_else(bad)?;
    let mut out = vec![];
    for t in a {
        let (h, mi) = t.as_str().and_then(|s| s.trim().split_once(':')).ok_or_else(bad)?;
        let (h, mi): (u32, u32) = (h.parse().map_err(|_| bad())?, mi.parse().map_err(|_| bad())?);
        if h > 23 || mi > 59 {
            return Err(bad());
        }
        out.push((h, mi));
    }
    out.sort();
    out.dedup();
    if out.is_empty() {
        return Err(bad());
    }
    Ok(Some(out))
}

/// `{"do": "ad_break", …}`: make an ad break, or change the advert rule with `id`, and choose
/// which adverts it plays.
pub fn set_break(cfg: &mut Config, m: &Value) -> Result<Value, String> {
    let all_ids: Vec<u64> = cfg.ads.iter().map(|a| a.id).collect();
    let (set, add, del) = (ids(m, "adverts")?, ids(m, "add_adverts")?, ids(m, "remove_adverts")?);
    for v in [&set, &add].into_iter().flatten() {
        if let Some(bad) = v.iter().find(|id| !all_ids.contains(id)) {
            return Err(format!("no advert with id {bad}"));
        }
    }
    let t = times(m)?;
    let minutes = match m.get("minutes").filter(|v| !v.is_null()) {
        None => None,
        Some(v) => {
            let mut a: Vec<u32> = v
                .as_array()
                .and_then(|a| a.iter().map(|x| x.as_u64().filter(|n| *n < 60).map(|n| n as u32)).collect())
                .filter(|a: &Vec<u32>| !a.is_empty())
                .ok_or("\"minutes\" must be a list of minutes past the hour, like [10, 40]")?;
            a.sort();
            a.dedup();
            Some(a)
        }
    };
    let (songs, mins) = (num(m, "every_songs")?.filter(|n| *n > 0), num(m, "every_mins")?.filter(|n| *n > 0));
    if [t.is_some(), minutes.is_some(), songs.is_some(), mins.is_some()].iter().filter(|b| **b).count() > 1 {
        return Err("give only one of \"times\", \"minutes\", \"every_songs\" or \"every_mins\"".into());
    }
    let (from_date, to_date, d) = (date(m, "from_date")?, date(m, "to_date")?, days(m)?);
    let (from_hour, to_hour) = (num(m, "from_hour")?, num(m, "to_hour")?);
    if from_hour.into_iter().chain(to_hour).any(|h| h > 24) {
        return Err("\"from_hour\" and \"to_hour\" go from 0 to 24".into());
    }
    let (enabled, nearest, max_mins) = (flag(m, "enabled")?, flag(m, "nearest")?, num(m, "max_mins")?);
    let i = match m.get("id").filter(|v| !v.is_null()) {
        Some(v) => {
            let id = v.as_u64().ok_or("\"id\" must be an ad break id")?;
            cfg.ad_rules.iter().position(|r| r.id == id && r.adverts).ok_or(format!("no ad break with id {id}"))?
        }
        None => {
            if t.is_none() && minutes.is_none() && songs.is_none() && mins.is_none() {
                return Err("a new ad break needs \"times\", \"minutes\", \"every_songs\" or \"every_mins\"".into());
            }
            cfg.ad_rules.push(AdRule::new_break(cfg.new_rule_id(), (12, 0)));
            cfg.ad_rules.len() - 1
        }
    };
    let r = &mut cfg.ad_rules[i];
    if let Some(v) = text(m, "name").filter(|s| !s.is_empty()) {
        r.name = v;
    }
    if let Some(v) = t {
        (r.trigger, r.hourly, r.times) = (Trigger::Times, false, v);
    }
    if let Some(v) = minutes {
        (r.trigger, r.hourly, r.minutes) = (Trigger::Times, true, v);
    }
    if let Some(v) = songs {
        (r.trigger, r.every_songs) = (Trigger::Songs, v);
    }
    if let Some(v) = mins {
        (r.trigger, r.every_mins) = (Trigger::Minutes, v);
    }
    if let Some(v) = enabled {
        r.enabled = v;
    }
    if let Some(v) = nearest {
        r.nearest = v;
    }
    if let Some(v) = max_mins {
        r.max_mins = v;
    }
    if let Some(v) = from_date {
        r.from_date = v;
    }
    if let Some(v) = to_date {
        r.to_date = v;
    }
    if let Some(v) = d {
        r.days = v;
    }
    if let Some(v) = from_hour {
        r.from_hour = v;
    }
    if let Some(v) = to_hour {
        r.to_hour = v;
    }
    if set.is_some() || add.is_some() || del.is_some() {
        if !r.is_break() {
            make_break(r);
            r.pick = RotPick::All;
        }
        if set.is_some() {
            r.ad_ids.clear();
        }
        // keep the order given (adverts play in turn) without repeating one
        for id in set.into_iter().flatten().chain(add.into_iter().flatten()) {
            if !r.ad_ids.contains(&id) {
                r.ad_ids.push(id);
            }
        }
        if let Some(v) = del {
            r.ad_ids.retain(|x| !v.contains(x));
        }
    }
    Ok(break_json(r))
}

/// `{"do": "remove_ad_break", "id": …}`: delete an advert rule (its adverts stay in the list).
pub fn remove_break(cfg: &mut Config, m: &Value) -> Result<Value, String> {
    let id = m.get("id").and_then(Value::as_u64).ok_or("\"id\" must be an ad break id")?;
    let i = cfg.ad_rules.iter().position(|r| r.id == id && r.adverts).ok_or(format!("no ad break with id {id}"))?;
    let r = cfg.ad_rules.remove(i);
    for o in &mut cfg.ad_rules {
        if o.open_rule == id {
            o.open_rule = 0;
        }
        if o.close_rule == id {
            o.close_rule = 0;
        }
    }
    Ok(json!({ "id": id, "name": r.name, "removed": true }))
}

/// `get` `ad_plays`: advert proof of play from the play history, `from`–`to` (YYYY-MM-DD, the
/// last 7 days by default), for one `advert` (id), an `advertiser`, or every advert.
pub fn plays(cfg: &Config, all: &[Play], m: &Value) -> Result<Value, String> {
    let today = Local::now().date_naive();
    let day = |k: &str, def: NaiveDate| -> Result<NaiveDate, String> {
        match date(m, k)? {
            Some(s) if !s.is_empty() => Ok(NaiveDate::parse_from_str(&s, "%Y-%m-%d").unwrap_or(def)),
            _ => Ok(def),
        }
    };
    let to = day("to", today)?;
    let from = day("from", to - Duration::days(6))?;
    let wanted: Option<Vec<&Ad>> = match (m.get("advert").and_then(Value::as_u64), text(m, "advertiser").filter(|s| !s.is_empty())) {
        (Some(id), _) => Some(vec![cfg.ads.iter().find(|a| a.id == id).ok_or(format!("no advert with id {id}"))?]),
        (None, Some(who)) => Some(cfg.ads.iter().filter(|a| a.advertiser.trim().eq_ignore_ascii_case(&who)).collect()),
        (None, None) => None,
    };
    let mut list = vec![];
    // (advert id, "") or (0, text) → plays, seconds, first, last
    let mut totals: BTreeMap<(u64, String), (u32, f32, String, String)> = BTreeMap::new();
    let mut count = 0;
    for p in all.iter().filter(|p| p.at.date() >= from && p.at.date() <= to) {
        let ad = advert_for(cfg, Path::new(&p.path));
        let keep = match &wanted {
            Some(w) => ad.is_some_and(|a| w.iter().any(|x| x.id == a.id)),
            None => p.kind == "advert" || ad.is_some(),
        };
        if !keep {
            continue;
        }
        count += 1;
        let at = p.at.format("%Y-%m-%d %H:%M:%S").to_string();
        // one total per advert in the list; plays of other adverts are grouped by their text
        let key = match ad {
            Some(a) => (a.id, String::new()),
            None => (0, p.text.clone()),
        };
        let t = totals.entry(key).or_insert((0, 0.0, at.clone(), at.clone()));
        t.0 += 1;
        t.1 += p.secs;
        t.3 = at.clone();
        if list.len() < MAX_PLAYS {
            list.push(json!({
                "time": at,
                "text": p.text,
                "path": p.path,
                "secs": p.secs,
                "advert": ad.map(|a| a.id),
                "advertiser": ad.map(|a| a.advertiser.clone()).unwrap_or_default(),
            }));
        }
    }
    let totals: Vec<Value> = totals
        .into_iter()
        .map(|((id, text), (n, secs, first, last))| {
            let ad = cfg.ads.iter().find(|a| a.id == id);
            json!({
                "advert": (id != 0).then_some(id),
                "name": ad.map(|a| a.name.clone()).unwrap_or(text),
                "advertiser": ad.map(|a| a.advertiser.clone()).unwrap_or_default(),
                "plays": n,
                "secs": secs,
                "first": first,
                "last": last,
            })
        })
        .collect();
    Ok(json!({
        "from": from.format("%Y-%m-%d").to_string(),
        "to": to.format("%Y-%m-%d").to_string(),
        "count": count,
        "truncated": count > list.len(),
        "totals": totals,
        "plays": list,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg_with_file() -> (Config, String) {
        let dir = std::env::temp_dir().join("rm_test_plugin_ads");
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("Acme spring.mp3");
        std::fs::write(&f, b"x").unwrap();
        (Config::default(), f.to_string_lossy().to_string())
    }

    #[test]
    fn plugins_add_adverts_and_breaks() {
        let (mut c, f) = cfg_with_file();
        assert!(set_advert(&mut c, &json!({ "name": "x" })).is_err(), "a new advert needs a file");
        assert!(set_advert(&mut c, &json!({ "path": "/no/such/file.mp3" })).is_err());
        let a = set_advert(&mut c, &json!({ "path": f, "advertiser": "Acme", "days": ["mon", "fri"], "end_date": "2027-01-31" })).unwrap();
        let id = a["id"].as_u64().unwrap();
        assert_eq!(a["name"], "Acme spring");
        assert_eq!(c.ads[0].days, [true, false, false, false, true, false, false]);
        assert!(set_advert(&mut c, &json!({ "id": id, "end_date": "soon" })).is_err());

        assert!(set_break(&mut c, &json!({ "name": "Morning" })).is_err(), "a new break needs a time");
        assert!(set_break(&mut c, &json!({ "times": ["10:00"], "adverts": [99] })).is_err());
        assert!(set_break(&mut c, &json!({ "times": ["10:00"], "minutes": [10] })).is_err());
        let b = set_break(&mut c, &json!({ "name": "Morning", "times": ["10:30", "08:00"], "adverts": [id, id] })).unwrap();
        let bid = b["id"].as_u64().unwrap();
        assert_eq!(b["times"], json!(["08:00", "10:30"]));
        assert_eq!(b["adverts"], json!([id]));
        let r = c.ad_rules.iter().find(|r| r.id == bid).unwrap();
        assert!(r.is_break() && r.enabled && r.trigger == Trigger::Times && !r.hourly);

        // a second advert goes into the break from either side
        let a2 = set_advert(&mut c, &json!({ "path": f, "name": "Acme summer", "breaks": [bid] })).unwrap()["id"].as_u64().unwrap();
        assert_eq!(adverts(&c)[1]["breaks"], json!([bid]));
        let b = set_break(&mut c, &json!({ "id": bid, "minutes": [10, 40], "max_mins": 4, "remove_adverts": [id] })).unwrap();
        assert_eq!((b["when"].as_str(), b["adverts"].clone()), (Some("hourly"), json!([a2])));

        remove_advert(&mut c, &json!({ "id": a2 })).unwrap();
        assert!(c.ad_rules.iter().all(|r| r.ad_ids.is_empty()));
        assert_eq!(breaks(&c).as_array().unwrap().len(), 1);
        remove_break(&mut c, &json!({ "id": bid })).unwrap();
        assert!(breaks(&c).as_array().unwrap().is_empty());
        assert!(remove_break(&mut c, &json!({ "id": bid })).is_err());
    }

    #[test]
    fn a_list_rule_gets_chosen_adverts_only_when_asked() {
        let (mut c, f) = cfg_with_file();
        let id = set_advert(&mut c, &json!({ "path": f })).unwrap()["id"].as_u64().unwrap();
        c.ad_rules = vec![AdRule { id: 7, adverts: true, use_ad_list: true, ..Default::default() }];
        set_break(&mut c, &json!({ "id": 7, "every_songs": 3 })).unwrap();
        assert!(!c.ad_rules[0].is_break(), "still plays the whole list");
        set_break(&mut c, &json!({ "id": 7, "add_adverts": [id] })).unwrap();
        assert!(c.ad_rules[0].is_break());
        assert_eq!(c.ad_rules[0].ad_ids, [id]);
        // a jingle rule is not an ad break
        c.ad_rules.push(AdRule { id: 8, adverts: false, ..Default::default() });
        assert!(set_break(&mut c, &json!({ "id": 8, "add_adverts": [id] })).is_err());
    }

    #[test]
    fn proof_of_play_for_plugins() {
        let (mut c, f) = cfg_with_file();
        let id = set_advert(&mut c, &json!({ "path": f, "advertiser": "Acme" })).unwrap()["id"].as_u64().unwrap();
        let csv = format!(
            "\"2026-12-01 08:00:00\",\"Acme spring\",\"advert\",\"{f}\",\"30.0\"\n\
             \"2026-12-01 08:01:00\",\"A song\",\"song\",\"/m/song.mp3\",\"200.0\"\n\
             \"2026-12-02 09:00:00\",\"Other ad\",\"advert\",\"/ads/other.mp3\",\"20.0\"\n\
             \"2026-12-03 10:00:00\",\"Acme - Spring (new tags)\",\"advert\",\"{f}\",\"30.0\"\n\
             \"2026-12-20 10:00:00\",\"Acme spring\",\"advert\",\"{f}\",\"30.0\"\n"
        );
        let all = crate::plays::parse(&csv);
        let r = plays(&c, &all, &json!({ "from": "2026-12-01", "to": "2026-12-07" })).unwrap();
        assert_eq!(r["count"], 3);
        let r = plays(&c, &all, &json!({ "from": "2026-12-01", "to": "2026-12-07", "advertiser": "acme" })).unwrap();
        assert_eq!(r["count"], 2);
        assert_eq!(r["totals"].as_array().unwrap().len(), 1, "one total per advert, whatever its text");
        assert_eq!(r["totals"][0]["plays"], 2);
        assert_eq!(r["totals"][0]["secs"], 60.0);
        assert_eq!(r["totals"][0]["advert"], id);
        assert_eq!(r["totals"][0]["last"], "2026-12-03 10:00:00");
        assert_eq!(r["plays"][0]["advert"], id);
        assert!(plays(&c, &all, &json!({ "advert": 999 })).is_err());
        assert!(plays(&c, &all, &json!({ "from": "yesterday" })).is_err());
    }
}
