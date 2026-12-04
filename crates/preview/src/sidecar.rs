//! Sidecar process execution.
//!
//! External tools are optional. When configured, they run with:
//!
//! * an argument array and no shell,
//! * an absolute executable path,
//! * stdin closed, stdout/stderr piped and drained with hard caps,
//! * a new process group, so a timeout can kill the whole tree,
//! * a wall-clock timeout and `kill_on_drop` as a final safety net.
//!
//! No user-controlled values ever become options: callers pass a fixed argument
//! list and only file paths under the engine's staging directory.

use std::ffi::OsString;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use tokio::io::AsyncReadExt;
use tokio::process::{Child, Command};

use crate::error::{PreviewError, Result};

/// A fully specified sidecar invocation. Built only by previewers.
#[derive(Debug, Clone)]
pub(crate) struct SidecarSpec {
    pub program: PathBuf,
    pub args: Vec<OsString>,
    pub timeout: Duration,
    pub stdout_cap: usize,
    pub stderr_cap: usize,
}

/// Captured sidecar output.
#[derive(Debug)]
pub(crate) struct SidecarOutput {
    pub success: bool,
    pub code: Option<i32>,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub stdout_truncated: bool,
    pub stderr_truncated: bool,
}

impl SidecarOutput {
    pub fn stderr_text(&self) -> String {
        let text = String::from_utf8_lossy(&self.stderr);
        let mut out: String = text.chars().take(8192).collect();
        if self.stderr_truncated || text.chars().count() > 8192 {
            out.push_str("\n[stderr truncated]");
        }
        out
    }
}

/// Kills the process group when dropped. Disarmed after a normal exit.
struct GroupKillGuard {
    pid: u32,
    armed: Arc<AtomicBool>,
}

impl GroupKillGuard {
    #[cfg(unix)]
    fn new(pid: u32) -> Self {
        Self {
            pid,
            armed: Arc::new(AtomicBool::new(true)),
        }
    }

    fn disarm(&self) {
        self.armed.store(false, Ordering::SeqCst);
    }
}

impl Drop for GroupKillGuard {
    fn drop(&mut self) {
        if !self.armed.load(Ordering::SeqCst) {
            return;
        }
        #[cfg(unix)]
        {
            // The child was spawned with process_group(0), so its pgid == pid.
            // Negative pid signals the whole group.
            let _ = unsafe { libc::kill(-(self.pid as libc::pid_t), libc::SIGKILL) };
        }
    }
}

fn build_command(spec: &SidecarSpec) -> Command {
    let mut cmd = Command::new(&spec.program);
    cmd.args(&spec.args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    #[cfg(unix)]
    cmd.process_group(0);
    cmd
}

/// Run a sidecar to completion or until `spec.timeout` expires.
pub(crate) async fn run(spec: &SidecarSpec) -> Result<SidecarOutput> {
    if !spec.program.is_absolute() {
        return Err(PreviewError::Config(format!(
            "sidecar path is not absolute: {:?}",
            spec.program
        )));
    }
    if !spec.program.is_file() {
        return Err(PreviewError::ToolMissing(
            spec.program.display().to_string(),
        ));
    }

    let started = Instant::now();
    let mut child: Child = build_command(spec)
        .spawn()
        .map_err(|err| PreviewError::ToolFailed {
            tool: spec.program.display().to_string(),
            code: None,
            stderr: err.to_string(),
        })?;

    let pid = child
        .id()
        .ok_or_else(|| PreviewError::Internal("sidecar exited before spawn completed".into()))?;

    #[cfg(unix)]
    let guard = GroupKillGuard::new(pid);
    #[cfg(not(unix))]
    let guard = GroupKillGuard {
        pid,
        armed: Arc::new(AtomicBool::new(false)),
    };

    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let stdout_cap = spec.stdout_cap;
    let stderr_cap = spec.stderr_cap;
    let stdout_task = tokio::spawn(async move {
        match stdout {
            Some(pipe) => drain_capped(pipe, stdout_cap).await,
            None => (Vec::new(), false),
        }
    });
    let stderr_task = tokio::spawn(async move {
        match stderr {
            Some(pipe) => drain_capped(pipe, stderr_cap).await,
            None => (Vec::new(), false),
        }
    });

    let wait = tokio::time::timeout(spec.timeout, child.wait()).await;
    let status = match wait {
        Ok(Ok(status)) => status,
        Ok(Err(err)) => {
            guard.disarm();
            stdout_task.abort();
            stderr_task.abort();
            return Err(PreviewError::ToolFailed {
                tool: spec.program.display().to_string(),
                code: None,
                stderr: err.to_string(),
            });
        }
        Err(_) => {
            // Kill the whole process group, then reap. The drop guard remains
            // armed until the child is reaped in case this future is cancelled.
            #[cfg(unix)]
            unsafe {
                libc::kill(-(pid as libc::pid_t), libc::SIGKILL);
            }
            let _ = child.kill().await;
            let _ = tokio::time::timeout(Duration::from_secs(2), child.wait()).await;
            guard.disarm();
            stdout_task.abort();
            stderr_task.abort();
            return Err(PreviewError::Timeout {
                what: format!("sidecar {}", spec.program.display()),
                secs: started.elapsed().as_secs_f64(),
            });
        }
    };

    guard.disarm();

    let (stdout, stdout_truncated) = stdout_task.await.unwrap_or((Vec::new(), false));
    let (stderr, stderr_truncated) = stderr_task.await.unwrap_or((Vec::new(), false));

    Ok(SidecarOutput {
        success: status.success(),
        code: status.code(),
        stdout,
        stderr,
        stdout_truncated,
        stderr_truncated,
    })
}

/// Read a pipe to EOF, storing at most `cap` bytes. Draining continues after
/// the cap so the child never blocks on a full pipe.
async fn drain_capped<R>(mut reader: R, cap: usize) -> (Vec<u8>, bool)
where
    R: tokio::io::AsyncRead + Unpin,
{
    let mut out: Vec<u8> = Vec::with_capacity(cap.min(64 * 1024));
    let mut buf = [0u8; 16 * 1024];
    let mut truncated = false;
    loop {
        match reader.read(&mut buf).await {
            Ok(0) => break,
            Ok(n) => {
                let room = cap.saturating_sub(out.len());
                if room == 0 {
                    truncated = true;
                } else {
                    let take = n.min(room);
                    out.extend_from_slice(&buf[..take]);
                    if take < n {
                        truncated = true;
                    }
                }
            }
            Err(_) => break,
        }
    }
    (out, truncated)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn sleep_script(dir: &std::path::Path, secs: u64) -> PathBuf {
        let path = dir.join("fake-sidecar.sh");
        std::fs::write(&path, format!("#!/bin/sh\nsleep {secs}\n")).expect("write script");
        let mut perms = std::fs::metadata(&path).expect("stat").permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&path, perms).expect("chmod");
        path
    }

    #[tokio::test]
    async fn sleeping_sidecar_is_killed_on_timeout() {
        let dir = tempfile::tempdir().expect("tempdir");
        let program = sleep_script(dir.path(), 10);
        let spec = SidecarSpec {
            program,
            args: Vec::new(),
            timeout: Duration::from_millis(250),
            stdout_cap: 1024,
            stderr_cap: 1024,
        };
        let started = Instant::now();
        let err = run(&spec).await.expect_err("must time out");
        assert!(matches!(err, PreviewError::Timeout { .. }), "{err}");
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "kill took too long"
        );
    }

    #[tokio::test]
    async fn output_is_capped_but_drained() {
        let dir = tempfile::tempdir().expect("tempdir");
        let program = dir.path().join("spam.sh");
        std::fs::write(
            &program,
            "#!/bin/sh\ni=0\nwhile [ $i -lt 200 ]; do echo 0123456789; i=$((i+1)); done\n",
        )
        .expect("write");
        let mut perms = std::fs::metadata(&program).expect("stat").permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&program, perms).expect("chmod");

        let spec = SidecarSpec {
            program,
            args: Vec::new(),
            timeout: Duration::from_secs(5),
            stdout_cap: 64,
            stderr_cap: 64,
        };
        let out = run(&spec).await.expect("run");
        assert!(out.success);
        assert!(out.stdout.len() <= 64);
        assert!(out.stdout_truncated);
    }
}
