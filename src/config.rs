use std::net::SocketAddr;
use std::path::{Path, PathBuf};

use clap::Parser;

#[derive(Debug, Parser)]
#[command(
    name = "agy-switch",
    version,
    about = "Thin web switcher for antigravity-cli-daemon.service"
)]
pub struct Cli {
    /// TCP address to listen on when --socket is not set
    #[arg(long, env = "AGY_SWITCH_LISTEN", default_value = "127.0.0.1:8080")]
    pub listen: SocketAddr,

    /// Unix domain socket path to listen on (overrides --listen when set)
    #[arg(long, env = "AGY_SWITCH_SOCK")]
    pub socket: Option<PathBuf>,

    /// Octal permissions mode for the Unix domain socket
    #[arg(long, env = "AGY_SWITCH_SOCKET_MODE", default_value = "0660", value_parser = parse_octal_mode)]
    pub socket_mode: u32,

    /// Path to the `agy` CLI binary (defaults to PATH lookup, then ~/.local/bin/agy)
    #[arg(long, env = "AGY_SWITCH_BIN")]
    pub agy_bin: Option<PathBuf>,

    /// systemd --user unit name for the Antigravity daemon
    #[arg(
        long,
        env = "AGY_SWITCH_UNIT",
        default_value = "antigravity-cli-daemon.service"
    )]
    pub unit: String,

    /// Host label displayed in the web UI (defaults to system hostname)
    #[arg(long, env = "AGY_SWITCH_HOST")]
    pub host_label: Option<String>,
}

#[derive(Debug, Clone)]
pub enum BindTarget {
    Tcp(SocketAddr),
    Unix { path: PathBuf, mode: u32 },
}

#[derive(Debug, Clone)]
pub struct Config {
    pub bind: BindTarget,
    pub agy_bin: PathBuf,
    pub unit: String,
    pub host_label: String,
    pub home_dir: PathBuf,
}

impl Config {
    pub fn from_cli(cli: Cli) -> Self {
        let home_dir = std::env::var_os("HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("/"));

        let bind = match cli.socket {
            Some(path) => BindTarget::Unix {
                path,
                mode: cli.socket_mode,
            },
            None => BindTarget::Tcp(cli.listen),
        };

        let agy_bin = cli
            .agy_bin
            .unwrap_or_else(|| resolve_default_agy_bin(&home_dir));

        let host_label = cli
            .host_label
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(detect_hostname);

        Self {
            bind,
            agy_bin,
            unit: cli.unit,
            host_label,
            home_dir,
        }
    }
}

pub fn parse_octal_mode(raw: &str) -> Result<u32, String> {
    let trimmed = raw.trim().trim_start_matches("0o").trim_start_matches("0O");
    let mode = u32::from_str_radix(trimmed, 8)
        .map_err(|_| format!("invalid octal socket mode: '{raw}'"))?;
    if mode > 0o7777 {
        return Err(format!("socket mode out of range: '{raw}'"));
    }
    Ok(mode)
}

fn resolve_default_agy_bin(home_dir: &Path) -> PathBuf {
    if let Some(path_var) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path_var) {
            let candidate = dir.join("agy");
            if candidate.is_file() {
                return candidate;
            }
        }
    }

    let local_bin = home_dir.join(".local/bin/agy");
    if local_bin.is_file() {
        return local_bin;
    }

    PathBuf::from("agy")
}

fn detect_hostname() -> String {
    if let Ok(contents) = std::fs::read_to_string("/proc/sys/kernel/hostname") {
        let trimmed = contents.trim();
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
    }
    if let Ok(val) = std::env::var("HOSTNAME") {
        let trimmed = val.trim();
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
    }
    "localhost".to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_octal_modes() {
        assert_eq!(parse_octal_mode("0660").unwrap(), 0o660);
        assert_eq!(parse_octal_mode("600").unwrap(), 0o600);
        assert_eq!(parse_octal_mode("0o644").unwrap(), 0o644);
        assert!(parse_octal_mode("0888").is_err());
        assert!(parse_octal_mode("10000").is_err());
    }
}
