//! The Spotlight hub: one always-on computer at home that keeps the listening log of every
//! Spotlight, so "Your year" counts the phone, the laptop and the PC together.
//!
//! Each Spotlight sends its own log every so often and gets back the logs of all of them,
//! joined, with each device's own plays beside them. A play is known by when it began and which song it was, so sending the same log
//! twice changes nothing, and nothing is ever taken out. A copy of everything is set aside
//! each day, and with `--mirror` every log is also sent on to a second hub.

mod log;
mod web;

use std::collections::HashMap;
use std::fs;
use std::net::{TcpListener, UdpSocket};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use log::Log;

const PORT: u16 = 4127;
/// The largest log taken, packed. A year of heavy listening is under a megabyte.
const LARGEST: usize = 32 << 20;
/// Daily copies are kept this long. The first of each month's is kept for good.
const DAYS_KEPT: i64 = 30;

struct Hub {
    data: PathBuf,
    key: String,
    /// Held while logs are read and written.
    files: Mutex<()>,
    /// Something changed that the second hub doesn't have yet.
    unsent: AtomicBool,
}

fn main() {
    let mut data = default_data();
    let mut port = PORT;
    let mut mirror = None;
    let mut link_only = false;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--data" => data = args.next().map(PathBuf::from).unwrap_or(data),
            "--port" => port = args.next().and_then(|port| port.parse().ok()).unwrap_or(port),
            "--mirror" => mirror = args.next().as_deref().and_then(split_link),
            "--link" => link_only = true,
            _ => {
                println!("spotlight-hub [--data FOLDER] [--port {PORT}] [--mirror LINK] [--link]");
                return;
            }
        }
    }
    if let Err(error) = fs::create_dir_all(data.join("logs")) {
        eprintln!("Can't use {}: {error}", data.display());
        std::process::exit(1);
    }
    let key = match key(&data) {
        Ok(key) => key,
        Err(error) => {
            eprintln!("Can't keep a key in {}: {error}", data.display());
            std::process::exit(1);
        }
    };
    let link = format!("http://{}:{port}/#{key}", own_address());
    if link_only {
        println!("{link}");
        return;
    }
    let listener = match TcpListener::bind(("0.0.0.0", port)) {
        Ok(listener) => listener,
        Err(error) => {
            eprintln!("Can't listen on port {port}: {error}");
            std::process::exit(1);
        }
    };
    println!("Spotlight hub, keeping logs in {}", data.display());
    println!("Paste this link into each Spotlight (Settings, Account, Home hub):");
    println!("  {link}");
    let hub = Arc::new(Hub { data, key, files: Mutex::new(()), unsent: AtomicBool::new(true) });
    if let Some((address, mirror_key)) = mirror {
        println!("A second copy goes to {address}");
        let hub = Arc::clone(&hub);
        std::thread::spawn(move || loop {
            if hub.unsent.swap(false, Ordering::Relaxed) {
                if let Err(error) = send_on(&hub, &address, &mirror_key) {
                    println!("The second copy didn't go to {address}: {error}");
                    hub.unsent.store(true, Ordering::Relaxed);
                }
            }
            std::thread::sleep(Duration::from_secs(300));
        });
    }
    let hangs = || {
        eprintln!("Stopping, as a request has hung for minutes. Does the disk answer?");
        std::process::exit(1);
    };
    let error = web::serve(move || listener.accept(), web::Limits::default(), move |request| answer(&hub, request), hangs);
    // Both are failures, so systemd starts it again.
    eprintln!("Stopping, as no connection can be taken: {error}");
    std::process::exit(1);
}

fn default_data() -> PathBuf {
    let home = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE")).map(PathBuf::from).unwrap_or_default();
    match std::env::var_os("XDG_DATA_HOME") {
        Some(data) => PathBuf::from(data).join("spotlight-hub"),
        None => home.join(".local").join("share").join("spotlight-hub"),
    }
}

/// The key every Spotlight must show, made the first time and kept beside the logs.
fn key(data: &Path) -> std::io::Result<String> {
    let path = data.join("key");
    if let Ok(key) = fs::read_to_string(&path) {
        if key.trim().len() >= 32 {
            return Ok(key.trim().to_string());
        }
    }
    let mut bytes = [0u8; 24];
    getrandom::getrandom(&mut bytes).map_err(|error| std::io::Error::other(error.to_string()))?;
    let key: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
    fs::write(&path, &key)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&path, fs::Permissions::from_mode(0o600));
    }
    Ok(key)
}

/// This computer's address on the home network. Nothing is sent to find it.
fn own_address() -> String {
    UdpSocket::bind("0.0.0.0:0")
        .and_then(|socket| {
            socket.connect("192.0.2.1:9")?;
            socket.local_addr()
        })
        .map(|address| address.ip().to_string())
        .unwrap_or_else(|_| "127.0.0.1".into())
}

/// "http://host:port/#key" as the address and the key.
fn split_link(link: &str) -> Option<(String, String)> {
    let (address, key) = link.trim().split_once('#')?;
    let address = address.trim_end_matches('/');
    (address.starts_with("http") && !key.is_empty()).then(|| (address.to_string(), key.to_string()))
}

/// A name that is safe as a folder or file name.
fn safe(name: &str) -> Option<&str> {
    let fine = !name.is_empty()
        && name.len() <= 80
        && !name.starts_with('.')
        && name.chars().all(|letter| letter.is_ascii_alphanumeric() || matches!(letter, '-' | '_' | '.'));
    fine.then_some(name)
}

fn same(a: &str, b: &str) -> bool {
    a.len() == b.len() && a.bytes().zip(b.bytes()).fold(0, |all, (a, b)| all | (a ^ b)) == 0
}

/// An answer in words.
pub fn said(status: u16, words: &str) -> (u16, Vec<u8>) {
    (status, serde_json::json!({ "status": if status == 200 { "ok" } else { "error" }, "message": words }).to_string().into_bytes())
}

fn answer(hub: &Hub, request: &mut web::Request) -> (u16, Vec<u8>) {
    let shown = request.header("Authorization").and_then(|value| value.strip_prefix("Bearer ")).unwrap_or_default();
    if !same(shown, &hub.key) {
        return said(401, "That isn't this hub's key.");
    }
    let (method, path) = (request.method.clone(), request.path.clone());
    let parts: Vec<&str> = path.trim_matches('/').split('/').collect();
    match (method.as_str(), parts.as_slice()) {
        ("GET", ["hello"]) => (200, serde_json::json!({ "status": "ok", "hub": "spotlight", "version": 1 }).to_string().into_bytes()),
        ("POST", ["listening", account, device]) => {
            let (Some(account), Some(device)) = (safe(account), safe(device)) else {
                return said(400, "The account or device name has letters a file name can't.");
            };
            let body = match request.body(LARGEST) {
                Ok(body) => body,
                Err((status, words)) => return said(status, words),
            };
            let Some(sent) = Log::unpack(&body) else {
                return said(400, "That isn't a listening log.");
            };
            match take(hub, account, device, sent) {
                Ok(all) => (200, all),
                Err(error) => said(500, &format!("The log couldn't be kept: {error}")),
            }
        }
        _ => said(404, "Nothing here."),
    }
}

/// Joins what a device sent into its log here, and gives back every device's, joined.
fn take(hub: &Hub, account: &str, device: &str, sent: Log) -> std::io::Result<Vec<u8>> {
    let _files = hub.files.lock().unwrap_or_else(PoisonError::into_inner);
    let folder = hub.data.join("logs").join(account);
    fs::create_dir_all(&folder)?;
    let path = folder.join(format!("{device}.json.gz"));
    let mut kept = match fs::read(&path) {
        Ok(bytes) => Log::unpack(&bytes).ok_or_else(|| std::io::Error::other(format!("{} can't be read; it was left alone", path.display())))?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Log::default(),
        // Taken as empty it would be written over with only what this device still has.
        Err(error) => return Err(error),
    };
    if kept.take_in(&sent) {
        set_aside(&hub.data);
        let partial = folder.join(format!("{device}.json.gz.partial"));
        {
            use std::io::Write;
            let mut file = fs::File::create(&partial)?;
            file.write_all(&kept.pack()?)?;
            // On the disk before it takes the old one's place, in case the power goes.
            file.sync_all()?;
        }
        fs::rename(&partial, &path)?;
        hub.unsent.store(true, Ordering::Relaxed);
        println!("{account}/{device}: {} plays", kept.plays());
    }
    let mut devices = vec![kept.as_device(device)];
    let mut all = kept;
    for other in fs::read_dir(&folder)?.flatten().map(|entry| entry.path()) {
        let Some(name) = other.file_name().and_then(|name| name.to_str()).and_then(|name| name.strip_suffix(".json.gz")) else { continue };
        if other != path {
            if let Some(log) = fs::read(&other).ok().and_then(|bytes| Log::unpack(&bytes)) {
                devices.push(log.as_device(name));
                all.take_in(&log);
            }
        }
    }
    devices.sort_by(|a, b| a.name.cmp(&b.name));
    all.set_devices(devices);
    all.pack()
}

fn today() -> (i64, String) {
    let days = SystemTime::now().duration_since(UNIX_EPOCH).map(|since| since.as_secs() as i64 / 86_400).unwrap_or(0);
    (days, day_name(days))
}

/// Days since 1970 as "2026-12-05".
fn day_name(days: i64) -> String {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!("{year:04}-{month:02}-{day:02}")
}

fn copy_folder(from: &Path, to: &Path) -> std::io::Result<()> {
    fs::create_dir_all(to)?;
    for entry in fs::read_dir(from)?.flatten() {
        let (from, to) = (entry.path(), to.join(entry.file_name()));
        if from.is_dir() {
            copy_folder(&from, &to)?;
        } else if from.to_string_lossy().ends_with(".json.gz") {
            fs::copy(&from, &to)?;
        }
    }
    Ok(())
}

/// Before the first change of a day, the logs as they were are copied to `backups/<day>`.
/// Old days are cleared out, but for each month's first.
fn set_aside(data: &Path) {
    let (days, name) = today();
    let backups = data.join("backups");
    let todays = backups.join(&name);
    if todays.exists() {
        return;
    }
    if let Err(error) = copy_folder(&data.join("logs"), &todays) {
        println!("Today's copy couldn't be made: {error}");
        return;
    }
    let oldest_kept = day_name(days - DAYS_KEPT);
    let mut seen_months: HashMap<String, String> = HashMap::new();
    let mut names: Vec<String> = fs::read_dir(&backups).into_iter().flatten().flatten().filter_map(|entry| entry.file_name().into_string().ok()).collect();
    names.sort();
    for name in names.iter().filter(|name| name.len() == 10) {
        let first_of_month = seen_months.entry(name[..7].to_string()).or_insert_with(|| name.clone()) == name;
        if name.as_str() < oldest_kept.as_str() && !first_of_month {
            let _ = fs::remove_dir_all(backups.join(name));
        }
    }
}

/// Sends every log on to a second hub, which joins them into its own.
fn send_on(hub: &Hub, address: &str, key: &str) -> Result<(), String> {
    let logs = hub.data.join("logs");
    let mut sent = 0;
    for account in fs::read_dir(&logs).map_err(|error| error.to_string())?.flatten() {
        for file in fs::read_dir(account.path()).into_iter().flatten().flatten() {
            let name = file.file_name().to_string_lossy().to_string();
            let Some(device) = name.strip_suffix(".json.gz") else { continue };
            let bytes = {
                let _files = hub.files.lock().unwrap_or_else(PoisonError::into_inner);
                fs::read(file.path()).map_err(|error| error.to_string())?
            };
            ureq::post(&format!("{address}/listening/{}/{device}", account.file_name().to_string_lossy()))
                .set("Authorization", &format!("Bearer {key}"))
                .timeout(Duration::from_secs(30))
                .send_bytes(&bytes)
                .map_err(|error| error.to_string())?;
            sent += 1;
        }
    }
    println!("The second copy at {address} has all {sent} logs.");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn days_are_named_by_date() {
        assert_eq!(day_name(0), "1970-01-01");
        assert_eq!(day_name(20_792), "2026-12-05");
        assert_eq!(day_name(19_782), "2024-02-29");
    }

    #[test]
    fn links_split_and_names_are_checked() {
        assert_eq!(split_link("http://192.168.1.20:4127/#abc\n"), Some(("http://192.168.1.20:4127".into(), "abc".into())));
        assert_eq!(split_link("192.168.1.20"), None);
        assert_eq!(safe("beroris_1.x"), Some("beroris_1.x"));
        assert_eq!(safe("../etc"), None);
        assert_eq!(safe(".hidden"), None);
        assert_eq!(safe(""), None);
    }

    /// As the apps send it, over the network, with a phone gone quiet in the middle of its own.
    #[test]
    fn logs_are_taken_while_another_device_has_gone_quiet() {
        use std::io::{Read, Write};
        let data = std::env::temp_dir().join(format!("spotlight-hub-web-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&data);
        fs::create_dir_all(data.join("logs")).unwrap();
        let hub = Hub { data: data.clone(), key: "k".into(), files: Mutex::new(()), unsent: AtomicBool::new(false) };
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        std::thread::spawn(move || web::serve(move || listener.accept(), web::Limits::default(), move |request| answer(&hub, request), || ()));

        let phone = Log::of(&[("spotify:track:b", 900, 120)]).pack().unwrap();
        let mut gone = std::net::TcpStream::connect(address).unwrap();
        write!(gone, "POST /listening/me/phone HTTP/1.1\r\nAuthorization: Bearer k\r\nContent-Length: {}\r\n\r\n", phone.len()).unwrap();
        gone.write_all(&phone[..10]).unwrap();

        let post = |path: &str, key: &str, body: &[u8]| {
            let sent = ureq::post(&format!("http://{address}{path}")).set("Authorization", &format!("Bearer {key}")).timeout(Duration::from_secs(20)).send_bytes(body);
            match sent {
                Ok(answer) => {
                    let mut all = Vec::new();
                    answer.into_reader().read_to_end(&mut all).unwrap();
                    (200, all)
                }
                Err(ureq::Error::Status(status, _)) => (status, Vec::new()),
                Err(error) => panic!("no answer: {error}"),
            }
        };
        let pc = Log::of(&[("spotify:track:a", 100, 60), ("spotify:track:b", 300, 200)]).pack().unwrap();
        for _ in 0..2 {
            let (status, all) = post("/listening/me/pc", "k", &pc);
            assert_eq!((status, Log::unpack(&all).unwrap().began()), (200, vec![100, 300]));
        }
        assert_eq!(post("/listening/me/pc", "wrong", &pc).0, 401);
        assert_eq!(post("/listening/.hidden/pc", "k", &pc).0, 400);
        assert_eq!(post("/elsewhere", "k", &pc).0, 404);
        assert_eq!(post("/listening/me/pc", "k", b"not a log").0, 400);
        let hello = ureq::get(&format!("http://{address}/hello")).set("Authorization", "Bearer k").call().unwrap().into_string().unwrap();
        assert!(hello.contains("spotlight"));
        // The same computer sending twice at once, as after a sleep.
        let both = [400, 500].map(|began| Log::of(&[("spotify:track:a", began, 30)]).pack().unwrap());
        std::thread::scope(|at_once| both.iter().for_each(|log| drop(at_once.spawn(|| assert_eq!(post("/listening/me/pc", "k", log).0, 200)))));
        assert_eq!(Log::unpack(&post("/listening/me/pc", "k", &pc).1).unwrap().began(), vec![100, 300, 400, 500]);
        // Half a log is none, and the whole one is taken when it does come.
        assert!(!data.join("logs/me/phone.json.gz").exists());
        assert_eq!(Log::unpack(&post("/listening/me/phone", "k", &phone).1).unwrap().began(), vec![100, 300, 400, 500, 900]);
        let _ = fs::remove_dir_all(&data);
    }

    #[test]
    fn every_device_comes_back_joined_and_a_resend_changes_nothing() {
        let data = std::env::temp_dir().join(format!("spotlight-hub-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&data);
        fs::create_dir_all(data.join("logs")).unwrap();
        let hub = Hub { data: data.clone(), key: "k".into(), files: Mutex::new(()), unsent: AtomicBool::new(false) };
        let pc = Log::of(&[("spotify:track:a", 100, 60), ("spotify:track:b", 300, 200)]);
        let phone = Log::of(&[("spotify:track:b", 900, 120), ("spotify:track:c", 50, 40)]);
        take(&hub, "me", "pc", pc.clone()).unwrap();
        let all = Log::unpack(&take(&hub, "me", "phone", phone).unwrap()).unwrap();
        assert_eq!(all.plays(), 4);
        assert_eq!(all.began(), vec![50, 100, 300, 900]);
        assert_eq!(all.songs(), 3);
        // And which device played what.
        assert_eq!(all.devices(), vec![("pc".to_string(), 2), ("phone".to_string(), 2)]);
        // The same log again, and a longer listen of one play.
        hub.unsent.store(false, Ordering::Relaxed);
        take(&hub, "me", "pc", pc).unwrap();
        assert!(!hub.unsent.load(Ordering::Relaxed));
        let all = Log::unpack(&take(&hub, "me", "pc", Log::of(&[("spotify:track:a", 100, 95)])).unwrap()).unwrap();
        assert_eq!(all.plays(), 4);
        assert_eq!(all.listened(), 95 + 200 + 120 + 40);
        // Another account sees none of it.
        let other = Log::unpack(&take(&hub, "you", "pc", Log::default()).unwrap()).unwrap();
        assert_eq!(other.plays(), 0);
        assert!(data.join("backups").join(today().1).exists());
        let _ = fs::remove_dir_all(&data);
    }
}
