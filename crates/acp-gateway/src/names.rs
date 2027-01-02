//! Finds the addresses of a host by its name.

use std::collections::BTreeSet;
use std::net::{IpAddr, SocketAddr};
use std::process::Stdio;
use std::time::Duration;

use reqwest::dns::{Addrs, Name, Resolve, Resolving};

/// How long the system's own tool may take.
const ASKING: Duration = Duration::from_secs(10);

/// The addresses of `host`, the preferred ones first.
pub async fn look_up(host: &str, port: u16) -> std::io::Result<Vec<SocketAddr>> {
    let failed = match tokio::net::lookup_host((host, port)).await {
        Ok(found) => return Ok(found.collect()),
        Err(error) => error,
    };
    // The build for Linux runs on any distribution, and so knows nothing of the
    // ways to find a name that only this one has, such as for `.local` names.
    if cfg!(target_env = "musl") {
        let found = ask_system(host, port).await;
        if !found.is_empty() {
            return Ok(found);
        }
    }
    Err(failed)
}

/// What the tool says that comes with the system's own way to find names.
async fn ask_system(host: &str, port: u16) -> Vec<SocketAddr> {
    if host.starts_with('-') {
        return Vec::new();
    }
    let mut asked = tokio::process::Command::new("getent");
    asked.args(["ahosts", host]).kill_on_drop(true);
    asked.stdin(Stdio::null()).stderr(Stdio::null());
    let Ok(Ok(said)) = tokio::time::timeout(ASKING, asked.output()).await else {
        return Vec::new();
    };
    let said = String::from_utf8_lossy(&said.stdout);
    let addresses = said.lines().filter_map(|line| {
        let address: IpAddr = line.split_whitespace().next()?.parse().ok()?;
        Some(SocketAddr::new(address, port))
    });
    // Each is there once for every kind of socket.
    let mut seen = BTreeSet::new();
    addresses.filter(|address| seen.insert(*address)).collect()
}

/// The same for HTTP.
pub(crate) struct Names;

impl Resolve for Names {
    fn resolve(&self, name: Name) -> Resolving {
        Box::pin(async move {
            let found = look_up(name.as_str(), 0).await?;
            Ok(Box::new(found.into_iter()) as Addrs)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_name_has_its_addresses() {
        let found = look_up("localhost", 5).await.unwrap();
        assert!(
            found
                .iter()
                .all(|at| at.ip().is_loopback() && at.port() == 5)
        );
        assert_ne!(found.len(), 0);
        assert!(look_up("none.invalid", 5).await.is_err());
    }

    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    #[tokio::test]
    async fn the_system_is_asked_too() {
        let found = ask_system("localhost", 5).await;
        assert!(
            found
                .iter()
                .all(|at| at.ip().is_loopback() && at.port() == 5)
        );
        let once: BTreeSet<_> = found.iter().collect();
        assert!(!found.is_empty() && once.len() == found.len());
        for none in ["none.invalid", "--help"] {
            assert_eq!(ask_system(none, 5).await.len(), 0);
        }
    }
}
