//! Whether this is the only Spotlight running.

#[cfg(not(target_os = "linux"))]
pub use single_instance::SingleInstance;

/// Holds a name only one program can have. The `single-instance` crate does the same, but every
/// program started from here then holds the name too. So the copy that Spotlight opens after a
/// reset or a crash found the name taken, by itself, and closed again.
#[cfg(target_os = "linux")]
pub struct SingleInstance(Option<std::os::unix::net::UnixListener>);

#[cfg(target_os = "linux")]
impl SingleInstance {
    pub fn new(name: &str) -> std::io::Result<Self> {
        use std::os::{linux::net::SocketAddrExt, unix::net::{SocketAddr, UnixListener}};
        match UnixListener::bind_addr(&SocketAddr::from_abstract_name(name)?) {
            Ok(held) => Ok(Self(Some(held))),
            Err(error) if error.kind() == std::io::ErrorKind::AddrInUse => Ok(Self(None)),
            Err(error) => Err(error),
        }
    }

    pub fn is_single(&self) -> bool {
        self.0.is_some()
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    #[test]
    fn a_program_started_from_here_does_not_hold_the_name() {
        let name = format!("spotlight-only-copy-{}", std::process::id());
        let first = SingleInstance::new(&name).unwrap();
        assert!(first.is_single());
        assert!(!SingleInstance::new(&name).unwrap().is_single());
        let mut started = std::process::Command::new("sleep").arg("20").spawn().unwrap();
        drop(first);
        let next = SingleInstance::new(&name).unwrap().is_single();
        started.kill().unwrap();
        started.wait().unwrap();
        assert!(next);
    }
}
