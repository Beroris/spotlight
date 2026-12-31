fn main() {
    println!("cargo:rerun-if-changed=ui/app.slint");
    println!("cargo:rerun-if-changed=assets/spotlight.ico");
    println!("cargo:rerun-if-changed=assets/fonts/GeistVariable.ttf");
    build_in_lastfm_key();
    // The Slint compiler recurses deeply on nested layouts; Windows' default
    // 1 MB main-thread stack is not enough, so compile on a bigger thread.
    std::thread::Builder::new()
        .stack_size(64 * 1024 * 1024)
        .spawn(|| slint_build::compile("ui/app.slint").expect("slint ui build"))
        .expect("spawn slint compiler thread")
        .join()
        .expect("slint compiler thread panicked");

    // This runs on the computer that builds, which could be building for another system.
    #[cfg(target_os = "windows")]
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        embed_windows_icon().expect("embed windows icon");
        // The DLLs Spotlight is linked to come from Windows' own folder. `main` sees to the rest.
        if std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc") {
            println!("cargo:rustc-link-arg-bins=/DEPENDENTLOADFLAG:0x800");
            // These bring in others by name, without saying where from. Loaded when they're first
            // used and not before `main`, they do so after `main` has said it.
            for dll in ["advapi32.dll", "opengl32.dll", "powrprof.dll", "secur32.dll"] {
                println!("cargo:rustc-link-arg-bins=/DELAYLOAD:{dll}");
            }
            println!("cargo:rustc-link-arg-bins=delayimp.lib");
        }
    }
}

/// Last.fm's API key and secret, from `SPOTLIGHT_LASTFM_KEY` and `SPOTLIGHT_LASTFM_SECRET`, or
/// else from `lastfm.local` beside this file: the key on the first line, the secret on the
/// second. Neither is ever committed. Without them the app offers ListenBrainz only.
fn build_in_lastfm_key() {
    println!("cargo:rerun-if-changed=lastfm.local");
    println!("cargo:rerun-if-env-changed=SPOTLIGHT_LASTFM_KEY");
    println!("cargo:rerun-if-env-changed=SPOTLIGHT_LASTFM_SECRET");
    if std::env::var("SPOTLIGHT_LASTFM_KEY").is_ok() && std::env::var("SPOTLIGHT_LASTFM_SECRET").is_ok() {
        return; // Seen by option_env! as they are.
    }
    let Ok(text) = std::fs::read_to_string("lastfm.local") else { return };
    let mut lines = text.lines().map(str::trim).filter(|line| !line.is_empty());
    if let (Some(key), Some(secret)) = (lines.next(), lines.next()) {
        println!("cargo:rustc-env=SPOTLIGHT_LASTFM_KEY={key}");
        println!("cargo:rustc-env=SPOTLIGHT_LASTFM_SECRET={secret}");
    }
}

#[cfg(target_os = "windows")]
fn embed_windows_icon() -> Result<(), Box<dyn std::error::Error>> {
    // The .ico is used as drawn: its small sizes are a separate, bolder drawing that a shrunk
    // copy of the large logo would not match.
    let mut res = winres::WindowsResource::new();
    res.set_icon("assets/spotlight.ico");
    // Task Manager shows this as the app's name.
    res.set("FileDescription", "Spotlight");
    res.set("ProductName", "Spotlight");
    res.compile()?;
    Ok(())
}

