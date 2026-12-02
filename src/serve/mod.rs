//! HTTP CI/CD trigger server (`shlane serve`).

pub mod http;
pub mod queue;
pub mod types;

use crate::error::{Result, ShlaneError};
use std::net::IpAddr;
use std::path::PathBuf;

/// Configuration for `shlane serve`.
#[derive(Debug, Clone)]
pub struct ServeOptions {
    pub host: String,
    pub port: u16,
    pub max_queue: usize,
    pub max_history: usize,
    pub file: Option<PathBuf>,
    pub cwd: PathBuf,
    pub profile: Option<String>,
}

/// Returns true if `host` refers to a loopback interface.
pub fn is_loopback_host(host: &str) -> bool {
    if host.eq_ignore_ascii_case("localhost") {
        return true;
    }
    host.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

/// Start the HTTP trigger server and block until it exits.
pub fn run(opts: ServeOptions) -> Result<()> {
    if !is_loopback_host(&opts.host) {
        eprintln!(
            "warning: binding to non-loopback host '{}' with no authentication enabled; anyone who can reach this port can trigger lanes",
            opts.host
        );
    }

    http::serve(opts).map_err(|message| ShlaneError::Action {
        action: "serve".to_string(),
        message,
    })
}

#[cfg(test)]
mod tests {
    use super::is_loopback_host;

    #[test]
    fn loopback_host_detection() {
        assert!(is_loopback_host("127.0.0.1"));
        assert!(is_loopback_host("127.0.1.1"));
        assert!(is_loopback_host("::1"));
        assert!(is_loopback_host("localhost"));
        assert!(is_loopback_host("LOCALHOST"));

        assert!(!is_loopback_host("0.0.0.0"));
        assert!(!is_loopback_host("::"));
        assert!(!is_loopback_host("192.168.1.10"));
        assert!(!is_loopback_host("example.com"));
    }
}
