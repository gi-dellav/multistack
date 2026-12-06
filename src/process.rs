use std::io::{Read, Write};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
use std::thread::JoinHandle;
use std::time::Instant;

#[cfg(not(test))]
use notify_rust::Notification;
use parking_lot::Mutex;
use portable_pty::{CommandBuilder, NativePtySystem, PtySize, PtySystem};

use crate::Mode;
use crate::remote::{self, ExecutionHost, SshTarget};
use crate::status;

pub struct Process {
    pub id: usize,
    pub project_id: usize,
    /// Path on the execution host (local filesystem or remote host).
    pub project_dir: String,
    /// Expected worktree directory for `--worktree` agents (sibling of
    /// `project_dir`). `None` for bare/parallel/temporary processes.
    pub worktree_dir: Option<String>,
    pub host: ExecutionHost,
    pub name: String,
    pub child: Option<Box<dyn portable_pty::Child + Send>>,
    pub master: Option<Box<dyn portable_pty::MasterPty + Send>>,
    pub master_writer: Option<Box<dyn Write + Send>>,
    pub parser: Arc<Mutex<vt100::Parser>>,
    pub alive: Arc<AtomicBool>,
    pub status: Arc<AtomicU8>,
    pub active_ms: Arc<AtomicU64>,
    pub cycle_start: Arc<Mutex<Option<Instant>>>,
    /// Set when the agent finishes working (`stop` signal) and cleared when
    /// its TTY is opened. Drives the unread-activity dot in the list view.
    pub has_unread: Arc<AtomicBool>,
    pub status_socket_path: Option<String>,
    pub shutdown_flag: Option<Arc<AtomicBool>>,
    pub listener_thread: Option<JoinHandle<()>>,
    pub kill_on_drop: bool,
    pub name_shared: Option<Arc<Mutex<String>>>,
    pub prev_screen: Arc<Mutex<Option<vt100::Screen>>>,
    /// Exit code captured via `try_wait()` polling in `sync_statuses`.
    /// `None` = still running (or unknown, e.g. killed on drop).
    pub exit_code: Arc<Mutex<Option<u32>>>,
    /// Signal name when the child died from a signal (unix), if known.
    pub exit_signal: Arc<Mutex<Option<String>>>,
    /// Raw PTY bytes (capped ring) used to show a log tail when the
    /// subprocess fails. Appended by the reader thread.
    pub log_buffer: Arc<Mutex<Vec<u8>>>,
}

/// Smallest grid height vt100 can handle: on a 1-row grid it panics
/// (integer underflow in `grid.rs`) as soon as output has to scroll — e.g.
/// any line that wraps. In the PTY reader thread that panic would also
/// skip the `alive = false` store, leaving a dead agent marked alive.
pub const MIN_SCREEN_ROWS: u16 = 2;

/// Clamp a requested terminal size to one that is safe for both
/// portable-pty (rejects 0) and vt100 (see [`MIN_SCREEN_ROWS`]). A zero
/// dimension means "unknown" and falls back to the classic 80x24.
pub fn screen_size(rows: u16, cols: u16) -> (u16, u16) {
    let rows = if rows == 0 {
        24
    } else {
        rows.max(MIN_SCREEN_ROWS)
    };
    let cols = if cols == 0 { 80 } else { cols };
    (rows, cols)
}

/// Replace `parser` with one of the new size, replaying the visible screen
/// into it (scrollback is kept as a capacity, not as content).
pub fn resize_parser(parser: &Mutex<vt100::Parser>, rows: u16, cols: u16) {
    let (rows, cols) = screen_size(rows, cols);
    let mut parser = parser.lock();
    let old_screen = parser.screen().clone();
    let mut new_parser = vt100::Parser::new(rows, cols, old_screen.scrollback());
    new_parser.process(&old_screen.contents_formatted());
    *parser = new_parser;
}

/// Max raw bytes kept per process for failure diagnosis (~64 KiB).
pub const LOG_BUFFER_CAP: usize = 64 * 1024;
/// How many tail lines the TUI error pane shows.
pub const LOG_TAIL_LINES: usize = 6;

impl Process {
    /// Directory the agent actually works in: the worktree when one was
    /// requested (even if it hasn't been created yet), else the project dir.
    pub fn effective_dir(&self) -> String {
        self.worktree_dir
            .clone()
            .unwrap_or_else(|| self.project_dir.clone())
    }

    /// Clear the unread-activity dot (agent has been viewed).
    pub fn mark_seen(&self) {
        self.has_unread.store(false, Ordering::SeqCst);
    }
}

/// Clear the unread flag for the process currently shown in a TTY, if any.
/// Call before every render so a `stop` that lands while the user is watching
/// never produces a stale dot when they return to the list.
pub fn mark_tty_seen(mode: &Mode, processes: &[Process]) {
    if let Mode::Tty { process_id } = mode
        && let Some(proc) = processes.iter().find(|p| p.id == *process_id)
    {
        proc.mark_seen();
    }
}

/// Append raw PTY bytes to the capped log ring.
pub fn push_log(log: &Mutex<Vec<u8>>, bytes: &[u8]) {
    let mut guard = log.lock();
    if bytes.len() >= LOG_BUFFER_CAP {
        *guard = bytes[bytes.len() - LOG_BUFFER_CAP..].to_vec();
        return;
    }
    if guard.len() + bytes.len() > LOG_BUFFER_CAP {
        let overflow = guard.len() + bytes.len() - LOG_BUFFER_CAP;
        guard.drain(..overflow);
    }
    guard.extend_from_slice(bytes);
}

/// Last `n` non-empty plain-text lines from raw PTY bytes: strips ANSI/CSI
/// via a scratch `vt100::Parser` sized to the current screen so wrapped
/// output reflows instead of truncating.
pub fn log_tail_lines(log: &[u8], rows: u16, cols: u16, n: usize) -> Vec<String> {
    if log.is_empty() || n == 0 {
        return Vec::new();
    }
    let (rows, cols) = screen_size(rows, cols);
    let mut parser = vt100::Parser::new(rows, cols, 0);
    parser.process(log);
    let contents = parser.screen().contents();
    let lines: Vec<String> = contents
        .lines()
        .map(str::trim_end)
        .filter(|l| !l.trim().is_empty())
        .map(|l| {
            let mut s: String = l.chars().take(cols as usize).collect();
            if l.chars().count() > cols as usize {
                // `cols` is u16 >= 1 so saturating_sub is safe.
                while s.chars().count() > (cols as usize).saturating_sub(1) {
                    s.pop();
                }
                s.push('…');
            }
            s
        })
        .collect();
    let start = lines.len().saturating_sub(n);
    lines[start..].to_vec()
}

/// True when the process exited with a non-zero code or terminating signal.
pub fn failed(proc: &Process) -> bool {
    if proc.exit_signal.lock().is_some() {
        return true;
    }
    matches!(*proc.exit_code.lock(), Some(code) if code != 0)
}

/// One-line human-readable exit reason, e.g. `exit code 1` or
/// `killed by SIGKILL`. Empty when the child is still running.
pub fn exit_reason(proc: &Process) -> Option<String> {
    if let Some(sig) = proc.exit_signal.lock().clone() {
        return Some(format!("killed by {sig}"));
    }
    proc.exit_code
        .lock()
        .map(|code| format!("exit code {code}"))
}

/// Poll a live child's `try_wait()` once and stash the result. Returns the
/// exit status when the child has terminated.
fn poll_exit(proc: &mut Process) -> Option<portable_pty::ExitStatus> {
    let child = proc.child.as_mut()?;
    // `try_wait` succeeds exactly once: after it returns `Some`, the child
    // is reaped and later calls may error — hence stash in Arcs.
    if proc.exit_code.lock().is_some() || proc.exit_signal.lock().is_some() {
        return None;
    }
    match child.try_wait() {
        Ok(Some(status)) => {
            *proc.exit_code.lock() = Some(status.exit_code());
            if let Some(sig) = status.signal() {
                *proc.exit_signal.lock() = Some(sig.to_string());
            }
            Some(status)
        }
        Ok(None) | Err(_) => None,
    }
}
/// [`poll_exit`], retried for up to `grace` while the child is not yet
/// reapable. Only for a child whose PTY already reported EOF.
fn poll_exit_bounded(proc: &mut Process, grace: std::time::Duration) {
    let deadline = Instant::now() + grace;
    loop {
        if poll_exit(proc).is_some()
            || proc.child.is_none()
            || proc.exit_code.lock().is_some()
            || proc.exit_signal.lock().is_some()
            || Instant::now() >= deadline
        {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        if let Some(ref flag) = self.shutdown_flag {
            flag.store(true, Ordering::SeqCst);
        }
        if let Some(handle) = self.listener_thread.take() {
            // The listener polls the shutdown flag every 100ms; give it a
            // bounded grace period so a wedged socket can't freeze the UI.
            let deadline = Instant::now() + std::time::Duration::from_secs(1);
            while !handle.is_finished() && Instant::now() < deadline {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            if handle.is_finished() {
                let _ = handle.join();
            }
            // If still running, detach: the thread owns only Arcs + the
            // socket path and exits on its next poll.
        }
        if let Some(ref path) = self.status_socket_path {
            let _ = std::fs::remove_file(path);
        }
        // Always terminate the child before waiting: a `d`/`l`/quit on a
        // still-running agent must not orphan it, and an unconditional
        // blocking `wait()` on a live interactive child would freeze the UI.
        // `kill` on an already-dead child is a harmless no-op error.
        if let Some(ref mut child) = self.child {
            let _ = child.kill();
        }
        drop(self.master_writer.take());
        drop(self.master.take());
        if let Some(ref mut child) = self.child {
            // Bounded reap: `wait()` blocks until the child exits, so poll
            // `try_wait()` first and only block briefly.
            let deadline = Instant::now() + std::time::Duration::from_millis(500);
            loop {
                match child.try_wait() {
                    Ok(Some(_)) => break,
                    Ok(None) => {
                        if Instant::now() >= deadline {
                            break;
                        }
                        std::thread::sleep(std::time::Duration::from_millis(10));
                    }
                    Err(_) => break,
                }
            }
            // The child is dead or reaped above; `wait()` now returns
            // immediately. If the deadline expired with a live child (e.g.
            // ignoring SIGKILL), detach it rather than hanging the TUI.
            if matches!(child.try_wait(), Ok(Some(_)) | Err(_)) {
                let _ = child.wait();
            }
        }
    }
}

pub fn check_tty_alive(mode: &Mode, processes: &mut Vec<Process>) -> Option<usize> {
    match mode {
        Mode::Tty { process_id } => {
            let pid = *process_id;
            let Some(idx) = processes.iter().position(|p| p.id == pid) else {
                processes.retain(|p| p.id != pid);
                return Some(0);
            };
            if processes[idx].alive.load(Ordering::SeqCst) {
                return None;
            }
            // Reap the exit status now so the dead agent keeps its
            // failure reason for the TUI error view. The PTY hits EOF a
            // moment before the child is reapable, so give it a short
            // bounded grace period instead of misreading a failure as a
            // clean exit.
            poll_exit_bounded(&mut processes[idx], std::time::Duration::from_millis(200));
            // A failed agent stays in the list *and* stays viewable: the
            // TTY keeps showing its final screen (the list's "Enter: full
            // log" hint) until the user presses Esc. Its `speck apply` and
            // notification run exactly once, from `sync_statuses`.
            if failed(&processes[idx]) {
                return None;
            }
            // Clean exit: flush pending specs, then prune immediately.
            run_speck_apply_for_process(&processes[idx]);
            processes.retain(|p| p.id != pid);
            Some(0)
        }
        Mode::TempTty {
            process,
            previous_selected,
        } => {
            if !process.alive.load(Ordering::SeqCst) {
                run_speck_apply_if_present(&process.host, &process.project_dir);
                Some(*previous_selected)
            } else {
                None
            }
        }
        _ => None,
    }
}

pub fn spawn_pty(
    pty_system: &NativePtySystem,
    cmd: &str,
    args: &[String],
    title: Option<&str>,
    rows: u16,
    cols: u16,
    cwd: &str,
) -> std::io::Result<Process> {
    // portable-pty rejects 0x0 sizes; clamp to vt100-compatible minimums.
    let (rows, cols) = screen_size(rows, cols);
    let pair = pty_system
        .openpty(PtySize {
            rows,
            cols,
            pixel_width: 0,
            pixel_height: 0,
        })
        .map_err(std::io::Error::other)?;

    let mut cmd_builder = CommandBuilder::new(cmd);
    for arg in args {
        cmd_builder.arg(arg);
    }
    cmd_builder.cwd(cwd);
    let child = pair
        .slave
        .spawn_command(cmd_builder)
        .map_err(std::io::Error::other)?;

    drop(pair.slave);

    let reader = pair
        .master
        .try_clone_reader()
        .map_err(std::io::Error::other)?;
    let writer = pair.master.take_writer().map_err(std::io::Error::other)?;

    let parser = Arc::new(Mutex::new(vt100::Parser::new(rows, cols, 0)));
    let parser_clone = parser.clone();
    let alive = Arc::new(AtomicBool::new(true));
    let alive_clone = alive.clone();
    let log_buffer = Arc::new(Mutex::new(Vec::new()));
    let log_clone = log_buffer.clone();

    std::thread::spawn(move || {
        let mut reader = reader;
        let mut buf = [0u8; 4096];
        loop {
            match reader.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    push_log(&log_clone, &buf[..n]);
                    parser_clone.lock().process(&buf[..n]);
                }
                Err(_) => break,
            }
        }
        alive_clone.store(false, Ordering::SeqCst);
    });

    let name = if let Some(title) = title {
        title.to_string()
    } else if args.is_empty() {
        cmd.to_string()
    } else {
        format!("{} {}", cmd, args.join(" "))
    };

    Ok(Process {
        id: 0,
        project_id: 0,
        project_dir: String::new(),
        worktree_dir: None,
        host: ExecutionHost::Local,
        name,
        child: Some(child),
        master: Some(pair.master),
        master_writer: Some(writer),
        parser,
        alive,
        status: Arc::new(AtomicU8::new(status::STATUS_NOT_YET)),
        active_ms: Arc::new(AtomicU64::new(0)),
        cycle_start: Arc::new(Mutex::new(None)),
        has_unread: Arc::new(AtomicBool::new(false)),
        status_socket_path: None,
        shutdown_flag: None,
        listener_thread: None,
        kill_on_drop: false,
        name_shared: None,
        prev_screen: Arc::new(Mutex::new(None)),
        exit_code: Arc::new(Mutex::new(None)),
        exit_signal: Arc::new(Mutex::new(None)),
        log_buffer,
    })
}

pub struct StatusOptions {
    /// Local socket the in-process listener binds. For SSH processes this is
    /// also the local destination of the `-R` forward.
    pub local_socket: String,
}

pub enum Launch {
    Local {
        program: String,
        args: Vec<String>,
    },
    Ssh {
        target: SshTarget,
        remote_command: String,
        remote_status_socket: Option<String>,
    },
}

pub struct SpawnSpec {
    pub launch: Launch,
    pub title: Option<String>,
    pub rows: u16,
    pub cols: u16,
    /// Local working directory for the spawned client (ssh or the program).
    pub local_cwd: String,
    pub project_id: usize,
    /// Working directory on the execution host.
    pub project_dir: String,
    pub worktree_dir: Option<String>,
    pub status: Option<StatusOptions>,
    pub activity_dot_enabled: bool,
}

pub fn spawn_process(
    pty_system: &NativePtySystem,
    next_id: &mut usize,
    spec: SpawnSpec,
) -> std::io::Result<Process> {
    let id = *next_id;
    *next_id += 1;

    let host = match &spec.launch {
        Launch::Local { .. } => ExecutionHost::Local,
        Launch::Ssh { target, .. } => ExecutionHost::Ssh(target.clone()),
    };
    let name = spec.title.clone().unwrap_or_else(|| match &spec.launch {
        Launch::Local { program, args } if args.is_empty() => program.clone(),
        Launch::Local { program, args } => format!("{} {}", program, args.join(" ")),
        Launch::Ssh { target, .. } => format!("ssh {}", target.host),
    });

    let status_arc = Arc::new(AtomicU8::new(status::STATUS_NOT_YET));
    let active_ms = Arc::new(AtomicU64::new(0));
    let cycle_start = Arc::new(Mutex::new(None));
    let has_unread = Arc::new(AtomicBool::new(false));
    let name_shared = Arc::new(Mutex::new(name.clone()));

    // Bind the local listener before spawning ssh: an `-R` forward connects
    // to the local socket as soon as the SSH session is established.
    let mut listener = None;
    if let Some(status_opts) = &spec.status
        && let Ok(started) = status::start_status_listener(
            status_arc.clone(),
            active_ms.clone(),
            cycle_start.clone(),
            has_unread.clone(),
            spec.activity_dot_enabled,
            status_opts.local_socket.clone(),
            name_shared.clone(),
            spec.project_dir.clone(),
            host.clone(),
        )
    {
        listener = Some(started);
    }

    let mut forwards = Vec::new();
    if let Some(started) = &listener
        && let Launch::Ssh {
            remote_status_socket: Some(remote_socket),
            ..
        } = &spec.launch
    {
        forwards.push((remote_socket.clone(), started.socket_path.clone()));
    }

    let (program, args) = match &spec.launch {
        Launch::Local { program, args } => (program.clone(), args.clone()),
        Launch::Ssh {
            target,
            remote_command,
            ..
        } => (
            "ssh".to_string(),
            remote::ssh_argv(target, remote_command, &forwards, remote::ssh_suffix()),
        ),
    };

    let mut proc = match spawn_pty(
        pty_system,
        &program,
        &args,
        spec.title.as_deref(),
        spec.rows,
        spec.cols,
        &spec.local_cwd,
    ) {
        Ok(proc) => proc,
        Err(e) => {
            if let Some(listener) = listener {
                listener.stop();
            }
            return Err(e);
        }
    };

    proc.id = id;
    proc.project_id = spec.project_id;
    proc.project_dir = spec.project_dir;
    proc.worktree_dir = spec.worktree_dir;
    proc.host = host;
    proc.status = status_arc;
    proc.active_ms = active_ms;
    proc.cycle_start = cycle_start;
    proc.has_unread = has_unread;
    proc.name_shared = Some(name_shared);

    if let Some(listener) = listener {
        proc.status_socket_path = Some(listener.socket_path.clone());
        proc.shutdown_flag = Some(listener.shutdown);
        proc.listener_thread = Some(listener.handle);
    }

    Ok(proc)
}

pub fn resize_parsers(processes: &mut [Process], rows: u16, cols: u16) {
    for proc in processes.iter_mut() {
        resize_parser(&proc.parser, rows, cols);
        // Invalidate cached previous screen after resize to force full redraw
        *proc.prev_screen.lock() = None;
    }
}

/// Run `speck apply` when `Speck.toml` exists. Remote runs go through a
/// detached background thread: they must never block the UI or the status
/// listener on network I/O, and failures are best-effort.
pub fn run_speck_apply_if_present(host: &ExecutionHost, dir: &str) {
    match host {
        ExecutionHost::Local => {
            let speck_toml = std::path::Path::new(dir).join("Speck.toml");
            if speck_toml.exists() {
                // Off the caller's thread (the UI loop or a status
                // listener: `speck` can take seconds) and with its stdio
                // detached: the TUI owns the terminal in raw/alternate
                // screen mode, so any output would corrupt the display.
                let dir = dir.to_string();
                std::thread::spawn(move || {
                    let _ = std::process::Command::new("speck")
                        .arg("apply")
                        .current_dir(&dir)
                        .stdin(std::process::Stdio::null())
                        .stdout(std::process::Stdio::null())
                        .stderr(std::process::Stdio::null())
                        .status();
                });
            }
        }
        ExecutionHost::Ssh(target) => {
            let target = target.clone();
            let dir = dir.to_string();
            std::thread::spawn(move || {
                let command = format!(
                    "cd -- {} && test -f Speck.toml && speck apply",
                    remote::shell_quote(&dir)
                );
                let args = remote::ssh_probe_argv(&target, &command, remote::ssh_suffix());
                let _ = std::process::Command::new("ssh")
                    .args(args)
                    .stdin(std::process::Stdio::null())
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .status();
            });
        }
    }
}

/// Directories `speck apply` should run in for an agent: the project dir,
/// plus its worktree when that is a different directory.
pub fn speck_dirs(proc: &Process) -> Vec<String> {
    let mut dirs = vec![proc.project_dir.clone()];
    if let Some(wt) = proc.worktree_dir.as_deref()
        && wt != proc.project_dir
    {
        dirs.push(wt.to_string());
    }
    dirs
}

/// Run `speck apply` for every directory an agent may have touched.
pub fn run_speck_apply_for_process(proc: &Process) {
    for dir in speck_dirs(proc) {
        run_speck_apply_if_present(&proc.host, &dir);
    }
}

pub fn sync_statuses(processes: &mut [Process]) {
    for p in processes.iter_mut() {
        // Reap the exit status as soon as the child terminates, even while
        // its PTY reader thread is still draining output. `failed()` then
        // knows the exit code without waiting for EOF.
        poll_exit(p);
        if p.alive.load(Ordering::SeqCst) {
            continue;
        }
        // Read the status, credit the cycle and store DEAD while holding
        // the timer lock: the listener installs a new cycle under that same
        // lock, so this keeps a `start` or `state:working` from landing a
        // running timer on a process we have just marked dead, one that
        // every later sync skips while the panel counts up forever. The
        // guard is dropped before any hook run or notification below.
        let newly_dead = {
            let mut cycle = p.cycle_start.lock();
            let status = p.status.load(Ordering::SeqCst);
            // Anything that never reported `stop` still holds an open cycle;
            // credit it before freezing the timer so elapsed time isn't lost.
            // NOT_YET (never started) means "dead on arrival" -> [X].
            // BLOCKED means the agent died on its permission prompt: the
            // prompt died with it, so there is nothing left for the user to
            // answer and the panel must not stay at [?]. A git conflict
            // outlives the process (the worktree still needs resolving), so
            // it keeps its [!].
            let handled = status == status::STATUS_WORKING
                || status == status::STATUS_NOT_YET
                || status == status::STATUS_BLOCKED
                || status == status::STATUS_GIT_CONFLICT;
            if handled && let Some(start) = cycle.take() {
                let elapsed = start.elapsed();
                p.active_ms
                    .fetch_add(elapsed.as_millis() as u64, Ordering::SeqCst);
            }
            if handled && status != status::STATUS_GIT_CONFLICT {
                p.status.store(status::STATUS_DEAD, Ordering::SeqCst);
                true
            } else {
                false
            }
        };
        if !newly_dead {
            continue;
        }
        run_speck_apply_for_process(p);
        #[cfg(not(test))]
        {
            if failed(p) {
                let reason = exit_reason(p).unwrap_or_else(|| "failed".to_string());
                let _ = Notification::new()
                    .summary("Agent failed")
                    .body(&format!("{} {reason}", p.name))
                    .show();
            } else {
                let _ = Notification::new()
                    .summary("Agent died")
                    .body(&format!("{} has terminated unexpectedly", p.name))
                    .show();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::Ordering;

    fn make_test_process(alive: bool, status: u8, active_ms: u64, with_cycle: bool) -> Process {
        let cycle_start = if with_cycle {
            Some(
                std::time::Instant::now()
                    .checked_sub(std::time::Duration::from_millis(500))
                    .unwrap(),
            )
        } else {
            None
        };
        Process {
            id: 1,
            project_id: 1,
            project_dir: String::new(),
            worktree_dir: None,
            host: ExecutionHost::Local,
            name: "test [1]".into(),
            child: None,
            master: None,
            master_writer: None,
            parser: Arc::new(parking_lot::Mutex::new(vt100::Parser::new(1, 1, 0))),
            alive: Arc::new(AtomicBool::new(alive)),
            status: Arc::new(AtomicU8::new(status)),
            active_ms: Arc::new(AtomicU64::new(active_ms)),
            cycle_start: Arc::new(parking_lot::Mutex::new(cycle_start)),
            has_unread: Arc::new(AtomicBool::new(false)),
            status_socket_path: None,
            shutdown_flag: None,
            listener_thread: None,
            kill_on_drop: false,
            name_shared: None,
            prev_screen: Arc::new(parking_lot::Mutex::new(None)),
            exit_code: Arc::new(Mutex::new(None)),
            exit_signal: Arc::new(Mutex::new(None)),
            log_buffer: Arc::new(parking_lot::Mutex::new(Vec::new())),
        }
    }

    #[test]
    fn test_sync_statuses_alive_working_unchanged() {
        let mut p = make_test_process(true, status::STATUS_WORKING, 5000, true);
        sync_statuses(std::slice::from_mut(&mut p));
    }

    #[test]
    fn test_sync_statuses_dead_marks_dead_and_credits_time() {
        let mut p = make_test_process(false, status::STATUS_WORKING, 5000, true);
        sync_statuses(std::slice::from_mut(&mut p));
        assert_eq!(p.status.load(Ordering::SeqCst), status::STATUS_DEAD);
        assert!(p.active_ms.load(Ordering::SeqCst) >= 5000);
        assert!(p.cycle_start.lock().is_none());
    }

    #[test]
    fn test_sync_statuses_dead_no_cycle_still_marks_dead() {
        let mut p = make_test_process(false, status::STATUS_WORKING, 5000, false);
        sync_statuses(std::slice::from_mut(&mut p));
        assert_eq!(p.status.load(Ordering::SeqCst), status::STATUS_DEAD);
        assert_eq!(p.active_ms.load(Ordering::SeqCst), 5000);
    }

    #[test]
    fn test_sync_statuses_already_finished_unchanged() {
        let mut p = make_test_process(false, status::STATUS_FINISHED, 10000, false);
        sync_statuses(std::slice::from_mut(&mut p));
        assert_eq!(p.status.load(Ordering::SeqCst), status::STATUS_FINISHED);
        assert_eq!(p.active_ms.load(Ordering::SeqCst), 10000);
    }

    #[test]
    fn test_sync_statuses_not_yet_alive_unchanged() {
        let mut p = make_test_process(true, status::STATUS_NOT_YET, 0, false);
        sync_statuses(std::slice::from_mut(&mut p));
        assert_eq!(p.status.load(Ordering::SeqCst), status::STATUS_NOT_YET);
    }

    #[test]
    fn test_sync_statuses_git_conflict_preserved() {
        let mut p = make_test_process(false, status::STATUS_GIT_CONFLICT, 10000, false);
        sync_statuses(std::slice::from_mut(&mut p));
        assert_eq!(p.status.load(Ordering::SeqCst), status::STATUS_GIT_CONFLICT);
        assert_eq!(p.active_ms.load(Ordering::SeqCst), 10000);
        assert!(p.cycle_start.lock().is_none());
    }

    #[test]
    fn test_sync_statuses_blocked_alive_unchanged() {
        let mut p = make_test_process(true, status::STATUS_BLOCKED, 5000, false);
        sync_statuses(std::slice::from_mut(&mut p));
        assert_eq!(p.status.load(Ordering::SeqCst), status::STATUS_BLOCKED);
    }

    #[test]
    fn test_sync_statuses_blocked_dead_marks_dead() {
        let mut p = make_test_process(false, status::STATUS_BLOCKED, 10000, false);
        sync_statuses(std::slice::from_mut(&mut p));
        assert_eq!(p.status.load(Ordering::SeqCst), status::STATUS_DEAD);
        assert_eq!(p.active_ms.load(Ordering::SeqCst), 10000);
        assert!(p.cycle_start.lock().is_none());
    }

    #[test]
    fn test_resize_parsers_clears_prev_screen() {
        // Use a reasonably sized parser to avoid vt100 overflow on tiny 1x1 grids
        let p = {
            let mut base = make_test_process(true, status::STATUS_WORKING, 0, false);
            // Replace 1x1 parser with 10x20 for realistic content
            base.parser = Arc::new(parking_lot::Mutex::new(vt100::Parser::new(10, 20, 0)));
            base
        };
        // Fill parser with content and set prev_screen
        {
            let mut parser = p.parser.lock();
            parser.process(b"hello world");
        }
        let screen = p.parser.lock().screen().clone();
        *p.prev_screen.lock() = Some(screen);
        assert!(p.prev_screen.lock().is_some());
        let mut processes = vec![p];
        resize_parsers(&mut processes, 30, 100);
        assert!(processes[0].prev_screen.lock().is_none());
        let (rows, cols) = processes[0].parser.lock().screen().size();
        assert_eq!((rows, cols), (30, 100));
    }

    #[test]
    fn test_resize_parsers_zero_defaults() {
        let p = make_test_process(true, status::STATUS_NOT_YET, 0, false);
        let mut processes = vec![p];
        resize_parsers(&mut processes, 0, 0);
        let (rows, cols) = processes[0].parser.lock().screen().size();
        assert_eq!((rows, cols), (24, 80));
        assert!(processes[0].prev_screen.lock().is_none());
    }

    #[test]
    fn test_resize_parsers_preserves_visible_content() {
        let p = make_test_process(true, status::STATUS_NOT_YET, 0, false);
        // Give parser a larger initial size
        {
            let mut parser = p.parser.lock();
            *parser = vt100::Parser::new(10, 20, 0);
            parser.process(b"test content");
        }
        let _before = p.parser.lock().screen().contents();
        let mut processes = vec![p];
        resize_parsers(&mut processes, 10, 20);
        let after = processes[0].parser.lock().screen().contents();
        assert!(after.contains("test content") || after.contains("test"));
        // Ensure scrollback preserved
        assert!(processes[0].parser.lock().screen().size() == (10, 20));
    }

    #[test]
    fn test_prev_screen_initially_none() {
        let p = make_test_process(true, status::STATUS_NOT_YET, 0, false);
        assert!(p.prev_screen.lock().is_none());
    }

    #[test]
    fn test_check_tty_alive_tty_dead_removes() {
        let p = make_test_process(false, status::STATUS_WORKING, 0, false);
        let pid = p.id;
        let mut processes = vec![p];
        let mode = crate::Mode::Tty { process_id: pid };
        let result = check_tty_alive(&mode, &mut processes);
        assert_eq!(result, Some(0));
        assert!(processes.is_empty());
    }

    #[test]
    fn test_check_tty_alive_tty_alive_noop() {
        let p = make_test_process(true, status::STATUS_WORKING, 0, false);
        let pid = p.id;
        let mut processes = vec![p];
        let mode = crate::Mode::Tty { process_id: pid };
        let result = check_tty_alive(&mode, &mut processes);
        assert_eq!(result, None);
        assert_eq!(processes.len(), 1);
    }

    #[test]
    fn test_check_tty_alive_tty_not_found() {
        let p = make_test_process(true, status::STATUS_NOT_YET, 0, false);
        let mut processes = vec![p];
        let mode = crate::Mode::Tty { process_id: 999 };
        let result = check_tty_alive(&mode, &mut processes);
        assert_eq!(result, Some(0));
        // Should retain existing process since pid not found? Actually code retains only p.id != 999, so keeps p
        assert_eq!(processes.len(), 1);
    }

    #[test]
    fn test_check_tty_alive_temptty_dead() {
        let proc = make_test_process(false, status::STATUS_NOT_YET, 0, false);
        proc.alive.store(false, Ordering::SeqCst);
        let mode = crate::Mode::TempTty {
            process: Box::new(proc),
            previous_selected: 3,
        };
        let mut processes = vec![];
        let result = check_tty_alive(&mode, &mut processes);
        assert_eq!(result, Some(3));
    }

    #[test]
    fn test_check_tty_alive_temptty_alive() {
        let proc = make_test_process(true, status::STATUS_NOT_YET, 0, false);
        proc.alive.store(true, Ordering::SeqCst);
        let mode = crate::Mode::TempTty {
            process: Box::new(proc),
            previous_selected: 2,
        };
        let mut processes = vec![];
        let result = check_tty_alive(&mode, &mut processes);
        assert_eq!(result, None);
    }

    #[test]
    fn test_check_tty_alive_normal_is_none() {
        let mode = crate::Mode::Normal { selected: 0 };
        let mut processes = vec![];
        let result = check_tty_alive(&mode, &mut processes);
        assert_eq!(result, None);
    }

    #[test]
    fn test_parser_processes_ansi_and_diff_logic() {
        let mut parser = vt100::Parser::new(5, 20, 0);
        parser.process(b"hello");
        let screen1 = parser.screen().clone();
        let bytes1 = screen1.state_formatted();
        assert!(!bytes1.is_empty());
        // Store as prev
        let prev: Option<vt100::Screen> = Some(screen1.clone());
        parser.process(b" world");
        let screen2 = parser.screen().clone();
        let diff = screen2.state_diff(prev.as_ref().unwrap());
        assert!(!diff.is_empty());
        // Diff should be smaller than full
        let full = screen2.state_formatted();
        assert!(diff.len() < full.len());
        // Same screen diff should be empty
        let diff2 = screen2.state_diff(&screen2);
        assert!(diff2.is_empty());
        // Different size forces full redraw
        let mut parser2 = vt100::Parser::new(10, 30, 0);
        parser2.process(b"hello");
        let screen3 = parser2.screen().clone();
        assert_ne!(screen2.size(), screen3.size());
    }

    #[test]
    fn test_vt100_contents_and_state() {
        let mut parser = vt100::Parser::new(3, 10, 0);
        parser.process(b"\x1b[31mred\x1b[0m");
        let screen = parser.screen();
        assert!(screen.contents().contains("red"));
        let formatted = screen.contents_formatted();
        // Should contain color escape or at least content
        assert!(formatted.windows(3).any(|w| w == b"red"));
        let state = screen.state_formatted();
        assert!(!state.is_empty());
    }

    #[test]
    fn test_failed_none_when_running() {
        let p = make_test_process(true, status::STATUS_WORKING, 0, false);
        assert!(!failed(&p));
        assert!(exit_reason(&p).is_none());
    }

    #[test]
    fn test_failed_nonzero_exit_code() {
        let p = make_test_process(false, status::STATUS_DEAD, 0, false);
        *p.exit_code.lock() = Some(1);
        assert!(failed(&p));
        assert_eq!(exit_reason(&p).as_deref(), Some("exit code 1"));
    }

    #[test]
    fn test_failed_zero_exit_code_is_clean() {
        let p = make_test_process(false, status::STATUS_FINISHED, 0, false);
        *p.exit_code.lock() = Some(0);
        assert!(!failed(&p));
        assert_eq!(exit_reason(&p).as_deref(), Some("exit code 0"));
    }

    #[test]
    fn test_failed_signal() {
        let p = make_test_process(false, status::STATUS_DEAD, 0, false);
        *p.exit_signal.lock() = Some("SIGKILL".to_string());
        assert!(failed(&p));
        assert_eq!(exit_reason(&p).as_deref(), Some("killed by SIGKILL"));
    }

    #[test]
    fn test_check_tty_alive_failed_kept_for_inspection() {
        let p = make_test_process(false, status::STATUS_DEAD, 0, false);
        *p.exit_code.lock() = Some(2);
        let pid = p.id;
        let mut processes = vec![p];
        let mode = crate::Mode::Tty { process_id: pid };
        let result = check_tty_alive(&mode, &mut processes);
        // Failed agent stays in the list *and* in its TTY so its final
        // screen can be inspected ("Enter: full log"); Esc leaves.
        assert_eq!(result, None);
        assert_eq!(processes.len(), 1);
        assert!(failed(&processes[0]));
    }

    #[test]
    fn test_push_log_caps_at_64k() {
        let log = parking_lot::Mutex::new(Vec::new());
        push_log(&log, &vec![b'x'; LOG_BUFFER_CAP + 100]);
        assert_eq!(log.lock().len(), LOG_BUFFER_CAP);
        push_log(&log, b"tail");
        assert_eq!(log.lock().len(), LOG_BUFFER_CAP);
        assert!(log.lock().ends_with(b"tail"));
    }

    #[test]
    fn test_log_tail_lines_strips_ansi_and_takes_tail() {
        let mut raw = Vec::new();
        for i in 0..10 {
            raw.extend_from_slice(format!("\x1b[31mline{i}\x1b[0m\r\n").as_bytes());
        }
        let tail = log_tail_lines(&raw, 24, 80, 3);
        assert_eq!(tail, vec!["line7", "line8", "line9"]);
    }

    #[test]
    fn test_log_tail_lines_empty() {
        assert!(log_tail_lines(&[], 24, 80, 6).is_empty());
        assert!(log_tail_lines(b"hi", 24, 80, 0).is_empty());
    }

    #[test]
    fn test_mark_seen_clears_unread() {
        let p = make_test_process(true, status::STATUS_FINISHED, 0, false);
        p.has_unread.store(true, Ordering::SeqCst);
        p.mark_seen();
        assert!(!p.has_unread.load(Ordering::SeqCst));
    }

    #[test]
    fn test_mark_tty_seen_clears_viewed_process_only() {
        let p1 = make_test_process(true, status::STATUS_FINISHED, 0, false);
        let mut p2_mut = make_test_process(true, status::STATUS_FINISHED, 0, false);
        p2_mut.id = 2;
        let p2 = p2_mut;
        p1.has_unread.store(true, Ordering::SeqCst);
        p2.has_unread.store(true, Ordering::SeqCst);
        let processes = vec![p1, p2];
        mark_tty_seen(&crate::Mode::Tty { process_id: 1 }, &processes);
        assert!(!processes[0].has_unread.load(Ordering::SeqCst));
        assert!(processes[1].has_unread.load(Ordering::SeqCst));
    }

    #[test]
    fn test_mark_tty_seen_noop_outside_tty() {
        let p = make_test_process(true, status::STATUS_FINISHED, 0, false);
        p.has_unread.store(true, Ordering::SeqCst);
        let processes = vec![p];
        mark_tty_seen(&crate::Mode::Normal { selected: 0 }, &processes);
        assert!(processes[0].has_unread.load(Ordering::SeqCst));
    }

    fn wait_until(what: &str, cond: impl Fn() -> bool) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while !cond() {
            assert!(std::time::Instant::now() < deadline, "timed out: {what}");
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }

    fn spawn_sh(script: &str) -> Process {
        spawn_pty(
            &NativePtySystem::default(),
            "sh",
            &["-c".to_string(), script.to_string()],
            None,
            24,
            80,
            "/",
        )
        .expect("spawn sh")
    }

    #[test]
    fn test_effective_dir_prefers_worktree() {
        let mut p = make_test_process(true, status::STATUS_NOT_YET, 0, false);
        p.project_dir = "/proj".into();
        assert_eq!(p.effective_dir(), "/proj");
        p.worktree_dir = Some("/wt".into());
        assert_eq!(p.effective_dir(), "/wt");
    }

    #[test]
    fn test_speck_dirs() {
        let mut p = make_test_process(true, status::STATUS_NOT_YET, 0, false);
        p.project_dir = "/proj".into();
        assert_eq!(speck_dirs(&p), vec!["/proj"]);
        p.worktree_dir = Some("/proj".into());
        assert_eq!(speck_dirs(&p), vec!["/proj"]);
        p.worktree_dir = Some("/wt".into());
        assert_eq!(speck_dirs(&p), vec!["/proj", "/wt"]);
    }

    #[test]
    fn test_run_speck_apply_without_speck_toml_is_noop() {
        // Must return immediately and never block the caller.
        let start = std::time::Instant::now();
        run_speck_apply_if_present(&ExecutionHost::Local, "/definitely/missing/dir");
        assert!(start.elapsed() < std::time::Duration::from_secs(1));
    }

    #[test]
    fn test_push_log_small_appends_and_exact_cap() {
        let log = parking_lot::Mutex::new(Vec::new());
        push_log(&log, b"ab");
        push_log(&log, b"cd");
        assert_eq!(*log.lock(), b"abcd");
        push_log(&log, &vec![b'y'; LOG_BUFFER_CAP]);
        assert_eq!(log.lock().len(), LOG_BUFFER_CAP);
        assert!(log.lock().iter().all(|b| *b == b'y'));
        // Overflow drops the oldest bytes first.
        let log = parking_lot::Mutex::new(vec![b'a'; LOG_BUFFER_CAP - 1]);
        push_log(&log, b"XYZ");
        let l = log.lock();
        assert_eq!(l.len(), LOG_BUFFER_CAP);
        assert!(l.ends_with(b"aXYZ"));
    }

    #[test]
    fn test_log_tail_lines_skips_blank_and_handles_tiny_geometry() {
        let tail = log_tail_lines(b"a\r\n\r\n   \r\nb\r\n", 24, 80, 10);
        assert_eq!(tail, vec!["a", "b"]);
        // 0x0 geometry is clamped instead of panicking.
        let tail = log_tail_lines(b"xyz", 0, 0, 3);
        assert!(!tail.is_empty());
        // Fewer lines than requested.
        assert_eq!(log_tail_lines(b"only\r\n", 24, 80, 6), vec!["only"]);
    }

    #[test]
    fn test_log_tail_lines_ellipsises_long_lines() {
        let raw = "x".repeat(25);
        // One logical (wrapped) line wider than the pane: ellipsised.
        let tail = log_tail_lines(raw.as_bytes(), 5, 10, 6);
        assert_eq!(tail, vec![format!("{}…", "x".repeat(9))]);
        assert!(tail.iter().all(|l| l.chars().count() <= 10));
        // Exactly the width: untouched.
        let tail = log_tail_lines("y".repeat(10).as_bytes(), 5, 10, 6);
        assert_eq!(tail, vec!["y".repeat(10)]);
    }

    #[test]
    fn test_exit_reason_signal_wins_over_code() {
        let p = make_test_process(false, status::STATUS_DEAD, 0, false);
        *p.exit_code.lock() = Some(1);
        *p.exit_signal.lock() = Some("SIGTERM".into());
        assert_eq!(exit_reason(&p).as_deref(), Some("killed by SIGTERM"));
    }

    #[test]
    fn test_check_tty_alive_clean_exit_with_worktree_is_pruned() {
        let mut p = make_test_process(false, status::STATUS_FINISHED, 0, false);
        *p.exit_code.lock() = Some(0);
        p.worktree_dir = Some("/nonexistent/wt".into());
        let pid = p.id;
        let mut processes = vec![p];
        let mode = crate::Mode::Tty { process_id: pid };
        assert_eq!(check_tty_alive(&mode, &mut processes), Some(0));
        assert!(processes.is_empty());
    }

    #[test]
    fn test_check_tty_alive_failed_agent_stays_viewable_every_tick() {
        let p = make_test_process(false, status::STATUS_DEAD, 0, false);
        *p.exit_signal.lock() = Some("SIGKILL".into());
        let pid = p.id;
        let mut processes = vec![p];
        let mode = crate::Mode::Tty { process_id: pid };
        for _ in 0..3 {
            assert_eq!(check_tty_alive(&mode, &mut processes), None);
        }
        assert_eq!(processes.len(), 1);
    }

    #[test]
    fn test_check_tty_alive_only_affects_viewed_process() {
        let mut dead = make_test_process(false, status::STATUS_WORKING, 0, false);
        dead.id = 2;
        let alive = make_test_process(true, status::STATUS_WORKING, 0, false);
        let mut processes = vec![alive, dead];
        let mode = crate::Mode::Tty { process_id: 1 };
        assert_eq!(check_tty_alive(&mode, &mut processes), None);
        assert_eq!(processes.len(), 2);
    }

    #[test]
    fn test_sync_statuses_mixed_batch() {
        let mut a = make_test_process(false, status::STATUS_WORKING, 0, true);
        a.id = 1;
        let mut b = make_test_process(true, status::STATUS_WORKING, 0, true);
        b.id = 2;
        let mut c = make_test_process(false, status::STATUS_NOT_YET, 0, false);
        c.id = 3;
        let mut d = make_test_process(false, status::STATUS_DEAD, 7, false);
        d.id = 4;
        let mut procs = vec![a, b, c, d];
        sync_statuses(&mut procs);
        let st: Vec<u8> = procs
            .iter()
            .map(|p| p.status.load(Ordering::SeqCst))
            .collect();
        assert_eq!(
            st,
            vec![
                status::STATUS_DEAD,
                status::STATUS_WORKING,
                status::STATUS_DEAD,
                status::STATUS_DEAD
            ]
        );
        assert!(procs[0].active_ms.load(Ordering::SeqCst) >= 500);
        assert!(
            procs[1].cycle_start.lock().is_some(),
            "alive keeps its timer"
        );
        assert_eq!(procs[3].active_ms.load(Ordering::SeqCst), 7);
        // Idempotent: a second pass changes nothing.
        let before = procs[0].active_ms.load(Ordering::SeqCst);
        sync_statuses(&mut procs);
        assert_eq!(procs[0].active_ms.load(Ordering::SeqCst), before);
    }

    #[test]
    fn test_spawn_pty_captures_output_and_clean_exit() {
        let mut p = spawn_sh("printf 'hello-pty'");
        assert_eq!(p.name, "sh -c printf 'hello-pty'");
        let alive = p.alive.clone();
        wait_until("child to exit", || !alive.load(Ordering::SeqCst));
        poll_exit_bounded(&mut p, std::time::Duration::from_secs(5));
        assert_eq!(*p.exit_code.lock(), Some(0));
        assert!(!failed(&p));
        assert!(p.parser.lock().screen().contents().contains("hello-pty"));
        assert!(p.log_buffer.lock().windows(9).any(|w| w == b"hello-pty"));
    }

    #[test]
    fn test_spawn_pty_nonzero_exit_is_failed_and_marked_dead() {
        let mut p = spawn_sh("echo boom; exit 3");
        let alive = p.alive.clone();
        wait_until("child to exit", || !alive.load(Ordering::SeqCst));
        poll_exit_bounded(&mut p, std::time::Duration::from_secs(5));
        assert!(failed(&p));
        assert_eq!(exit_reason(&p).as_deref(), Some("exit code 3"));
        sync_statuses(std::slice::from_mut(&mut p));
        assert_eq!(p.status.load(Ordering::SeqCst), status::STATUS_DEAD);
        let tail = log_tail_lines(&p.log_buffer.lock(), 24, 80, LOG_TAIL_LINES);
        assert_eq!(tail, vec!["boom"]);
    }

    #[test]
    fn test_spawn_pty_title_and_cwd() {
        let dir = std::env::temp_dir()
            .canonicalize()
            .unwrap()
            .to_string_lossy()
            .to_string();
        let p = spawn_pty(
            &NativePtySystem::default(),
            "pwd",
            &[],
            Some("custom"),
            0, // clamped
            0,
            &dir,
        )
        .unwrap();
        assert_eq!(p.name, "custom");
        let alive = p.alive.clone();
        wait_until("pwd to exit", || !alive.load(Ordering::SeqCst));
        // 0x0 means "unknown": the classic default, never a 1-row grid.
        assert_eq!(p.parser.lock().screen().size(), (24, 80));
        let log = String::from_utf8_lossy(&p.log_buffer.lock()).to_string();
        assert!(log.contains(&dir), "{log:?} should contain {dir}");
    }

    #[test]
    fn test_spawn_pty_missing_program_errors() {
        let res = spawn_pty(
            &NativePtySystem::default(),
            "/definitely/not/a/program",
            &[],
            None,
            24,
            80,
            "/",
        );
        assert!(res.is_err());
    }

    #[test]
    fn test_drop_kills_running_child_promptly() {
        let p = spawn_sh("sleep 100");
        let alive = p.alive.clone();
        let start = std::time::Instant::now();
        drop(p);
        assert!(start.elapsed() < std::time::Duration::from_secs(3));
        wait_until("reader to see EOF", || !alive.load(Ordering::SeqCst));
    }

    #[test]
    fn test_keys_reach_the_child() {
        let mut p = spawn_sh("read line; echo got:$line");
        let w = p.master_writer.as_mut().unwrap();
        w.write_all(b"ping\r").unwrap();
        w.flush().unwrap();
        let parser = p.parser.clone();
        wait_until("echo back", || {
            parser.lock().screen().contents().contains("got:ping")
        });
    }

    fn socket_path(tag: &str) -> String {
        std::env::temp_dir()
            .join(format!("multistack-proc-{}-{tag}.sock", std::process::id()))
            .to_string_lossy()
            .to_string()
    }

    #[test]
    fn test_spawn_process_assigns_ids_and_owns_listener_socket() {
        let sock = socket_path("owned");
        let mut next_id = 7;
        let spec = SpawnSpec {
            launch: Launch::Local {
                program: "sleep".into(),
                args: vec!["100".into()],
            },
            title: None,
            rows: 24,
            cols: 80,
            local_cwd: "/".into(),
            project_id: 3,
            project_dir: "/proj".into(),
            worktree_dir: Some("/wt".into()),
            status: Some(StatusOptions {
                local_socket: sock.clone(),
            }),
            activity_dot_enabled: true,
        };
        let p = spawn_process(&NativePtySystem::default(), &mut next_id, spec).unwrap();
        assert_eq!(p.id, 7);
        assert_eq!(next_id, 8);
        assert_eq!(p.project_id, 3);
        assert_eq!(p.project_dir, "/proj");
        assert_eq!(p.worktree_dir.as_deref(), Some("/wt"));
        assert_eq!(p.name, "sleep 100");
        assert_eq!(p.status_socket_path.as_deref(), Some(sock.as_str()));
        assert_eq!(*p.name_shared.as_ref().unwrap().lock(), "sleep 100");
        assert!(std::path::Path::new(&sock).exists());
        // The listener updates the very atomics the Process exposes.
        {
            use std::io::Write as _;
            let mut s = std::os::unix::net::UnixStream::connect(&sock).unwrap();
            s.write_all(b"start\n").unwrap();
        }
        let status = p.status.clone();
        wait_until("start to land", || {
            status.load(Ordering::SeqCst) == status::STATUS_WORKING
        });
        drop(p);
        assert!(!std::path::Path::new(&sock).exists(), "drop unlinks socket");
    }

    #[test]
    fn test_spawn_process_failure_cleans_up_listener() {
        let sock = socket_path("fail");
        let mut next_id = 1;
        let spec = SpawnSpec {
            launch: Launch::Local {
                program: "/definitely/not/a/program".into(),
                args: vec![],
            },
            title: Some("t".into()),
            rows: 24,
            cols: 80,
            local_cwd: "/".into(),
            project_id: 1,
            project_dir: "/".into(),
            worktree_dir: None,
            status: Some(StatusOptions {
                local_socket: sock.clone(),
            }),
            activity_dot_enabled: true,
        };
        assert!(spawn_process(&NativePtySystem::default(), &mut next_id, spec).is_err());
        assert!(!std::path::Path::new(&sock).exists());
        // The id is consumed even on failure (ids are never reused).
        assert_eq!(next_id, 2);
    }

    #[test]
    fn test_spawn_process_default_names() {
        let mut next_id = 1;
        let mk = |launch| SpawnSpec {
            launch,
            title: None,
            rows: 24,
            cols: 80,
            local_cwd: "/".into(),
            project_id: 1,
            project_dir: "/".into(),
            worktree_dir: None,
            status: None,
            activity_dot_enabled: false,
        };
        let p = spawn_process(
            &NativePtySystem::default(),
            &mut next_id,
            mk(Launch::Local {
                program: "true".into(),
                args: vec![],
            }),
        )
        .unwrap();
        assert_eq!(p.name, "true");
        assert!(p.status_socket_path.is_none());
        assert!(p.listener_thread.is_none());
    }

    #[test]
    fn test_screen_size_clamps() {
        assert_eq!(screen_size(0, 0), (24, 80));
        assert_eq!(screen_size(1, 1), (MIN_SCREEN_ROWS, 1));
        assert_eq!(screen_size(1, 0), (MIN_SCREEN_ROWS, 80));
        assert_eq!(screen_size(50, 200), (50, 200));
    }

    #[test]
    fn test_tiny_screens_survive_wrapping_output() {
        // The vt100 underflow this pins: a 1-row grid panicked on the first
        // line that had to scroll.
        for (rows, cols) in [(1u16, 1u16), (1, 2), (1, 80), (2, 1)] {
            let (r, c) = screen_size(rows, cols);
            let mut parser = vt100::Parser::new(r, c, 0);
            parser.process(b"/tmp/some/long/path\r\nmore\r\n");
            let _ = parser.screen().contents_formatted();
            let _ = log_tail_lines(b"xyz long line\r\n", rows, cols, 3);
        }
    }

    #[test]
    fn test_resize_parsers_to_one_row_does_not_panic_on_output() {
        let p = make_test_process(true, status::STATUS_NOT_YET, 0, false);
        let mut processes = vec![p];
        resize_parsers(&mut processes, 1, 5);
        assert_eq!(
            processes[0].parser.lock().screen().size(),
            (MIN_SCREEN_ROWS, 5)
        );
        processes[0]
            .parser
            .lock()
            .process(b"wrapping text\r\nmore\r\n");
    }

    #[test]
    fn test_spawn_pty_with_one_row_keeps_reader_alive_until_eof() {
        let p = spawn_pty(
            &NativePtySystem::default(),
            "sh",
            &["-c".into(), "echo a long line that wraps; echo two".into()],
            None,
            1,
            4,
            "/",
        )
        .unwrap();
        let alive = p.alive.clone();
        wait_until("reader thread to report EOF", || {
            !alive.load(Ordering::SeqCst)
        });
    }
}
