use std::fs::File;
use std::io::{Read, Write};
use std::os::fd::AsFd;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use nix::poll::{PollFd, PollFlags, PollTimeout, poll};
use nix::pty::openpty;
use regex::Regex;

use crate::config::Config;

const SESSION_TTL: Duration = Duration::from_secs(600);
const URL_WAIT_TIMEOUT: Duration = Duration::from_secs(10);
const SUBMIT_WAIT_TIMEOUT: Duration = Duration::from_secs(20);

fn url_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"https://accounts\.google\.com/o/oauth2/auth[^\s\x1b]+")
            .expect("valid OAuth URL regex")
    })
}

pub struct LoginSession {
    child: Mutex<Child>,
    master_write: Mutex<File>,
    output: Mutex<String>,
    closed: AtomicBool,
    created_at: Instant,
}

impl LoginSession {
    fn terminate(&self) {
        self.closed.store(true, Ordering::SeqCst);
        if let Ok(mut child) = self.child.lock()
            && matches!(child.try_wait(), Ok(None))
        {
            let _ = child.kill();
            let _ = child.wait();
        }
    }

    fn is_running(&self) -> bool {
        if self.closed.load(Ordering::SeqCst) {
            return false;
        }
        match self.child.lock() {
            Ok(mut child) => matches!(child.try_wait(), Ok(None)),
            Err(_) => false,
        }
    }

    fn try_wait_code(&self) -> Option<i32> {
        let mut child = self.child.lock().ok()?;
        match child.try_wait() {
            Ok(Some(status)) => Some(status.code().unwrap_or(-1)),
            _ => None,
        }
    }

    fn output_snapshot(&self) -> String {
        self.output.lock().map(|s| s.clone()).unwrap_or_default()
    }
}

impl Drop for LoginSession {
    fn drop(&mut self) {
        self.terminate();
    }
}

#[derive(Default)]
pub struct LoginManager {
    active: Mutex<Option<Arc<LoginSession>>>,
}

impl LoginManager {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn close_active(&self) {
        let prev = self.active.lock().ok().and_then(|mut g| g.take());
        if let Some(sess) = prev {
            sess.terminate();
        }
    }

    pub fn start(&self, cfg: &Config) -> Result<String, (u16, String)> {
        let session = {
            let mut guard = self
                .active
                .lock()
                .map_err(|_| (500, "Lock poisoned".to_string()))?;
            if let Some(prev) = guard.take() {
                prev.terminate();
            }

            let pty = openpty(None, None).map_err(|e| (500, format!("Failed to open PTY: {e}")))?;

            let slave_stdin = pty
                .slave
                .try_clone()
                .map_err(|e| (500, format!("Failed to clone PTY slave fd: {e}")))?;
            let slave_stdout = pty
                .slave
                .try_clone()
                .map_err(|e| (500, format!("Failed to clone PTY slave fd: {e}")))?;
            let slave_stderr = pty.slave;

            let child = Command::new(&cfg.agy_bin)
                .args(["login", "--no-browser"])
                .env("HOME", &cfg.home_dir)
                .stdin(Stdio::from(slave_stdin))
                .stdout(Stdio::from(slave_stdout))
                .stderr(Stdio::from(slave_stderr))
                .spawn()
                .map_err(|e| (500, format!("Failed to spawn agy login: {e}")))?;

            let master_read = File::from(pty.master);
            let master_write = master_read
                .try_clone()
                .map_err(|e| (500, format!("Failed to clone PTY master fd: {e}")))?;

            let sess = Arc::new(LoginSession {
                child: Mutex::new(child),
                master_write: Mutex::new(master_write),
                output: Mutex::new(String::new()),
                closed: AtomicBool::new(false),
                created_at: Instant::now(),
            });

            spawn_reader_thread(Arc::clone(&sess), master_read);
            *guard = Some(Arc::clone(&sess));
            sess
        };

        let deadline = Instant::now() + URL_WAIT_TIMEOUT;
        let mut found_url = None;

        while Instant::now() < deadline {
            {
                let out = session.output_snapshot();
                if let Some(url) = extract_oauth_url(&out) {
                    found_url = Some(url);
                    break;
                }
            }
            if !session.is_running() {
                break;
            }
            thread::sleep(Duration::from_millis(150));
        }

        match found_url {
            Some(url) => Ok(url),
            None => {
                let out = session.output_snapshot();
                let detail = out.trim();
                self.close_if_same(&session);
                Err((
                    500,
                    format!(
                        "Failed to get sign-in URL: {}",
                        if detail.is_empty() {
                            "no output"
                        } else {
                            detail
                        }
                    ),
                ))
            }
        }
    }

    pub fn submit(&self, raw_code: &str) -> Result<(), (u16, String)> {
        let code = raw_code.trim();
        if code.is_empty() {
            return Err((400, "Authorization code is required".to_string()));
        }
        if code.contains(['\r', '\n']) {
            return Err((400, "Authorization code must be a single line".to_string()));
        }

        let session = {
            let mut guard = self
                .active
                .lock()
                .map_err(|_| (500, "Lock poisoned".to_string()))?;
            match guard.as_ref() {
                Some(sess) if sess.is_running() && sess.created_at.elapsed() <= SESSION_TTL => {
                    Arc::clone(sess)
                }
                _ => {
                    if let Some(prev) = guard.take() {
                        prev.terminate();
                    }
                    return Err((
                        400,
                        "Sign-in session expired. Select Switch account again for a fresh link."
                            .to_string(),
                    ));
                }
            }
        };

        {
            let write_res = session
                .master_write
                .lock()
                .map_err(|_| std::io::Error::other("lock poisoned"))
                .and_then(|mut f| {
                    f.write_all(code.as_bytes())?;
                    f.write_all(b"\n")?;
                    f.flush()
                });
            if let Err(err) = write_res {
                self.close_if_same(&session);
                return Err((500, format!("Failed to send code to agy: {err}")));
            }
        }

        let deadline = Instant::now() + SUBMIT_WAIT_TIMEOUT;
        let mut exit_code = None;
        while Instant::now() < deadline {
            if let Some(code) = session.try_wait_code() {
                exit_code = Some(code);
                break;
            }
            thread::sleep(Duration::from_millis(200));
        }

        thread::sleep(Duration::from_millis(200));
        let out = session.output_snapshot();
        self.close_if_same(&session);

        match exit_code {
            Some(0) => Ok(()),
            other => {
                let tail = format_output_tail(&out);
                let label = match other {
                    Some(rc) => rc.to_string(),
                    None => "timeout".to_string(),
                };
                Err((
                    400,
                    format!(
                        "Login failed (exit {label}): {}",
                        if tail.is_empty() {
                            "unknown error"
                        } else {
                            &tail
                        }
                    ),
                ))
            }
        }
    }

    fn close_if_same(&self, target: &Arc<LoginSession>) {
        if let Ok(mut guard) = self.active.lock()
            && guard.as_ref().is_some_and(|cur| Arc::ptr_eq(cur, target))
        {
            guard.take();
        }
        target.terminate();
    }
}

fn spawn_reader_thread(sess: Arc<LoginSession>, mut master: File) {
    thread::spawn(move || {
        let mut buf = [0u8; 4096];
        loop {
            if sess.closed.load(Ordering::SeqCst) {
                break;
            }
            if sess.created_at.elapsed() > SESSION_TTL {
                sess.terminate();
                break;
            }

            let ready = {
                let mut fds = [PollFd::new(master.as_fd(), PollFlags::POLLIN)];
                match poll(&mut fds, PollTimeout::from(500u16)) {
                    Ok(n) if n > 0 => fds[0]
                        .revents()
                        .is_some_and(|r| r.intersects(PollFlags::POLLIN | PollFlags::POLLHUP)),
                    Ok(_) => false,
                    Err(nix::errno::Errno::EINTR) => continue,
                    Err(_) => break,
                }
            };

            if ready {
                match master.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        let chunk = String::from_utf8_lossy(&buf[..n]);
                        if let Ok(mut out) = sess.output.lock() {
                            out.push_str(&chunk);
                        }
                    }
                    Err(_) => break,
                }
            } else if !sess.is_running() {
                break;
            }
        }
    });
}

pub fn extract_oauth_url(output: &str) -> Option<String> {
    url_regex().find(output).map(|m| m.as_str().to_string())
}

pub fn format_output_tail(output: &str) -> String {
    let non_empty: Vec<&str> = output
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    let start = non_empty.len().saturating_sub(5);
    non_empty[start..].join(" | ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_google_oauth_url() {
        let sample = "Open this URL:\r\nhttps://accounts.google.com/o/oauth2/auth?client_id=123&scope=email\r\nPaste code:";
        assert_eq!(
            extract_oauth_url(sample).as_deref(),
            Some("https://accounts.google.com/o/oauth2/auth?client_id=123&scope=email")
        );
    }

    #[test]
    fn formats_last_five_non_empty_lines() {
        let sample = "\n1\n\n2\n3\n4\n5\n6\n  \n7\n";
        assert_eq!(format_output_tail(sample), "3 | 4 | 5 | 6 | 7");
    }
}
