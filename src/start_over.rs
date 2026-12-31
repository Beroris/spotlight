//! "Reset app data": takes away everything Spotlight keeps on this computer.
//!
//! The copy that's running can't do it all: it has files open, and its other threads could write
//! one again just after it went. So it leaves a note, quits and opens again, and the new copy
//! empties the folder before it has read or written anything there.

use std::{fs, io, path::Path, time::Duration};

/// The note, in the settings folder.
const NOTE: &str = "start-over";
/// What the note says once it no longer counts, in case it can't be removed.
const DONE: &[u8] = b"done";
/// Held by this copy while it runs: see `single_instance_name`.
const RUNNING: &str = "running.lock";
/// Until when Spotify asked not to be asked for anything. A reset doesn't end that wait, and asking
/// sooner only makes it longer.
const WAIT: &str = "asked-to-wait.json";

/// Has the next Spotlight that opens start with nothing.
pub fn ask() -> anyhow::Result<()> {
    Ok(fs::write(crate::config::config_dir()?.join(NOTE), b"")?)
}

/// Empties the settings folder if a reset was asked for, and names what couldn't be removed. Call
/// it once no other copy runs, and before anything in the folder is read.
pub fn if_asked() -> Vec<String> {
    crate::config::config_dir().map(|folder| empty(&folder)).unwrap_or_default()
}

fn empty(folder: &Path) -> Vec<String> {
    let note = folder.join(NOTE);
    // It stays until the end, so that a reset cut short by a power cut is finished the next time.
    // One that can't be changed could never be taken back, and every start would be a reset.
    if !fs::read(&note).is_ok_and(|says| says != DONE) || fs::write(&note, b"started").is_err() {
        return Vec::new();
    }
    let mut entries: Vec<_> = fs::read_dir(folder).into_iter().flatten().flatten().collect();
    // The files first: they are what's private, and a folder of saved songs can take a while.
    entries.sort_by_key(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()));
    let mut left = Vec::new();
    for entry in entries {
        let name = entry.file_name().to_string_lossy().into_owned();
        if ![NOTE, RUNNING, WAIT].contains(&name.as_str()) && remove(&entry.path()).is_err() {
            left.push(name);
        }
    }
    // Also with something left, as from here on the folder fills with what's new.
    let _ = fs::write(&note, DONE);
    let _ = fs::remove_file(&note);
    left
}

/// Tries for a moment, as a virus scanner or a backup can have a file open just then.
fn remove(path: &Path) -> io::Result<()> {
    let mut tries = 0;
    loop {
        // Of a link only the link goes, not what it leads to. Windows removes one to a folder as it
        // does a folder.
        let removed = if fs::symlink_metadata(path)?.is_dir() {
            fs::remove_dir_all(path)
        } else {
            fs::remove_file(path).or_else(|error| fs::remove_dir(path).map_err(|_| error))
        };
        tries += 1;
        if removed.is_ok() || tries == 10 {
            return removed;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_reset_leaves_nothing_behind_and_happens_once() {
        let folder = std::env::temp_dir().join(format!("spotlight-start-over-{}", std::process::id()));
        let _ = fs::remove_dir_all(&folder);
        fs::create_dir_all(folder.join("saved-songs").join("ab")).unwrap();
        let write = |name: &str| fs::write(folder.join(name), b"private").unwrap();
        let names = ["config.json", "config.json.broken", "listening-me.json.gz", "listening-me.json.gz.bak", "history-me.json", "saved-songs/ab/song", "spotlight.log", "crash.log"];
        names.iter().for_each(|name| write(name));
        write(RUNNING);
        write(WAIT);

        assert!(empty(&folder).is_empty());
        assert!(names.iter().all(|name| folder.join(name).exists()), "nobody asked");

        write(NOTE);
        assert!(empty(&folder).is_empty());
        let mut left: Vec<_> = fs::read_dir(&folder).unwrap().flatten().map(|entry| entry.file_name()).collect();
        left.sort();
        assert_eq!(left, [WAIT, RUNNING]);

        write("config.json");
        assert!(empty(&folder).is_empty());
        assert!(folder.join("config.json").exists(), "a reset happens once");
        fs::write(folder.join(NOTE), DONE).unwrap();
        assert!(empty(&folder).is_empty());
        assert!(folder.join("config.json").exists(), "nor if its note couldn't be removed");
        fs::remove_dir_all(&folder).unwrap();
    }

    #[test]
    fn what_a_link_leads_to_stays() {
        let folder = std::env::temp_dir().join(format!("spotlight-start-over-link-{}", std::process::id()));
        let _ = fs::remove_dir_all(&folder);
        let (kept, settings) = (folder.join("elsewhere"), folder.join("settings"));
        fs::create_dir_all(&kept).unwrap();
        fs::create_dir_all(&settings).unwrap();
        fs::write(kept.join("song"), b"mine").unwrap();
        let link = settings.join("saved-songs");
        #[cfg(windows)]
        assert!(std::process::Command::new("cmd").args(["/c", "mklink", "/J"]).arg(&link).arg(&kept).output().unwrap().status.success());
        #[cfg(unix)]
        std::os::unix::fs::symlink(&kept, &link).unwrap();
        fs::write(settings.join(NOTE), b"").unwrap();
        assert!(empty(&settings).is_empty());
        assert!(fs::symlink_metadata(&link).is_err());
        assert!(kept.join("song").exists());
        fs::remove_dir_all(&folder).unwrap();
    }
}
