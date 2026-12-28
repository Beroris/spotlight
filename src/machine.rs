//! What kind of computer Spotlight runs on. To Spotify a laptop is a computer like any other, so
//! a list of devices could only show it as one with a screen on a desk.

use std::sync::OnceLock;

/// Whether this computer is a laptop. It is asked once, as that doesn't change.
pub fn is_laptop() -> bool {
    static IS_LAPTOP: OnceLock<bool> = OnceLock::new();
    *IS_LAPTOP.get_or_init(ask)
}

/// What Windows was told by the computer's maker.
#[cfg(target_os = "windows")]
fn ask() -> bool {
    use windows_sys::Win32::System::Power::{PlatformRoleMobile, PlatformRoleSlate, PowerDeterminePlatformRoleEx, POWER_PLATFORM_ROLE_V2};
    let role = unsafe { PowerDeterminePlatformRoleEx(POWER_PLATFORM_ROLE_V2) };
    role == PlatformRoleMobile || role == PlatformRoleSlate
}

/// Only the MacBooks have a battery inside.
#[cfg(target_os = "macos")]
fn ask() -> bool {
    std::process::Command::new("/usr/bin/pmset").args(["-g", "batt"]).output().is_ok_and(|said| has_a_battery(&String::from_utf8_lossy(&said.stdout)))
}

#[cfg(any(target_os = "macos", test))]
fn has_a_battery(pmset: &str) -> bool {
    pmset.contains("InternalBattery")
}

/// The kind of case the computer's maker gave it. Without one, as on some small boards, a battery
/// of its own says as much.
#[cfg(target_os = "linux")]
fn ask() -> bool {
    let case = std::fs::read_to_string("/sys/class/dmi/id/chassis_type").ok().and_then(|kind| is_a_laptops_case(&kind));
    case.unwrap_or_else(|| {
        std::fs::read_dir("/sys/class/power_supply").is_ok_and(|supplies| {
            supplies.flatten().any(|supply| {
                let says = |of: &str| std::fs::read_to_string(supply.path().join(of)).unwrap_or_default();
                is_its_own_battery(&says("type"), &says("scope"))
            })
        })
    })
}

/// A wireless mouse or a headset has a battery too, which Linux lists along with the computer's
/// and marks as the device's.
#[cfg(any(target_os = "linux", test))]
fn is_its_own_battery(kind: &str, scope: &str) -> bool {
    kind.trim() == "Battery" && scope.trim() != "Device"
}

/// The number is from the SMBIOS standard. `None` for one that says nothing: other, or unknown.
#[cfg(any(target_os = "linux", test))]
fn is_a_laptops_case(kind: &str) -> Option<bool> {
    match kind.trim().parse::<u8>().ok()? & 0x7f {
        0..=2 => None,
        // Portable, laptop, notebook, sub-notebook, tablet, convertible and detachable.
        8 | 9 | 10 | 14 | 30 | 31 | 32 => Some(true),
        _ => Some(false),
    }
}

#[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "linux")))]
fn ask() -> bool {
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_laptop_is_known_by_its_case() {
        for laptop in ["8", "9\n", "10\n", "14", "31\n", "138"] {
            assert_eq!(is_a_laptops_case(laptop), Some(true), "{laptop:?}");
        }
        // A desktop, a tower, an all-in-one and a mini PC.
        for desk in ["3\n", "7", "13", "35"] {
            assert_eq!(is_a_laptops_case(desk), Some(false), "{desk:?}");
        }
        for nothing in ["1", "2\n", "", "n/a"] {
            assert_eq!(is_a_laptops_case(nothing), None, "{nothing:?}");
        }
    }

    #[test]
    fn a_mouse_s_battery_makes_no_laptop() {
        assert!(is_its_own_battery("Battery\n", ""));
        assert!(is_its_own_battery("Battery\n", "System\n"));
        assert!(!is_its_own_battery("Battery\n", "Device\n"));
        assert!(!is_its_own_battery("Mains\n", ""));
    }

    #[test]
    fn a_macbook_is_known_by_its_battery() {
        assert!(has_a_battery("Now drawing from 'AC Power'\n -InternalBattery-0 (id=1234)\t80%; charging; 1:10 remaining present: true\n"));
        assert!(!has_a_battery("Now drawing from 'AC Power'\n"));
        // One that the computer is plugged into isn't its own.
        assert!(!has_a_battery("Now drawing from 'UPS Power'\n -Back-UPS ES 700 (id=1)\t100%; charged\n"));
    }
}
