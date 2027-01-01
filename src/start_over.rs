//! "Reset app data": takes away everything Spotlight keeps on this computer.
//!
//! The copy that's running can't do it all: it has files open, and its other threads could write
//! one again just after it went. So it leaves a note, quits and opens again, and the new copy
//! empties the folder before it has read or written anything there.

use std::{
    fs, io,
    path::Path,
    sync::{Mutex, MutexGuard},
    time::Duration,
};

/// The note, in the settings folder.
const NOTE: &str = "start-over";
/// What the note says once it no longer counts, in case it can't be removed.
const DONE: &[u8] = b"done";
/// There while a note that no longer counts can't be changed, so that the next start knows too.
const CALLED_OFF: &str = "start-over-called-off";
/// Held by this copy while it runs: see `single_instance_name`.
const RUNNING: &str = "running.lock";
/// Until when Spotify asked not to be asked for anything. A reset doesn't end that wait, and asking
/// sooner only makes it longer.
const WAIT: &str = "asked-to-wait.json";

/// Whether the note there is was left by this run, for the next one to act on.
static ASKED: Mutex<bool> = Mutex::new(false);

fn asked() -> MutexGuard<'static, bool> {
    ASKED.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Has the next Spotlight that opens start with nothing.
pub fn ask() -> anyhow::Result<()> {
    let note = crate::config::config_dir()?.join(NOTE);
    let mut asked = asked();
    retrying(|| fs::write(&note, b""))?;
    retrying(|| gone(&note.with_file_name(CALLED_OFF)))?;
    *asked = true;
    Ok(())
}

/// Empties the settings folder if a reset was asked for, and says what went wrong with it. Call
/// it once no other copy runs, and before anything in the folder is read.
pub fn if_asked() -> Option<String> {
    crate::config::config_dir().ok().and_then(|folder| empty(&folder))
}

fn empty(folder: &Path) -> Option<String> {
    const UNFINISHED: &str = "Reset failed to finish. Try it again in Settings.";
    let note = folder.join(NOTE);
    if folder.join(CALLED_OFF).exists() {
        call_off(&note);
        return None;
    }
    let started = retrying(|| match fs::read(&note) {
        Ok(says) if says == DONE => Ok(false),
        // It stays until the end, so that a reset cut short by a power cut is finished the next
        // time. One that can't be changed could never be taken back, and every start would be a
        // reset.
        Ok(_) => fs::write(&note, b"started").map(|()| true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    });
    let entries = match started {
        Ok(false) => return None,
        Ok(true) => retrying(|| fs::read_dir(folder)?.collect::<io::Result<Vec<_>>>()),
        Err(error) => Err(error),
    };
    let Ok(mut entries) = entries else {
        call_off(&note);
        return Some(UNFINISHED.to_string());
    };
    // The files first: they are what's private, and a folder of saved songs can take a while.
    entries.sort_by_key(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()));
    let mut left = Vec::new();
    for entry in entries {
        let name = entry.file_name().to_string_lossy().into_owned();
        if ![NOTE, RUNNING, WAIT].contains(&name.as_str()) && retrying(|| remove(&entry.path())).is_err() {
            left.push(name);
        }
    }
    // Also with something left, as from here on the folder fills with what's new.
    call_off(&note);
    (!left.is_empty()).then(|| format!("Reset failed to remove {}", left.join(", ")))
}

/// Takes the note back: from now on the folder holds what's new, which the next start mustn't
/// erase. While something else has the note open, it goes on trying behind the app, and leaves
/// word beside it in case the app quits first.
fn call_off(note: &Path) {
    if retrying(|| take_back(note)).is_ok() {
        return;
    }
    let _ = retrying(|| fs::write(note.with_file_name(CALLED_OFF), b""));
    let note = note.to_path_buf();
    std::thread::spawn(move || loop {
        std::thread::sleep(Duration::from_secs(1));
        // Another reset was asked for meanwhile, and the note is that one's.
        let asked = asked();
        if *asked || take_back(&note).is_ok() {
            return;
        }
    });
}

/// A note that only says it's done is as good as none.
fn take_back(note: &Path) -> io::Result<()> {
    gone(note).or_else(|_| fs::write(note, DONE))?;
    gone(&note.with_file_name(CALLED_OFF))
}

fn gone(file: &Path) -> io::Result<()> {
    match fs::remove_file(file) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

/// Of a link only the link goes, not what it leads to. Windows removes one to a folder as it does
/// a folder.
fn remove(path: &Path) -> io::Result<()> {
    if fs::symlink_metadata(path)?.is_dir() {
        fs::remove_dir_all(path)
    } else {
        fs::remove_file(path).or_else(|error| fs::remove_dir(path).map_err(|_| error))
    }
}

/// Tries for a moment, as a virus scanner or a backup can have a file open just then.
fn retrying<T>(mut attempt: impl FnMut() -> io::Result<T>) -> io::Result<T> {
    let mut tries = 0;
    loop {
        let result = attempt();
        tries += 1;
        if result.is_ok() || tries == 10 {
            return result;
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

        assert!(empty(&folder).is_none());
        assert!(names.iter().all(|name| folder.join(name).exists()), "nobody asked");

        write(NOTE);
        assert!(empty(&folder).is_none());
        let mut left: Vec<_> = fs::read_dir(&folder).unwrap().flatten().map(|entry| entry.file_name()).collect();
        left.sort();
        assert_eq!(left, [WAIT, RUNNING]);

        write("config.json");
        assert!(empty(&folder).is_none());
        assert!(folder.join("config.json").exists(), "a reset happens once");
        fs::write(folder.join(NOTE), DONE).unwrap();
        assert!(empty(&folder).is_none());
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
        assert!(empty(&settings).is_none());
        assert!(fs::symlink_metadata(&link).is_err());
        assert!(kept.join("song").exists());
        fs::remove_dir_all(&folder).unwrap();
    }

    /// Only a folder stands in for a note that something else has open.
    #[test]
    fn a_reset_that_cannot_start_says_so_and_is_called_off() {
        let folder = std::env::temp_dir().join(format!("spotlight-start-over-held-{}", std::process::id()));
        let _ = fs::remove_dir_all(&folder);
        let note = folder.join(NOTE);
        fs::create_dir_all(&note).unwrap();
        fs::write(folder.join("config.json"), b"mine").unwrap();
        assert!(empty(&folder).unwrap().contains("failed to finish"));
        assert!(folder.join("config.json").exists());
        assert!(folder.join(CALLED_OFF).exists(), "the next start must know too");
        // Let go of, and it's taken back while the app runs.
        fs::remove_dir(&note).unwrap();
        fs::write(&note, b"").unwrap();
        std::thread::sleep(Duration::from_millis(1_500));
        assert!(!note.exists() && !folder.join(CALLED_OFF).exists());
        assert!(empty(&folder).is_none());
        assert!(folder.join("config.json").exists());
        // Let go of only after the app quit: the next start takes it back and erases nothing.
        fs::write(&note, b"started").unwrap();
        fs::write(folder.join(CALLED_OFF), b"").unwrap();
        assert!(empty(&folder).is_none());
        assert!(folder.join("config.json").exists());
        assert!(!note.exists() && !folder.join(CALLED_OFF).exists());
        fs::remove_dir_all(&folder).unwrap();
    }
}
