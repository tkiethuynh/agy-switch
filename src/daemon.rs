use std::collections::HashMap;
use std::ffi::OsStr;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::Serialize;
use tokio::process::Command;
use tokio::time::timeout;

use crate::config::Config;

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct RcStatus {
    pub instance: String,
    pub email: String,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct DaemonInfo {
    pub state: String,
    pub substate: String,
    pub since: String,
    pub memory_mb: Option<u64>,
    pub pid: u32,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct StatusPayload {
    pub unit: String,
    pub host: String,
    pub email: String,
    pub active_id: String,
    pub instance: String,
    pub ts: u64,
    pub state: String,
    pub substate: String,
    pub since: String,
    pub memory_mb: Option<u64>,
    pub pid: u32,
}

#[derive(Debug)]
pub struct CmdResult {
    pub code: i32,
    pub stdout: String,
    pub stderr: String,
}

pub async fn run_cmd<I, S>(
    program: &OsStr,
    args: I,
    cfg: &Config,
    limit: Duration,
) -> Result<CmdResult, String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    let mut cmd = Command::new(program);
    cmd.args(args).env("HOME", &cfg.home_dir).kill_on_drop(true);

    let output = match timeout(limit, cmd.output()).await {
        Ok(Ok(out)) => out,
        Ok(Err(err)) => {
            return Err(format!(
                "failed to execute {}: {err}",
                program.to_string_lossy()
            ));
        }
        Err(_) => {
            return Err(format!(
                "command {} timed out after {}s",
                program.to_string_lossy(),
                limit.as_secs()
            ));
        }
    };

    Ok(CmdResult {
        code: output.status.code().unwrap_or(-1),
        stdout: String::from_utf8_lossy(&output.stdout).trim().to_string(),
        stderr: String::from_utf8_lossy(&output.stderr).trim().to_string(),
    })
}

pub async fn run_systemctl(
    args: &[&str],
    cfg: &Config,
    limit: Duration,
) -> Result<CmdResult, String> {
    let mut full_args = Vec::with_capacity(args.len() + 1);
    full_args.push("--user");
    full_args.extend_from_slice(args);
    run_cmd(OsStr::new("systemctl"), full_args, cfg, limit).await
}

pub async fn get_rc_status(cfg: &Config) -> RcStatus {
    match run_cmd(
        cfg.agy_bin.as_os_str(),
        ["remote-control", "status"],
        cfg,
        Duration::from_secs(10),
    )
    .await
    {
        Ok(res) if res.code == 0 => parse_rc_status(&res.stdout),
        _ => RcStatus {
            instance: String::new(),
            email: String::new(),
        },
    }
}

pub async fn get_daemon_info(cfg: &Config) -> DaemonInfo {
    match run_systemctl(
        &[
            "show",
            &cfg.unit,
            "--property=ActiveState,SubState,ActiveEnterTimestamp,MemoryCurrent,MainPID",
        ],
        cfg,
        Duration::from_secs(30),
    )
    .await
    {
        Ok(res) if res.code == 0 => parse_daemon_info(&res.stdout),
        _ => DaemonInfo {
            state: "unknown".to_string(),
            substate: String::new(),
            since: String::new(),
            memory_mb: None,
            pid: 0,
        },
    }
}

pub async fn collect_status(cfg: &Config) -> StatusPayload {
    let (info, rc_info) = tokio::join!(get_daemon_info(cfg), get_rc_status(cfg));
    let active_id = if rc_info.email.is_empty() {
        String::new()
    } else {
        rc_info
            .email
            .split('@')
            .next()
            .unwrap_or_default()
            .to_string()
    };

    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);

    StatusPayload {
        unit: cfg.unit.clone(),
        host: cfg.host_label.clone(),
        email: rc_info.email,
        active_id,
        instance: rc_info.instance,
        ts,
        state: info.state,
        substate: info.substate,
        since: info.since,
        memory_mb: info.memory_mb,
        pid: info.pid,
    }
}

pub fn parse_rc_status(output: &str) -> RcStatus {
    let mut instance = String::new();
    let mut email = String::new();

    for line in output.lines() {
        if let Some(rest) = line.strip_prefix("Instance name:") {
            let raw = rest.trim();
            instance = raw.split(" (").next().unwrap_or(raw).trim().to_string();
        } else if let Some(rest) = line.strip_prefix("Signed in as:") {
            email = rest.trim().to_string();
        }
    }

    RcStatus { instance, email }
}

pub fn parse_daemon_info(output: &str) -> DaemonInfo {
    let mut props = HashMap::new();
    for line in output.lines() {
        if let Some((k, v)) = line.split_once('=') {
            props.insert(k, v);
        }
    }

    let memory_mb = props
        .get("MemoryCurrent")
        .and_then(|raw| raw.parse::<u64>().ok())
        .filter(|&val| val < (1u64 << 60))
        .map(|val| (val as f64 / (1024.0 * 1024.0)).round() as u64);

    let pid = props
        .get("MainPID")
        .and_then(|raw| raw.parse::<u32>().ok())
        .unwrap_or(0);

    DaemonInfo {
        state: props
            .get("ActiveState")
            .copied()
            .unwrap_or("unknown")
            .to_string(),
        substate: props.get("SubState").copied().unwrap_or("").to_string(),
        since: props
            .get("ActiveEnterTimestamp")
            .copied()
            .unwrap_or("")
            .to_string(),
        memory_mb,
        pid,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_rc_status_output() {
        let out =
            "Daemon: running\nInstance name: oracle (abc-123)\nSigned in as: user@example.com\n";
        let parsed = parse_rc_status(out);
        assert_eq!(parsed.instance, "oracle");
        assert_eq!(parsed.email, "user@example.com");
    }

    #[test]
    fn parses_daemon_info_properties() {
        let out = "\
MainPID=12345
ActiveState=active
SubState=running
ActiveEnterTimestamp=Sat 2026-12-26 19:00:00 +07
MemoryCurrent=94371840
";
        let info = parse_daemon_info(out);
        assert_eq!(info.state, "active");
        assert_eq!(info.substate, "running");
        assert_eq!(info.since, "Sat 2026-12-26 19:00:00 +07");
        assert_eq!(info.memory_mb, Some(90));
        assert_eq!(info.pid, 12345);
    }

    #[test]
    fn ignores_sentinel_memory_current() {
        let out =
            "ActiveState=inactive\nSubState=dead\nMemoryCurrent=18446744073709551615\nMainPID=0\n";
        let info = parse_daemon_info(out);
        assert_eq!(info.state, "inactive");
        assert_eq!(info.memory_mb, None);
        assert_eq!(info.pid, 0);
    }
}
