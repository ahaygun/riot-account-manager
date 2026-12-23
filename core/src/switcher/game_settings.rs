//! Named records of League's in-game settings: hotkeys, HUD, camera,
//! sound, chat. Riot keeps these with each account and hands them out at
//! sign-in, so every account comes up with its own. A record is a copy the
//! user made on purpose; putting one in place is the only thing here that
//! changes anything, and it happens only when the user asks for it.
//! Switching accounts never comes near this file.
//!
//! The copying is done by asking the League client. Its files on disk are
//! no use for it: the client replaces them with the account's own copy at
//! every sign-in.

use super::*;
use crate::api::{LeagueSettings, SettingsPart};
use serde_json::{Map, Value};

/// The longest name a record can have.
const NAME_LEN: usize = 40;

/// Whole sections that belong to this computer rather than to the account:
/// graphics, microphone, recording. League keeps them on the PC, where
/// they stay the same whoever signs in, so a record leaves them alone.
const PC_SECTIONS: [&str; 5] = ["Performance", "Voice", "Mobile", "Highlights", "Replay"];
/// The same, for single settings among the general ones: the screen, the
/// language, and which game version wrote the file.
const PC_SETTINGS: [&str; 12] = [
    "CfgVersion", "Width", "Height", "WindowMode", "WaitForVerticalSync", "SystemMouseSpeed", "HideEyeCandy", "ShowGodray", "EnableLightFx",
    "EnableReplayApi", "LanguageIndex", "LanguageLocaleRegion",
];

/// One saved copy.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
struct Record {
    id: String,
    name: String,
    /// The account it was copied from, by the name it had then.
    account: Option<String>,
    /// Unix seconds.
    at: u64,
    /// Made by the app before it put another record in place.
    automatic: bool,
    game: Value,
    input: Value,
}

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(default)]
struct Records {
    records: Vec<Record>,
}

/// A record as the window shows it.
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct SettingsRecord {
    pub id: String,
    pub name: String,
    pub account: Option<String>,
    pub at: u64,
    pub automatic: bool,
    /// The League client has exactly these settings right now.
    pub in_use: bool,
}

/// What can be done right now, and with what.
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct GameSettings {
    pub records: Vec<SettingsRecord>,
    /// "ready", "busy" (in a queue or a match) or "closed" (the League
    /// client is not up, or not far enough up to say).
    pub league: &'static str,
    /// The account the League client is signed in to.
    pub account: Option<String>,
}

/// What came of putting a record in place.
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct Applied {
    pub name: String,
    pub account: Option<String>,
    /// Settings that were different and were sent.
    pub changed: usize,
    /// Of those, the ones the client still has otherwise. `None` when it
    /// could not be asked again.
    pub not_taken: Option<usize>,
    /// The client said it saved them to the account.
    pub saved: bool,
    /// The record made of the settings that were there before; `None` when
    /// they were already in one.
    pub backup: Option<String>,
}

/// `values` without what belongs to the computer.
fn portable(values: Value) -> Value {
    let Value::Object(sections) = values else { return Value::Object(Map::new()) };
    let one_of = |list: &[&str], name: &str| list.iter().any(|l| l.eq_ignore_ascii_case(name));
    Value::Object(
        sections
            .into_iter()
            .filter(|(section, _)| !one_of(&PC_SECTIONS, section))
            .map(|(section, values)| match values {
                Value::Object(values) => (section, Value::Object(values.into_iter().filter(|(name, _)| !one_of(&PC_SETTINGS, name)).collect())),
                other => (section, other),
            })
            .collect(),
    )
}

/// Whether two values are the same setting. The client keeps fractions in
/// single precision, so what was 0.33 can come back as 0.3300000131.
fn same(a: &Value, b: &Value) -> bool {
    match (a.as_f64(), b.as_f64()) {
        (Some(a), Some(b)) => (a - b).abs() <= 1e-4 * a.abs().max(1.0),
        _ => a == b,
    }
}

/// The part of `want` that `have` does not already say; `None` when there
/// is no such part. What `have` says beyond that does not count.
fn missing(have: &Value, want: &Value) -> Option<Value> {
    match want {
        Value::Object(want) => {
            let rest: Map<String, Value> = want
                .iter()
                .filter_map(|(key, value)| missing(have.get(key).unwrap_or(&Value::Null), value).map(|m| (key.clone(), m)))
                .collect();
            (!rest.is_empty()).then_some(Value::Object(rest))
        }
        want => (!same(have, want)).then(|| want.clone()),
    }
}

/// What `values` says about the settings named in `of`.
fn as_it_was(values: &Value, of: &Value) -> Option<Value> {
    match of {
        Value::Object(of) => {
            let part: Map<String, Value> = of.iter().filter_map(|(key, inner)| as_it_was(values.get(key)?, inner).map(|v| (key.clone(), v))).collect();
            (!part.is_empty()).then_some(Value::Object(part))
        }
        _ => Some(values.clone()),
    }
}

fn count(values: &Value) -> usize {
    match values {
        Value::Object(map) => map.values().map(count).sum(),
        _ => 1,
    }
}

/// The settings of `record` that `now` does not have, by part.
fn to_send(now: &LeagueSettings, record: &Record) -> Vec<(SettingsPart, Value)> {
    [(SettingsPart::Game, missing(&now.game, &record.game)), (SettingsPart::Input, missing(&now.input, &record.input))]
        .into_iter()
        .filter_map(|(part, values)| values.map(|v| (part, v)))
        .collect()
}

/// Going back to `record` would bring back everything `now` says.
fn holds(record: &Record, now: &LeagueSettings) -> bool {
    missing(&record.game, &now.game).is_none() && missing(&record.input, &now.input).is_none()
}

impl Records {
    fn find(&self, id: &str) -> Result<usize> {
        self.records.iter().position(|r| r.id == id).ok_or(Error::UnknownSettings)
    }

    fn taken(&self, name: &str, except: Option<&str>) -> bool {
        self.records.iter().any(|r| Some(r.id.as_str()) != except && r.name.to_lowercase() == name.to_lowercase())
    }

    /// Adds a record at the end. Its id is new, so nothing is replaced.
    fn add(&mut self, name: String, account: Option<String>, at: u64, automatic: bool, now: &LeagueSettings) {
        let id = (0..).map(|n| format!("{at:x}-{n}")).find(|id| self.find(id).is_err()).unwrap_or_default();
        self.records.push(Record { id, name, account, at, automatic, game: now.game.clone(), input: now.input.clone() });
    }
}

fn settings_name(name: &str) -> Result<String> {
    Ok(clean(name, "Ad")?.chars().take(NAME_LEN).collect::<String>().trim_end().to_string())
}

impl Switcher {
    fn records_file(&self) -> PathBuf {
        self.env.data_dir.join("game-settings.bin")
    }

    /// The saved records. A file that is there but cannot be read is an
    /// error and stays as it is; it is never taken for an empty list.
    fn records(&self) -> Result<Records> {
        match std::fs::read(self.records_file()) {
            Ok(blob) => Ok(serde_json::from_slice(&self.vault.open(&blob)?).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Records::default()),
            Err(e) => Err(e.into()),
        }
    }

    /// Sealed the way the account list is, whose names it repeats.
    fn save_records(&self, records: &Records) -> Result<()> {
        let json = serde_json::to_vec(records).map_err(io::Error::other)?;
        Ok(store::write_atomic(&self.records_file(), &vault::seal_with(None, &json)?)?)
    }

    fn one_at_a_time(&self) -> std::sync::MutexGuard<'_, ()> {
        self.settings_lock.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The settings of the account the League client is signed in to.
    /// During a match the game has its own copy, and writes it back when
    /// it ends: what the client says then is old, and what it is told is
    /// lost. In a queue one can start at any moment.
    fn present_settings(&self) -> Result<LeagueSettings> {
        if !self.procs.running(&["League of Legends.exe".to_string()]).is_empty() {
            return Err(Error::LeagueBusy);
        }
        match self.api.league_phase().as_deref() {
            None => return Err(Error::LeagueNotOpen),
            Some("None" | "Lobby" | "EndOfGame") => {}
            Some(_) => return Err(Error::LeagueBusy),
        }
        let now = self.api.league_settings().ok_or(Error::LeagueNotOpen)?;
        let now = LeagueSettings { game: portable(now.game), input: portable(now.input) };
        if count(&now.game) + count(&now.input) == 0 {
            return Err(Error::LeagueNotOpen);
        }
        Ok(now)
    }

    /// What to call the account the League client is signed in to: its
    /// name here, or its Riot ID when it is not a saved one.
    fn league_account(&self) -> Option<String> {
        let info = self.api.league()?;
        let state = self.state().unwrap_or_default();
        let known = info.puuid.as_ref().and_then(|_| owner_by(&state, info.puuid.as_ref())).map(|a| a.name.clone());
        known.or(info.riot_id)
    }

    /// The records, and whether anything can be done with them now.
    pub fn game_settings(&self) -> Result<GameSettings> {
        let records = self.records()?;
        let now = self.present_settings();
        let league = match &now {
            Ok(_) => "ready",
            Err(Error::LeagueBusy) => "busy",
            Err(_) => "closed",
        };
        let in_use = |r: &Record| now.as_ref().is_ok_and(|now| to_send(now, r).is_empty());
        Ok(GameSettings {
            league,
            account: if now.is_ok() { self.league_account() } else { None },
            records: records
                .records
                .iter()
                .map(|r| SettingsRecord { id: r.id.clone(), name: r.name.clone(), account: r.account.clone(), at: r.at, automatic: r.automatic, in_use: in_use(r) })
                .collect(),
        })
    }

    /// Saves the signed-in account's settings under a new name. A name in
    /// use is refused: a record is never written over.
    pub fn save_game_settings(&self, name: &str) -> Result<()> {
        let _guard = self.one_at_a_time();
        let name = settings_name(name)?;
        let mut records = self.records()?;
        if records.taken(&name, None) {
            return Err(Error::SettingsNameTaken(name));
        }
        let now = self.present_settings()?;
        records.add(name, self.league_account(), self.now(), false, &now);
        self.save_records(&records)?;
        self.log(&format!("settings: saved a record of {} settings", count(&now.game) + count(&now.input)));
        Ok(())
    }

    /// Gives the signed-in account the settings of a record. What it had
    /// is kept as a record first, unless one says the same already, and
    /// nothing is changed if that cannot be done.
    pub fn apply_game_settings(&self, id: &str) -> Result<Applied> {
        let _guard = self.one_at_a_time();
        let mut records = self.records()?;
        let record = records.records[records.find(id)?].clone();
        let now = self.present_settings()?;
        let account = self.league_account();
        let send = to_send(&now, &record);
        let mut done = Applied { name: record.name.clone(), account: account.clone(), changed: 0, not_taken: Some(0), saved: true, backup: None };
        if send.is_empty() {
            return Ok(done);
        }
        done.changed = send.iter().map(|(_, values)| count(values)).sum();

        if !records.records.iter().any(|r| holds(r, &now)) {
            let base = format!("{} (otomatik yedek)", account.as_deref().unwrap_or("Önceki ayar"));
            let name = std::iter::once(base.clone()).chain((2..).map(|n| format!("{base} {n}"))).find(|n| !records.taken(n, None)).unwrap_or(base);
            records.add(name.clone(), account, self.now(), true, &now);
            self.save_records(&records)?;
            done.backup = Some(name);
        }

        for (i, (part, values)) in send.iter().enumerate() {
            if self.api.change_league_settings(*part, values) {
                continue;
            }
            // Half a record is worse than none: put back what was changed,
            // the refused part included, which may have been taken in part.
            for (part, values) in &send[..=i] {
                let before = if *part == SettingsPart::Game { &now.game } else { &now.input };
                if let Some(old) = as_it_was(before, values) {
                    self.api.change_league_settings(*part, &old);
                }
            }
            self.api.save_league_settings();
            self.log(&format!("settings: the League client refused a record ({part:?}); the old values were put back"));
            return Err(Error::SettingsRefused);
        }
        done.saved = self.api.save_league_settings();
        // Its own word on what it has now, rather than that it said yes.
        done.not_taken = self
            .api
            .league_settings()
            .map(|after| to_send(&LeagueSettings { game: portable(after.game), input: portable(after.input) }, &record).iter().map(|(_, values)| count(values)).sum());
        self.log(&format!(
            "settings: put a record in place: {} settings differed, {} not taken, {}",
            done.changed,
            done.not_taken.map_or("unknown how many".to_string(), |n| n.to_string()),
            if done.saved { "saved by the client" } else { "the client did not confirm saving" }
        ));
        Ok(done)
    }

    pub fn rename_game_settings(&self, id: &str, name: &str) -> Result<()> {
        let _guard = self.one_at_a_time();
        let name = settings_name(name)?;
        let mut records = self.records()?;
        if records.taken(&name, Some(id)) {
            return Err(Error::SettingsNameTaken(name));
        }
        let at = records.find(id)?;
        let record = &mut records.records[at];
        record.name = name;
        // One the user gave a name to is the user's.
        record.automatic = false;
        self.save_records(&records)
    }

    /// Forgets a record. The settings of the account are not touched.
    pub fn remove_game_settings(&self, id: &str) -> Result<()> {
        let _guard = self.one_at_a_time();
        let mut records = self.records()?;
        let at = records.find(id)?;
        records.records.remove(at);
        self.save_records(&records)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn what_belongs_to_the_computer_is_left_out() {
        let all = json!({
            "General": {"Width": 2560, "Height": 1440, "WindowMode": 2, "CfgVersion": "16.24", "GameMouseSpeed": 9},
            "Performance": {"ShadowQuality": 4},
            "Voice": {"InputDevice": "Mikrofon"},
            "HUD": {"MinimapScale": 1.0}
        });
        assert_eq!(portable(all), json!({"General": {"GameMouseSpeed": 9}, "HUD": {"MinimapScale": 1.0}}));
        assert_eq!(portable(json!("not settings")), json!({}));
    }

    #[test]
    fn only_what_differs_is_sent() {
        let have = json!({"HUD": {"Scale": 0.3300000131, "Flip": false}, "Extra": {"x": 1}});
        assert_eq!(missing(&have, &json!({"HUD": {"Scale": 0.33, "Flip": false}})), None, "rounding is not a change");
        let want = json!({"HUD": {"Scale": 0.5, "Flip": false}, "Quick": {"q": true}});
        assert_eq!(missing(&have, &want), Some(json!({"HUD": {"Scale": 0.5}, "Quick": {"q": true}})));
        assert_eq!(as_it_was(&have, &missing(&have, &want).unwrap()), Some(json!({"HUD": {"Scale": 0.3300000131}})));
        assert_eq!(missing(&have, &json!({"Empty": {}})), None);
    }
}
