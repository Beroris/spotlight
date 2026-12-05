//! A listening log as Spotlight writes it: each song once, and plays that point at them.
//! The hub doesn't look inside a song beyond its `uri`, so it keeps whatever a newer
//! Spotlight adds.

use std::collections::HashMap;
use std::io::{Read, Write};

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// A play: when it began (seconds since 1970), which of `songs`, and seconds listened.
type Play = (i64, u32, u32);

/// Unpacked, a log may be this large at most.
const LARGEST: u64 = 512 << 20;

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Log {
    #[serde(default)]
    version: u32,
    #[serde(default)]
    songs: Vec<Value>,
    #[serde(default)]
    plays: Vec<Play>,
    /// Only in the hub's answer: each device's own plays (when each began, seconds heard),
    /// so a Spotlight can say how much was heard where. Never kept in a device's file.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    devices: Vec<Device>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Device {
    pub name: String,
    pub plays: Vec<(i64, u32)>,
}

fn uri(song: &Value) -> Option<&str> {
    song.get("uri").and_then(Value::as_str).filter(|uri| !uri.is_empty())
}

impl Log {
    pub fn unpack(bytes: &[u8]) -> Option<Log> {
        let mut text = Vec::new();
        flate2::read::GzDecoder::new(bytes).take(LARGEST).read_to_end(&mut text).ok()?;
        serde_json::from_slice(&text).ok()
    }

    pub fn pack(&self) -> std::io::Result<Vec<u8>> {
        let mut packed = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        packed.write_all(&serde_json::to_vec(self)?)?;
        packed.finish()
    }

    pub fn plays(&self) -> usize {
        self.plays.len()
    }

    /// This log's plays, as one device's in the hub's answer.
    pub fn as_device(&self, name: &str) -> Device {
        Device { name: name.to_string(), plays: self.plays.iter().map(|play| (play.0, play.2)).collect() }
    }

    pub fn set_devices(&mut self, devices: Vec<Device>) {
        self.devices = devices;
    }

    /// Adds the plays of `other` that aren't here, and makes those that are as long as the
    /// longer of the two. True when that changed anything.
    pub fn take_in(&mut self, other: &Log) -> bool {
        let mut changed = false;
        let mut songs: HashMap<String, u32> =
            self.songs.iter().enumerate().filter_map(|(index, song)| Some((uri(song)?.to_string(), index as u32))).collect();
        let mut plays: HashMap<(i64, u32), usize> = self.plays.iter().enumerate().map(|(index, play)| ((play.0, play.1), index)).collect();
        for &(began_s, song, listened_s) in &other.plays {
            let Some(theirs) = other.songs.get(song as usize) else { continue };
            let Some(uri) = uri(theirs) else { continue };
            let song = match songs.get(uri) {
                Some(index) => *index,
                None => {
                    self.songs.push(theirs.clone());
                    songs.insert(uri.to_string(), self.songs.len() as u32 - 1);
                    self.songs.len() as u32 - 1
                }
            };
            match plays.get(&(began_s, song)) {
                Some(index) => {
                    if self.plays[*index].2 < listened_s {
                        self.plays[*index].2 = listened_s;
                        changed = true;
                    }
                }
                None => {
                    plays.insert((began_s, song), self.plays.len());
                    self.plays.push((began_s, song, listened_s));
                    changed = true;
                }
            }
        }
        if changed {
            self.version = self.version.max(other.version).max(1);
            self.plays.sort_by_key(|play| (play.0, play.1));
        }
        changed
    }
}

#[cfg(test)]
impl Log {
    /// A log of (song, began, listened).
    pub fn of(plays: &[(&str, i64, u32)]) -> Log {
        let mut log = Log::default();
        for (uri, began_s, listened_s) in plays {
            let one = Log { version: 1, songs: vec![serde_json::json!({ "uri": uri, "name": uri })], plays: vec![(*began_s, 0, *listened_s)], devices: Vec::new() };
            log.take_in(&one);
        }
        log
    }

    pub fn began(&self) -> Vec<i64> {
        self.plays.iter().map(|play| play.0).collect()
    }

    pub fn devices(&self) -> Vec<(String, usize)> {
        self.devices.iter().map(|device| (device.name.clone(), device.plays.len())).collect()
    }

    pub fn songs(&self) -> usize {
        self.songs.len()
    }

    pub fn listened(&self) -> u64 {
        self.plays.iter().map(|play| u64::from(play.2)).sum()
    }
}
