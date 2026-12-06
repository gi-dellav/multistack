use std::io::Read;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use crossterm::event::{Event, KeyCode, KeyEventKind, KeyModifiers};
use portable_pty::{NativePtySystem, PtySize};
use ratatui_explorer_multistack::{FileExplorerBuilder, Theme};

use crate::Mode;
use crate::persistence::save_projects;
use crate::process::{
    Launch, Process, SpawnSpec, StatusOptions, resize_parser, resize_parsers,
    run_speck_apply_for_process, run_speck_apply_if_present, screen_size, spawn_process, spawn_pty,
    speck_dirs,
};
use crate::project::{ListEntry, Project, is_agent, resolve_project};
use crate::remote::{self, ProjectTarget};

#[allow(clippy::too_many_arguments)]
pub fn process_event(
    mode: &mut Mode,
    projects: &mut Vec<Project>,
    next_project_id: &mut usize,
    processes: &mut Vec<Process>,
    next_id: &mut usize,
    pty_system: &NativePtySystem,
    event: Event,
    term_rows: &mut u16,
    term_cols: &mut u16,
    entries: &[ListEntry],
    dont_save: bool,
    no_worktree: bool,
    activity_dot_enabled: bool,
    confirm_quit: bool,
    show_help: &mut bool,
    help_page: &mut crate::ui::HelpPage,
    help_scroll: &mut u16,
) -> std::io::Result<bool> {
    match event {
        Event::Resize(w, h) => {
            *term_cols = w;
            *term_rows = h;
            // The child must see the same (clamped) geometry as the parser
            // that renders it, or its full-screen layout is cut off.
            let (rows, cols) = screen_size(h, w);
            let size = PtySize {
                rows,
                cols,
                pixel_width: 0,
                pixel_height: 0,
            };
            for proc in processes.iter_mut() {
                if let Some(ref master) = proc.master {
                    let _ = master.resize(size);
                }
            }
            resize_parsers(processes, h, w);
            // Also resize TempTty if active (its process is stored inside Mode)
            if let Mode::TempTty { process, .. } = mode {
                if let Some(ref master) = process.master {
                    let _ = master.resize(size);
                }
                resize_parser(&process.parser, h, w);
                *process.prev_screen.lock() = None;
            }
        }
        Event::Key(key) if key.kind != KeyEventKind::Release => {
            return process_key(
                mode,
                projects,
                next_project_id,
                processes,
                next_id,
                pty_system,
                key,
                *term_rows,
                *term_cols,
                entries,
                dont_save,
                no_worktree,
                activity_dot_enabled,
                confirm_quit,
                show_help,
                help_page,
                help_scroll,
            );
        }
        Event::Paste(text) => {
            match mode {
                Mode::Tty { process_id } => {
                    let pid = *process_id;
                    if let Some(proc) = processes.iter_mut().find(|p| p.id == pid) {
                        write_paste(proc, &text);
                    }
                }
                Mode::TempTty { process, .. } => {
                    write_paste(process, &text);
                }
                Mode::Prompt { input, .. } => {
                    // Filter out control characters (newlines, tabs, escape
                    // sequences) that could trigger unintended actions;
                    // keep printable pasted text for prompt input.
                    input.push_str(&printable(&text));
                }
                Mode::DirPicker { explorer, .. } => {
                    if let Some(current) = explorer.search_query().cloned() {
                        let filtered = printable(&text);
                        let _ = explorer.set_search_query(Some(format!("{}{}", current, filtered)));
                    }
                }
                _ => {}
            }
        }
        _ => {}
    }
    Ok(false)
}

/// `text` without control characters (single-line prompt input).
fn printable(text: &str) -> String {
    text.chars().filter(|c| !c.is_control()).collect()
}

/// Bytes to send a child for a paste. When the child enabled bracketed
/// paste (`ESC[?2004h`, as every line editor / agent prompt does), the text
/// must be framed by `ESC[200~ ... ESC[201~`: unframed, each pasted newline
/// is an Enter and a multi-line paste submits line by line. An end marker
/// inside the pasted text would let it break out of the frame, so strip it.
fn paste_bytes(text: &str, bracketed: bool) -> Vec<u8> {
    if !bracketed {
        return text.as_bytes().to_vec();
    }
    let body = text.replace("\x1b[201~", "");
    let mut out = Vec::with_capacity(body.len() + 12);
    out.extend_from_slice(b"\x1b[200~");
    out.extend_from_slice(body.as_bytes());
    out.extend_from_slice(b"\x1b[201~");
    out
}

fn write_paste(proc: &mut Process, text: &str) {
    let bracketed = proc.parser.lock().screen().bracketed_paste();
    if let Some(ref mut writer) = proc.master_writer {
        let _ = writer.write_all(&paste_bytes(text, bracketed));
        let _ = writer.flush();
    }
}

/// Encode a key for a child, honouring its application-cursor mode.
fn key_bytes_for(proc: &Process, key: &crossterm::event::KeyEvent) -> Vec<u8> {
    let app_cursor = proc.parser.lock().screen().application_cursor();
    key_to_bytes_mode(key, app_cursor)
}

fn find_project_target(projects: &[Project], project_id: usize) -> Option<&ProjectTarget> {
    projects
        .iter()
        .find(|p| p.id == project_id)
        .map(|p| &p.target)
}

fn local_working_directory() -> String {
    std::env::current_dir()
        .map(|p| p.to_string_lossy().to_string())
        .unwrap_or_else(|_| ".".to_string())
}

enum SpawnMode {
    Worktree(String),
    Parallel,
    Bare,
}

#[allow(clippy::too_many_arguments)]
fn spawn_zerostack(
    pty_system: &NativePtySystem,
    next_id: &mut usize,
    processes: &mut Vec<Process>,
    project_id: usize,
    target: &ProjectTarget,
    title: Option<&str>,
    mode: SpawnMode,
    term_rows: u16,
    term_cols: u16,
    selected: &mut usize,
    activity_dot_enabled: bool,
) {
    let id = *next_id;
    let mut rand_bytes = [0u8; 4];
    let _ = std::fs::File::open("/dev/urandom").and_then(|mut f| f.read_exact(&mut rand_bytes));
    let rand_suffix = format!("{:08x}", u32::from_le_bytes(rand_bytes));
    let local_socket = format!("/tmp/multistack-l-{}-{}.sock", id, rand_suffix);
    let remote_socket = target
        .is_remote()
        .then(|| format!("/tmp/multistack-r-{}-{}.sock", id, rand_suffix));
    let status_socket = remote_socket.as_deref().unwrap_or(&local_socket);
    let args: Vec<String> = match &mode {
        SpawnMode::Worktree(wt) => vec![
            "--worktree".into(),
            wt.clone(),
            "--wt-auto-merge".into(),
            "--disable-lazygit".into(),
            "--status-socket".into(),
            status_socket.to_string(),
        ],
        SpawnMode::Parallel => vec![
            "--parallel".into(),
            "--wt-auto-merge".into(),
            "--disable-lazygit".into(),
            "--status-socket".into(),
            status_socket.to_string(),
        ],
        SpawnMode::Bare => vec![
            "--disable-lazygit".into(),
            "--status-socket".into(),
            status_socket.to_string(),
        ],
    };
    let worktree_dir = match &mode {
        SpawnMode::Worktree(wt_name) => Some(remote::sibling_dir(target.dir(), wt_name)),
        _ => None,
    };
    let display_title = title
        .map(str::to_string)
        .unwrap_or_else(|| format!("zerostack {}", args.join(" ")));
    let launch = match target.ssh_target() {
        None => Launch::Local {
            program: "zerostack".to_string(),
            args,
        },
        Some(host) => Launch::Ssh {
            target: host.clone(),
            remote_command: remote::remote_command(target.dir(), "zerostack", &args),
            remote_status_socket: remote_socket.clone(),
        },
    };
    let local_cwd = if target.is_remote() {
        local_working_directory()
    } else {
        target.dir().to_string()
    };
    let spec = SpawnSpec {
        launch,
        title: Some(display_title),
        rows: term_rows,
        cols: term_cols,
        local_cwd,
        project_id,
        project_dir: target.dir().to_string(),
        worktree_dir,
        status: Some(StatusOptions { local_socket }),
        activity_dot_enabled,
    };
    match spawn_process(pty_system, next_id, spec) {
        Ok(proc) => {
            if processes.is_empty() {
                *selected = 0;
            }
            processes.push(proc);
        }
        Err(e) => {
            let _ = notify_rust::Notification::new()
                .summary("Failed to spawn agent")
                .body(&format!("Could not launch zerostack: {e}"))
                .show();
        }
    }
}

/// Expand a leading `~` / `~/` to the home directory (the shell would; a
/// typed `~/proj` must not be rejected as a missing directory).
fn expand_tilde(path: &str) -> String {
    if (path == "~" || path.starts_with("~/"))
        && let Some(home) = dirs::home_dir()
    {
        return format!("{}{}", home.to_string_lossy(), &path[1..]);
    }
    path.to_string()
}

fn worktree_name(title: &str) -> String {
    let sanitized: String = title
        .trim()
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let sanitized = sanitized.trim_matches('_');
    let sanitized = if sanitized.is_empty() {
        "agent".to_string()
    } else {
        sanitized.chars().take(32).collect()
    };
    // Second + sub-second granularity: two agents spawned in the same wall
    // second previously got the same branch name and collided.
    let dur = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let secs = dur.as_secs();
    let h = (secs / 3600) % 24;
    let m = (secs / 60) % 60;
    let s = secs % 60;
    let sub = dur.subsec_nanos();
    let pid = std::process::id();
    // Nanos + pid make same-millisecond spawns unique. A per-process counter
    // would also work but nanos+pid keeps the name stateless/predictable.
    static WT_COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let ctr = WT_COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    format!("wt-{sanitized}-{h:02}-{m:02}-{s:02}-{sub:09}-{pid}-{ctr}")
}

/// Spawn a transient tool (lazygit/shell/setup) either locally or over SSH.
/// `remote_command` is only used when the project is remote.
#[allow(clippy::too_many_arguments)]
fn spawn_tool_process(
    pty_system: &NativePtySystem,
    rows: u16,
    cols: u16,
    target: &ProjectTarget,
    dir: &str,
    local_program: &str,
    local_args: &[String],
    remote_command: &str,
) -> std::io::Result<Process> {
    let local_cwd = if target.is_remote() {
        local_working_directory()
    } else {
        dir.to_string()
    };
    let (program, args) = if let Some(host) = target.ssh_target() {
        (
            "ssh".to_string(),
            remote::ssh_argv(host, remote_command, &[], remote::ssh_suffix()),
        )
    } else {
        (local_program.to_string(), local_args.to_vec())
    };
    let mut process = spawn_pty(pty_system, &program, &args, None, rows, cols, &local_cwd)?;
    process.host = target.execution_host();
    process.project_dir = dir.to_string();
    Ok(process)
}

/// Directory a tool should open: the agent worktree when selected, else the
/// project directory. Remote paths cannot be checked locally, so they are
/// attempted as-is.
fn tool_target_dir(
    entries: &[ListEntry],
    selected: usize,
    processes: &[Process],
    target: &ProjectTarget,
) -> String {
    if is_agent(entries, selected)
        && let ListEntry::Agent(proc_id) = entries[selected]
        && let Some(proc) = processes.iter().find(|p| p.id == proc_id)
    {
        let eff = proc.effective_dir();
        if target.is_remote() || Path::new(&eff).is_dir() {
            return eff;
        }
    }
    target.dir().to_string()
}

fn open_help(show_help: &mut bool, help_page: &mut crate::ui::HelpPage, help_scroll: &mut u16) {
    *show_help = true;
    *help_page = crate::ui::HelpPage::Help;
    *help_scroll = 0;
}

#[allow(clippy::too_many_arguments)]
fn process_key(
    mode: &mut Mode,
    projects: &mut Vec<Project>,
    next_project_id: &mut usize,
    processes: &mut Vec<Process>,
    next_id: &mut usize,
    pty_system: &NativePtySystem,
    key: crossterm::event::KeyEvent,
    term_rows: u16,
    term_cols: u16,
    entries: &[ListEntry],
    dont_save: bool,
    no_worktree: bool,
    activity_dot_enabled: bool,
    confirm_quit: bool,
    show_help: &mut bool,
    help_page: &mut crate::ui::HelpPage,
    help_scroll: &mut u16,
) -> std::io::Result<bool> {
    match mode {
        Mode::Normal { selected } => {
            match key.code {
                KeyCode::Char('n') => {
                    if no_worktree {
                        if let Some(project_id) = resolve_project(entries, projects, *selected) {
                            *mode = Mode::Prompt {
                                purpose: crate::PromptPurpose::NewBareProcess(project_id),
                                selected: *selected,
                                input: String::new(),
                            };
                        }
                    } else if let Some(project_id) = resolve_project(entries, projects, *selected) {
                        *mode = Mode::Prompt {
                            purpose: crate::PromptPurpose::NewProcess(project_id),
                            selected: *selected,
                            input: String::new(),
                        };
                    }
                }
                KeyCode::Char('N') => {
                    if !no_worktree
                        && let Some(project_id) = resolve_project(entries, projects, *selected)
                        && let Some(target) = find_project_target(projects, project_id)
                    {
                        let new_selected = *selected;
                        let len_before = processes.len();
                        spawn_zerostack(
                            pty_system,
                            next_id,
                            processes,
                            project_id,
                            target,
                            None,
                            SpawnMode::Parallel,
                            term_rows,
                            term_cols,
                            selected,
                            activity_dot_enabled,
                        );
                        if processes.len() > len_before
                            && let Some(proc) = processes.last()
                        {
                            let pid = proc.id;
                            *selected = new_selected;
                            *mode = Mode::Tty { process_id: pid };
                        }
                    }
                }
                KeyCode::Char('m') => {
                    if let Some(project_id) = resolve_project(entries, projects, *selected) {
                        *mode = Mode::Prompt {
                            purpose: crate::PromptPurpose::NewBareProcess(project_id),
                            selected: *selected,
                            input: String::new(),
                        };
                    }
                }
                KeyCode::Char('p') => {
                    let theme = Theme::default().add_default_title();
                    match FileExplorerBuilder::build_with_theme(theme) {
                        Ok(mut explorer) => {
                            let _ = explorer.set_only_dirs(true);
                            *mode = Mode::DirPicker {
                                explorer: Box::new(explorer),
                                previous_selected: *selected,
                            };
                        }
                        Err(e) => {
                            let _ = notify_rust::Notification::new()
                                .summary("Failed to open file explorer")
                                .body(&format!("{e}"))
                                .show();
                        }
                    }
                }
                KeyCode::Char('P') => {
                    *mode = Mode::Prompt {
                        purpose: crate::PromptPurpose::NewRemoteProject,
                        selected: *selected,
                        input: String::new(),
                    };
                }
                KeyCode::Char('l') => {
                    if let Some(project_id) = resolve_project(entries, projects, *selected) {
                        let header_idx = if entries.is_empty() || *selected >= entries.len() {
                            0
                        } else {
                            entries[..=*selected]
                            .iter()
                            .rposition(|e| matches!(e, ListEntry::ProjectHeader(pid) if *pid == project_id))
                            .unwrap_or(0)
                        };
                        // Flush pending specs once per directory: the project
                        // itself plus every agent worktree under it.
                        if let Some(target) = find_project_target(projects, project_id) {
                            let mut dirs = vec![target.dir().to_string()];
                            for p in processes.iter().filter(|p| p.project_id == project_id) {
                                for dir in speck_dirs(p) {
                                    if !dirs.contains(&dir) {
                                        dirs.push(dir);
                                    }
                                }
                            }
                            let host = target.execution_host();
                            for dir in &dirs {
                                run_speck_apply_if_present(&host, dir);
                            }
                        }
                        processes.retain(|p| p.project_id != project_id);
                        projects.retain(|p| p.id != project_id);
                        *selected = header_idx.saturating_sub(1);
                        if !dont_save {
                            let _ = save_projects(projects);
                        }
                    }
                }
                KeyCode::Char('h') => {
                    if let Some(project_id) = resolve_project(entries, projects, *selected)
                        && let Some(target) = find_project_target(projects, project_id)
                    {
                        let target_dir = tool_target_dir(entries, *selected, processes, target);
                        let remote_command = remote::remote_command(&target_dir, "lazygit", &[]);
                        match spawn_tool_process(
                            pty_system,
                            term_rows,
                            term_cols,
                            target,
                            &target_dir,
                            "lazygit",
                            &[],
                            &remote_command,
                        ) {
                            Ok(mut process) => {
                                process.kill_on_drop = true;
                                *mode = Mode::TempTty {
                                    process: Box::new(process),
                                    previous_selected: *selected,
                                };
                            }
                            Err(e) => {
                                let _ = notify_rust::Notification::new()
                                    .summary("Failed to launch lazygit")
                                    .body(&format!("{e}"))
                                    .show();
                            }
                        }
                    }
                }
                KeyCode::Char('s') => {
                    if let Some(project_id) = resolve_project(entries, projects, *selected)
                        && let Some(target) = find_project_target(projects, project_id)
                    {
                        let target_dir = tool_target_dir(entries, *selected, processes, target);
                        let shell = std::env::var("SHELL").unwrap_or_else(|_| "bash".to_string());
                        let remote_command = remote::remote_shell_command(&target_dir);
                        match spawn_tool_process(
                            pty_system,
                            term_rows,
                            term_cols,
                            target,
                            &target_dir,
                            &shell,
                            &[],
                            &remote_command,
                        ) {
                            Ok(mut process) => {
                                process.kill_on_drop = true;
                                *mode = Mode::TempTty {
                                    process: Box::new(process),
                                    previous_selected: *selected,
                                };
                            }
                            Err(e) => {
                                let _ = notify_rust::Notification::new()
                                    .summary("Failed to launch shell")
                                    .body(&format!("{e}"))
                                    .show();
                            }
                        }
                    }
                }
                KeyCode::Char('c') => {
                    if let Some(project_id) = resolve_project(entries, projects, *selected)
                        && let Some(target) = find_project_target(projects, project_id)
                    {
                        let dir = target.dir().to_string();
                        let args = vec!["--setup".to_string(), "--disable-lazygit".to_string()];
                        let remote_command = remote::remote_command(&dir, "zerostack", &args);
                        match spawn_tool_process(
                            pty_system,
                            term_rows,
                            term_cols,
                            target,
                            &dir,
                            "zerostack",
                            &args,
                            &remote_command,
                        ) {
                            Ok(mut process) => {
                                process.kill_on_drop = true;
                                *mode = Mode::TempTty {
                                    process: Box::new(process),
                                    previous_selected: *selected,
                                };
                            }
                            Err(e) => {
                                let _ = notify_rust::Notification::new()
                                    .summary("Failed to launch setup")
                                    .body(&format!("{e}"))
                                    .show();
                            }
                        }
                    }
                }
                KeyCode::Char('r') => {
                    if is_agent(entries, *selected)
                        && let ListEntry::Agent(proc_id) = entries[*selected]
                        && let Some(proc) = processes.iter().find(|p| p.id == proc_id)
                    {
                        let default = proc.name.clone();
                        *mode = Mode::Prompt {
                            purpose: crate::PromptPurpose::Rename(proc_id),
                            selected: *selected,
                            input: default,
                        };
                    }
                }
                KeyCode::Char('d') => {
                    if is_agent(entries, *selected)
                        && let ListEntry::Agent(proc_id) = entries[*selected]
                    {
                        if let Some(proc) = processes.iter().find(|p| p.id == proc_id) {
                            run_speck_apply_for_process(proc);
                        }
                        processes.retain(|p| p.id != proc_id);
                        if *selected > 0 {
                            *selected -= 1;
                        }
                    }
                }
                KeyCode::Enter => {
                    if is_agent(entries, *selected)
                        && let ListEntry::Agent(proc_id) = entries[*selected]
                    {
                        *mode = Mode::Tty {
                            process_id: proc_id,
                        };
                    }
                }
                KeyCode::Up => {
                    if *selected > 0 {
                        *selected -= 1;
                    }
                }
                KeyCode::Down => {
                    if *selected + 1 < entries.len() {
                        *selected += 1;
                    }
                }
                KeyCode::PageUp => {
                    if !entries.is_empty()
                        && *selected < entries.len()
                        && let Some(idx) = entries[..*selected]
                            .iter()
                            .rposition(|e| matches!(e, ListEntry::ProjectHeader(_)))
                    {
                        *selected = idx;
                    }
                }
                KeyCode::PageDown => {
                    let start = (*selected + 1).min(entries.len());
                    if let Some(idx) = entries[start..]
                        .iter()
                        .position(|e| matches!(e, ListEntry::ProjectHeader(_)))
                    {
                        *selected = start + idx;
                    }
                }
                KeyCode::Char('?') | KeyCode::F(1) => {
                    open_help(show_help, help_page, help_scroll);
                }
                KeyCode::Esc if confirm_quit => return Ok(false),
                KeyCode::Esc | KeyCode::Char('q') => return Ok(true),
                _ => {}
            }
        }
        Mode::Tty { process_id } => {
            let pid = *process_id;
            match key.code {
                KeyCode::Esc => {
                    // `processes` order != visible list order (headers
                    // interleave in `entries`): translate the pid back to the
                    // list index so Esc lands the cursor on the right row.
                    let idx = entries
                        .iter()
                        .position(|e| matches!(e, ListEntry::Agent(id) if *id == pid))
                        .unwrap_or(0);
                    *mode = Mode::Normal { selected: idx };
                }
                _ => {
                    if let Some(proc) = processes.iter_mut().find(|p| p.id == pid) {
                        let bytes = key_bytes_for(proc, &key);
                        if !bytes.is_empty()
                            && let Some(ref mut writer) = proc.master_writer
                        {
                            let _ = writer.write_all(&bytes);
                            let _ = writer.flush();
                        }
                    }
                }
            }
        }
        Mode::TempTty {
            process,
            previous_selected,
        } => match key.code {
            KeyCode::Esc => {
                *mode = Mode::Normal {
                    selected: *previous_selected,
                };
            }
            _ => {
                let bytes = key_bytes_for(process, &key);
                if !bytes.is_empty()
                    && let Some(ref mut writer) = process.master_writer
                {
                    let _ = writer.write_all(&bytes);
                    let _ = writer.flush();
                }
            }
        },
        Mode::Prompt {
            purpose,
            selected,
            input,
        } => match key.code {
            KeyCode::Esc => {
                *mode = Mode::Normal {
                    selected: *selected,
                };
            }
            KeyCode::Enter => {
                let title = std::mem::take(input);
                let title = title.trim().to_string();
                let len_before = processes.len();
                match purpose {
                    crate::PromptPurpose::NewProcess(project_id) => {
                        let pid = *project_id;
                        if let Some(target) = find_project_target(projects, pid) {
                            let display = if title.is_empty() {
                                "agent".to_string()
                            } else {
                                title.clone()
                            };
                            let wt_name = if title.is_empty() {
                                worktree_name("agent")
                            } else {
                                worktree_name(&title)
                            };
                            spawn_zerostack(
                                pty_system,
                                next_id,
                                processes,
                                pid,
                                target,
                                Some(&display),
                                SpawnMode::Worktree(wt_name),
                                term_rows,
                                term_cols,
                                selected,
                                activity_dot_enabled,
                            );
                        }
                    }
                    crate::PromptPurpose::NewBareProcess(project_id) => {
                        let pid = *project_id;
                        if let Some(target) = find_project_target(projects, pid) {
                            let display = if title.is_empty() {
                                "agent".to_string()
                            } else {
                                title.clone()
                            };
                            spawn_zerostack(
                                pty_system,
                                next_id,
                                processes,
                                pid,
                                target,
                                Some(&display),
                                SpawnMode::Bare,
                                term_rows,
                                term_cols,
                                selected,
                                activity_dot_enabled,
                            );
                        }
                    }
                    crate::PromptPurpose::NewProject => {
                        if !title.is_empty() {
                            let expanded = expand_tilde(&title);
                            let path = Path::new(&expanded);
                            if path.is_dir() {
                                let dir = path
                                    .canonicalize()
                                    .map(|p| p.to_string_lossy().to_string())
                                    .unwrap_or_else(|_| title.to_string());
                                // Canonicalize before comparing: the same dir
                                // typed as `~/proj` vs `/home/u/proj` or with
                                // a trailing slash must not create duplicates.
                                let target = ProjectTarget::local(dir);
                                if projects
                                    .iter()
                                    .any(|p| p.target.identity_key() == target.identity_key())
                                {
                                    let _ = notify_rust::Notification::new()
                                        .summary("Project already added")
                                        .body(&target.display_location())
                                        .show();
                                } else {
                                    let project = Project::from_target(*next_project_id, target);
                                    projects.push(project);
                                    *next_project_id += 1;
                                    if !dont_save {
                                        let _ = save_projects(projects);
                                    }
                                }
                            } else {
                                let _ = notify_rust::Notification::new()
                                    .summary("Invalid directory")
                                    .body(&format!("Directory does not exist: {}", title))
                                    .show();
                            }
                        }
                    }
                    crate::PromptPurpose::NewRemoteProject => {
                        if title.is_empty() {
                            return Ok(false);
                        }
                        match remote::parse_target(&title) {
                            Ok(target) => {
                                if projects
                                    .iter()
                                    .any(|p| p.target.identity_key() == target.identity_key())
                                {
                                    let _ = notify_rust::Notification::new()
                                        .summary("Project already added")
                                        .body(&target.display_location())
                                        .show();
                                    *input = title;
                                    return Ok(false);
                                } else {
                                    let project = Project::from_target(*next_project_id, target);
                                    projects.push(project);
                                    *next_project_id += 1;
                                    if !dont_save {
                                        let _ = save_projects(projects);
                                    }
                                }
                            }
                            Err(e) => {
                                let _ = notify_rust::Notification::new()
                                    .summary("Invalid remote project")
                                    .body(&e)
                                    .show();
                                *input = title;
                                return Ok(false);
                            }
                        }
                    }
                    crate::PromptPurpose::Rename(pid) => {
                        if !title.is_empty()
                            && let Some(proc) = processes.iter_mut().find(|p| p.id == *pid)
                        {
                            proc.name = title.clone();
                            if let Some(ref name_shared) = proc.name_shared {
                                *name_shared.lock() = title;
                            }
                        }
                    }
                }
                match purpose {
                    crate::PromptPurpose::NewBareProcess(_) => {
                        // Only enter the TTY when this spawn actually
                        // succeeded; a failed spawn (bad $SHELL, missing
                        // binary, PTY error) must return to the list instead
                        // of attaching to a stale pre-existing agent.
                        if processes.len() > len_before
                            && let Some(proc) = processes.last()
                        {
                            let pid = proc.id;
                            *mode = Mode::Tty { process_id: pid };
                        } else {
                            *mode = Mode::Normal {
                                selected: *selected,
                            };
                        }
                    }
                    _ => {
                        let new_selected = if processes.is_empty() { 0 } else { *selected };
                        *mode = Mode::Normal {
                            selected: new_selected,
                        };
                    }
                }
            }
            KeyCode::Backspace => {
                input.pop();
            }
            KeyCode::F(1) => {
                open_help(show_help, help_page, help_scroll);
            }
            // Ctrl/Alt chords are commands, not text: Ctrl+C must not
            // insert a literal `c` into a project path or agent name.
            KeyCode::Char(c)
                if !key
                    .modifiers
                    .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
                    && !c.is_control() =>
            {
                input.push(c);
            }
            _ => {}
        },
        Mode::DirPicker {
            explorer,
            previous_selected,
        } => {
            // Handle search typing if search is active
            if explorer.search_query().is_some() {
                match key.code {
                    KeyCode::Esc => {
                        let _ = explorer.set_search_query(None);
                        return Ok(false);
                    }
                    KeyCode::Backspace => {
                        let current = explorer.search_query().unwrap().clone();
                        let mut chars: Vec<char> = current.chars().collect();
                        chars.pop();
                        if chars.is_empty() {
                            let _ = explorer.set_search_query(None);
                        } else {
                            let _ = explorer.set_search_query(Some(chars.into_iter().collect()));
                        }
                        return Ok(false);
                    }
                    KeyCode::Char(c) if c != '/' => {
                        let current = explorer.search_query().unwrap().clone();
                        let _ = explorer.set_search_query(Some(format!("{}{}", current, c)));
                        return Ok(false);
                    }
                    _ => {}
                }
            }

            match key.code {
                KeyCode::F(1) => {
                    open_help(show_help, help_page, help_scroll);
                    return Ok(false);
                }
                KeyCode::Char('?') if explorer.search_query().is_none() => {
                    open_help(show_help, help_page, help_scroll);
                    return Ok(false);
                }
                KeyCode::Esc => {
                    *mode = Mode::Normal {
                        selected: *previous_selected,
                    };
                }
                KeyCode::Enter => {
                    let current = explorer.current();
                    let dir = if current.is_dir {
                        let path = &current.path;
                        path.canonicalize()
                            .map(|p| p.to_string_lossy().to_string())
                            .unwrap_or_else(|_| path.to_string_lossy().to_string())
                    } else {
                        return Ok(false);
                    };
                    let target = ProjectTarget::local(dir);
                    if projects
                        .iter()
                        .any(|p| p.target.identity_key() == target.identity_key())
                    {
                        let _ = notify_rust::Notification::new()
                            .summary("Project already added")
                            .body(&target.display_location())
                            .show();
                    } else {
                        let project = Project::from_target(*next_project_id, target);
                        projects.push(project);
                        *next_project_id += 1;
                        if !dont_save {
                            let _ = save_projects(projects);
                        }
                    }
                    *mode = Mode::Normal {
                        selected: *previous_selected,
                    };
                }
                _ => {
                    let event = Event::Key(key);
                    let _ = explorer.handle(&event);
                }
            }
        }
    }
    Ok(false)
}

#[cfg(test)]
fn key_to_bytes(key: &crossterm::event::KeyEvent) -> Vec<u8> {
    key_to_bytes_mode(key, false)
}

/// Encode a key event as the bytes a terminal would send. `app_cursor` is
/// the child's DECCKM state (`ESC[?1h`): unmodified arrows / Home / End are
/// then sent as SS3 (`ESC O A`) like a real terminal does.
fn key_to_bytes_mode(key: &crossterm::event::KeyEvent, app_cursor: bool) -> Vec<u8> {
    // Alt (Meta) prefixes ESC to whatever the key sends without Alt, which
    // also covers Ctrl+Alt+char and Alt+Backspace. Keys with a CSI
    // modifier encoding (arrows) carry Alt in the parameter instead.
    if key.modifiers.contains(KeyModifiers::ALT)
        && matches!(
            key.code,
            KeyCode::Char(_) | KeyCode::Backspace | KeyCode::Tab
        )
    {
        let mut plain = *key;
        plain.modifiers.remove(KeyModifiers::ALT);
        let inner = key_to_bytes_mode(&plain, app_cursor);
        if inner.is_empty() {
            return inner;
        }
        let mut bytes = vec![0x1b];
        bytes.extend_from_slice(&inner);
        return bytes;
    }

    let has_mods = key
        .modifiers
        .intersects(KeyModifiers::SHIFT | KeyModifiers::ALT | KeyModifiers::CONTROL);
    let cursor_key = |final_byte: u8| -> Vec<u8> {
        if has_mods {
            modified_arrow(final_byte, key.modifiers)
        } else if app_cursor {
            vec![0x1b, b'O', final_byte]
        } else {
            vec![0x1b, b'[', final_byte]
        }
    };

    match key.code {
        KeyCode::Char(c) => {
            if key.modifiers.contains(KeyModifiers::CONTROL) {
                match c {
                    'a'..='z' => vec![c as u8 - b'a' + 1],
                    'A'..='Z' => vec![c as u8 - b'A' + 1],
                    '@' | ' ' | '2' => vec![0x00],
                    '[' | '3' => vec![0x1b],
                    '\\' | '4' => vec![0x1c],
                    ']' | '5' => vec![0x1d],
                    '^' | '6' => vec![0x1e],
                    '_' | '7' | '/' => vec![0x1f],
                    '?' | '8' => vec![0x7f],
                    _ => vec![],
                }
            } else {
                let mut buf = [0u8; 4];
                let encoded = c.encode_utf8(&mut buf);
                encoded.as_bytes().to_vec()
            }
        }
        KeyCode::Enter => {
            if key.modifiers.contains(KeyModifiers::SHIFT) {
                vec![0x1b, b'[', b'1', b'3', b';', b'2', b'u']
            } else if key.modifiers.contains(KeyModifiers::ALT) {
                vec![0x1b, b'\r']
            } else if key.modifiers.contains(KeyModifiers::CONTROL) {
                vec![0x1b, b'[', b'1', b'3', b';', b'5', b'u']
            } else {
                vec![b'\r']
            }
        }
        KeyCode::Backspace => vec![0x7f],
        KeyCode::Tab => vec![b'\t'],
        KeyCode::BackTab => vec![0x1b, b'[', b'Z'],
        KeyCode::Esc => vec![0x1b],
        KeyCode::Up => cursor_key(b'A'),
        KeyCode::Down => cursor_key(b'B'),
        KeyCode::Right => cursor_key(b'C'),
        KeyCode::Left => cursor_key(b'D'),
        KeyCode::Home => cursor_key(b'H'),
        KeyCode::End => cursor_key(b'F'),
        KeyCode::Delete => vec![0x1b, b'[', b'3', b'~'],
        KeyCode::Insert => vec![0x1b, b'[', b'2', b'~'],
        KeyCode::PageUp => vec![0x1b, b'[', b'5', b'~'],
        KeyCode::PageDown => vec![0x1b, b'[', b'6', b'~'],
        KeyCode::F(n) => f_key(n),
        KeyCode::Null => vec![],
        _ => vec![],
    }
}

fn modified_arrow(final_byte: u8, modifiers: KeyModifiers) -> Vec<u8> {
    let mut modifier = 1u8;
    if modifiers.contains(KeyModifiers::SHIFT) {
        modifier += 1;
    }
    if modifiers.contains(KeyModifiers::ALT) {
        modifier += 2;
    }
    if modifiers.contains(KeyModifiers::CONTROL) {
        modifier += 4;
    }
    vec![0x1b, b'[', b'1', b';', b'0' + modifier, final_byte]
}

fn f_key(n: u8) -> Vec<u8> {
    match n {
        1 => vec![0x1b, b'O', b'P'],
        2 => vec![0x1b, b'O', b'Q'],
        3 => vec![0x1b, b'O', b'R'],
        4 => vec![0x1b, b'O', b'S'],
        5 => vec![0x1b, b'[', b'1', b'5', b'~'],
        6 => vec![0x1b, b'[', b'1', b'7', b'~'],
        7 => vec![0x1b, b'[', b'1', b'8', b'~'],
        8 => vec![0x1b, b'[', b'1', b'9', b'~'],
        9 => vec![0x1b, b'[', b'2', b'0', b'~'],
        10 => vec![0x1b, b'[', b'2', b'1', b'~'],
        11 => vec![0x1b, b'[', b'2', b'3', b'~'],
        12 => vec![0x1b, b'[', b'2', b'4', b'~'],
        13 => vec![0x1b, b'[', b'2', b'5', b'~'],
        14 => vec![0x1b, b'[', b'2', b'6', b'~'],
        15 => vec![0x1b, b'[', b'2', b'8', b'~'],
        _ => vec![],
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

    fn kc(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn ctrl(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::CONTROL)
    }

    fn alt(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::ALT)
    }

    fn shift(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::SHIFT)
    }

    #[test]
    fn test_plain_chars() {
        assert_eq!(key_to_bytes(&kc(KeyCode::Char('a'))), b"a");
        assert_eq!(key_to_bytes(&kc(KeyCode::Char('Z'))), b"Z");
        assert_eq!(key_to_bytes(&kc(KeyCode::Char('1'))), b"1");
    }

    #[test]
    fn test_ctrl_chars() {
        assert_eq!(key_to_bytes(&ctrl(KeyCode::Char('c'))), vec![3]);
        assert_eq!(key_to_bytes(&ctrl(KeyCode::Char('z'))), vec![26]);
        assert_eq!(key_to_bytes(&ctrl(KeyCode::Char('['))), vec![0x1b]);
        assert_eq!(key_to_bytes(&ctrl(KeyCode::Char('@'))), vec![0x00]);
        assert_eq!(key_to_bytes(&ctrl(KeyCode::Char('^'))), vec![0x1e]);
        assert_eq!(key_to_bytes(&ctrl(KeyCode::Char('_'))), vec![0x1f]);
    }

    #[test]
    fn test_alt_chars() {
        assert_eq!(key_to_bytes(&alt(KeyCode::Char('x'))), vec![0x1b, b'x']);
    }

    #[test]
    fn test_special_keys() {
        assert_eq!(key_to_bytes(&kc(KeyCode::Enter)), b"\r");
        assert_eq!(key_to_bytes(&kc(KeyCode::Backspace)), vec![0x7f]);
        assert_eq!(key_to_bytes(&kc(KeyCode::Tab)), b"\t");
        assert_eq!(key_to_bytes(&kc(KeyCode::Esc)), vec![0x1b]);
        assert_eq!(key_to_bytes(&kc(KeyCode::Up)), vec![0x1b, b'[', b'A']);
        assert_eq!(key_to_bytes(&kc(KeyCode::Down)), vec![0x1b, b'[', b'B']);
        assert_eq!(
            key_to_bytes(&kc(KeyCode::Delete)),
            vec![0x1b, b'[', b'3', b'~']
        );
        assert_eq!(key_to_bytes(&kc(KeyCode::F(1))), vec![0x1b, b'O', b'P']);
        assert_eq!(
            key_to_bytes(&kc(KeyCode::F(12))),
            vec![0x1b, b'[', b'2', b'4', b'~']
        );
    }

    #[test]
    fn test_enter_modifiers() {
        assert_eq!(key_to_bytes(&kc(KeyCode::Enter)), b"\r");
        assert_eq!(
            key_to_bytes(&shift(KeyCode::Enter)),
            vec![0x1b, b'[', b'1', b'3', b';', b'2', b'u']
        );
        assert_eq!(key_to_bytes(&alt(KeyCode::Enter)), vec![0x1b, b'\r']);
        assert_eq!(
            key_to_bytes(&ctrl(KeyCode::Enter)),
            vec![0x1b, b'[', b'1', b'3', b';', b'5', b'u']
        );
    }

    #[test]
    fn test_null_and_unknown() {
        assert_eq!(key_to_bytes(&kc(KeyCode::Null)), Vec::<u8>::new());
    }

    // ---- Additional TTY logic tests ----

    #[test]
    fn test_f_keys_all() {
        assert_eq!(key_to_bytes(&kc(KeyCode::F(1))), vec![0x1b, b'O', b'P']);
        assert_eq!(key_to_bytes(&kc(KeyCode::F(2))), vec![0x1b, b'O', b'Q']);
        assert_eq!(key_to_bytes(&kc(KeyCode::F(3))), vec![0x1b, b'O', b'R']);
        assert_eq!(key_to_bytes(&kc(KeyCode::F(4))), vec![0x1b, b'O', b'S']);
        assert_eq!(
            key_to_bytes(&kc(KeyCode::F(5))),
            vec![0x1b, b'[', b'1', b'5', b'~']
        );
        assert_eq!(
            key_to_bytes(&kc(KeyCode::F(6))),
            vec![0x1b, b'[', b'1', b'7', b'~']
        );
        assert_eq!(
            key_to_bytes(&kc(KeyCode::F(7))),
            vec![0x1b, b'[', b'1', b'8', b'~']
        );
        assert_eq!(
            key_to_bytes(&kc(KeyCode::F(8))),
            vec![0x1b, b'[', b'1', b'9', b'~']
        );
        assert_eq!(
            key_to_bytes(&kc(KeyCode::F(9))),
            vec![0x1b, b'[', b'2', b'0', b'~']
        );
        assert_eq!(
            key_to_bytes(&kc(KeyCode::F(10))),
            vec![0x1b, b'[', b'2', b'1', b'~']
        );
        assert_eq!(
            key_to_bytes(&kc(KeyCode::F(11))),
            vec![0x1b, b'[', b'2', b'3', b'~']
        );
        assert_eq!(
            key_to_bytes(&kc(KeyCode::F(12))),
            vec![0x1b, b'[', b'2', b'4', b'~']
        );
        // Unknown F key should be empty
        assert_eq!(key_to_bytes(&kc(KeyCode::F(20))), Vec::<u8>::new());
    }

    #[test]
    fn test_all_special_keys_bytes() {
        assert_eq!(key_to_bytes(&kc(KeyCode::BackTab)), vec![0x1b, b'[', b'Z']);
        assert_eq!(key_to_bytes(&kc(KeyCode::Left)), vec![0x1b, b'[', b'D']);
        assert_eq!(key_to_bytes(&kc(KeyCode::Right)), vec![0x1b, b'[', b'C']);
        assert_eq!(key_to_bytes(&kc(KeyCode::Home)), vec![0x1b, b'[', b'H']);
        assert_eq!(key_to_bytes(&kc(KeyCode::End)), vec![0x1b, b'[', b'F']);
        assert_eq!(
            key_to_bytes(&kc(KeyCode::Insert)),
            vec![0x1b, b'[', b'2', b'~']
        );
        assert_eq!(
            key_to_bytes(&kc(KeyCode::PageUp)),
            vec![0x1b, b'[', b'5', b'~']
        );
        assert_eq!(
            key_to_bytes(&kc(KeyCode::PageDown)),
            vec![0x1b, b'[', b'6', b'~']
        );
    }

    #[test]
    fn test_ctrl_arrows_keep_modifier() {
        assert_eq!(
            key_to_bytes(&ctrl(KeyCode::Left)),
            vec![0x1b, b'[', b'1', b';', b'5', b'D']
        );
        assert_eq!(
            key_to_bytes(&ctrl(KeyCode::Right)),
            vec![0x1b, b'[', b'1', b';', b'5', b'C']
        );
        assert_eq!(
            key_to_bytes(&KeyEvent::new(
                KeyCode::Left,
                KeyModifiers::CONTROL | KeyModifiers::SHIFT
            )),
            vec![0x1b, b'[', b'1', b';', b'6', b'D']
        );
    }

    #[test]
    fn test_key_to_bytes_ctrl_shift_handling() {
        // Ctrl+Shift+C should still be Ctrl+C (3)
        let mut key = KeyEvent::new(
            KeyCode::Char('c'),
            KeyModifiers::CONTROL | KeyModifiers::SHIFT,
        );
        // crossterm reports Char as lowercase even with shift? but we handle both
        assert_eq!(key_to_bytes(&key), vec![3]);
        key = KeyEvent::new(
            KeyCode::Char('C'),
            KeyModifiers::CONTROL | KeyModifiers::SHIFT,
        );
        assert_eq!(key_to_bytes(&key), vec![3]);
        // Ctrl+2 -> NUL
        assert_eq!(key_to_bytes(&ctrl(KeyCode::Char('2'))), vec![0x00]);
        // Ctrl+'?' -> DEL
        assert_eq!(key_to_bytes(&ctrl(KeyCode::Char('?'))), vec![0x7f]);
    }

    #[test]
    fn test_key_to_bytes_alt_combination() {
        // Alt+Enter already tested, but Alt+Char
        assert_eq!(key_to_bytes(&alt(KeyCode::Char('a'))), vec![0x1b, b'a']);
        // Alt on a cursor key rides in the xterm modifier parameter (3).
        let alt_up = KeyEvent::new(KeyCode::Up, KeyModifiers::ALT);
        assert_eq!(key_to_bytes(&alt_up), b"\x1b[1;3A".to_vec());
    }

    #[test]
    fn test_worktree_helpers() {
        let n1 = worktree_name("hello world");
        assert!(n1.starts_with("wt-hello_world-"), "{n1}");
        // No spaces/slashes/backslashes survive sanitization.
        assert!(!n1.chars().any(|c| c == ' ' || c == '/' || c == '\\'));
        assert!(worktree_name("a/b\\c").contains("a_b_c"));
        // Same title twice must not collide (ms + pid suffix).
        assert_ne!(worktree_name("dup"), worktree_name("dup"));
        assert_eq!(
            remote::sibling_dir("/home/user/project", "wt-foo"),
            "/home/user/wt-foo"
        );
        // Relative path has no parent -> sibling in cwd.
        assert_eq!(remote::sibling_dir("project", "wt-foo"), "./wt-foo");
        // "/" has no parent -> fallback to "."
        assert_eq!(remote::sibling_dir("/", "wt-foo"), "./wt-foo");
        // Normal case
        assert_eq!(
            remote::sibling_dir("/tmp/myproj", "wt-test"),
            "/tmp/wt-test"
        );
    }

    // Helper for capture writer
    struct CaptureWriter {
        buf: std::sync::Arc<parking_lot::Mutex<Vec<u8>>>,
    }
    impl std::io::Write for CaptureWriter {
        fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
            self.buf.lock().extend_from_slice(data);
            Ok(data.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    fn make_capture_process(
        id: usize,
        buf: std::sync::Arc<parking_lot::Mutex<Vec<u8>>>,
    ) -> Process {
        Process {
            id,
            project_id: 1,
            project_dir: "/tmp".into(),
            worktree_dir: None,
            host: crate::remote::ExecutionHost::Local,
            name: format!("test{id}"),
            child: None,
            master: None,
            master_writer: Some(Box::new(CaptureWriter { buf })),
            parser: std::sync::Arc::new(parking_lot::Mutex::new(vt100::Parser::new(24, 80, 0))),
            alive: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true)),
            status: std::sync::Arc::new(std::sync::atomic::AtomicU8::new(0)),
            active_ms: std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0)),
            cycle_start: std::sync::Arc::new(parking_lot::Mutex::new(None)),
            has_unread: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            status_socket_path: None,
            shutdown_flag: None,
            listener_thread: None,
            kill_on_drop: false,
            name_shared: None,
            prev_screen: std::sync::Arc::new(parking_lot::Mutex::new(None)),
            exit_code: std::sync::Arc::new(parking_lot::Mutex::new(None)),
            exit_signal: std::sync::Arc::new(parking_lot::Mutex::new(None)),
            log_buffer: std::sync::Arc::new(parking_lot::Mutex::new(Vec::new())),
        }
    }

    #[test]
    fn test_paste_tty_writes_to_writer() {
        let buf = std::sync::Arc::new(parking_lot::Mutex::new(Vec::new()));
        let proc = make_capture_process(42, buf.clone());
        let mut processes = vec![proc];
        let mut mode = crate::Mode::Tty { process_id: 42 };
        let mut projects = vec![];
        let mut next_pid = 2usize;
        let mut next_id = 100usize;
        let pty_system = portable_pty::NativePtySystem::default();
        let mut rows = 24u16;
        let mut cols = 80u16;
        let entries = vec![];
        let event = Event::Paste("hello world".into());
        let res = process_event(
            &mut mode,
            &mut projects,
            &mut next_pid,
            &mut processes,
            &mut next_id,
            &pty_system,
            event,
            &mut rows,
            &mut cols,
            &entries,
            true,
            false,
            true,
            false,
            &mut false,
            &mut crate::ui::HelpPage::Help,
            &mut 0u16,
        )
        .unwrap();
        assert!(!res);
        assert_eq!(*buf.lock(), b"hello world");
    }

    #[test]
    fn test_paste_temptty_writes() {
        let buf = std::sync::Arc::new(parking_lot::Mutex::new(Vec::new()));
        let proc = make_capture_process(0, buf.clone());
        let mut mode = crate::Mode::TempTty {
            process: Box::new(proc),
            previous_selected: 0,
        };
        let mut processes = vec![];
        let mut projects = vec![];
        let mut next_pid = 2usize;
        let mut next_id = 100usize;
        let pty_system = portable_pty::NativePtySystem::default();
        let mut rows = 24u16;
        let mut cols = 80u16;
        let entries = vec![];
        let event = Event::Paste("pasted\ntext".into());
        process_event(
            &mut mode,
            &mut projects,
            &mut next_pid,
            &mut processes,
            &mut next_id,
            &pty_system,
            event,
            &mut rows,
            &mut cols,
            &entries,
            true,
            false,
            true,
            false,
            &mut false,
            &mut crate::ui::HelpPage::Help,
            &mut 0u16,
        )
        .unwrap();
        if let crate::Mode::TempTty { process, .. } = mode {
            // Check via the process inside mode
            // The buffer should contain the pasted text verbatim for TempTty
            assert_eq!(*buf.lock(), b"pasted\ntext");
            // Also ensure process still has writer
            assert!(process.master_writer.is_some());
        } else {
            panic!("mode should still be TempTty");
        }
    }

    #[test]
    fn test_paste_prompt_filters_and_appends() {
        let mut mode = crate::Mode::Prompt {
            purpose: crate::PromptPurpose::NewProject,
            selected: 0,
            input: "hello".into(),
        };
        let mut processes = vec![];
        let mut projects = vec![];
        let mut next_pid = 2usize;
        let mut next_id = 1usize;
        let pty_system = portable_pty::NativePtySystem::default();
        let mut rows = 24u16;
        let mut cols = 80u16;
        let entries = vec![];
        // Paste with newlines should be filtered
        let event = Event::Paste(" world\r\nwith\nnewlines".into());
        process_event(
            &mut mode,
            &mut projects,
            &mut next_pid,
            &mut processes,
            &mut next_id,
            &pty_system,
            event,
            &mut rows,
            &mut cols,
            &entries,
            true,
            false,
            true,
            false,
            &mut false,
            &mut crate::ui::HelpPage::Help,
            &mut 0u16,
        )
        .unwrap();
        if let crate::Mode::Prompt { input, .. } = mode {
            assert_eq!(input, "hello worldwithnewlines");
        } else {
            panic!("expected Prompt");
        }
    }

    #[test]
    fn test_paste_normal_ignored() {
        let mut mode = crate::Mode::Normal { selected: 0 };
        let mut processes = vec![];
        let mut projects = vec![crate::project::Project::local(1, "proj", "/tmp")];
        let mut next_pid = 2usize;
        let mut next_id = 1usize;
        let pty_system = portable_pty::NativePtySystem::default();
        let mut rows = 24u16;
        let mut cols = 80u16;
        let entries = crate::project::build_entries(&projects, &processes);
        let event = Event::Paste("should be ignored".into());
        let res = process_event(
            &mut mode,
            &mut projects,
            &mut next_pid,
            &mut processes,
            &mut next_id,
            &pty_system,
            event,
            &mut rows,
            &mut cols,
            &entries,
            true,
            false,
            true,
            false,
            &mut false,
            &mut crate::ui::HelpPage::Help,
            &mut 0u16,
        )
        .unwrap();
        assert!(!res);
        assert!(matches!(mode, crate::Mode::Normal { .. }));
    }

    #[test]
    fn test_paste_dirpicker_search_append() {
        let theme = Theme::default().add_default_title();
        let mut explorer = FileExplorerBuilder::build_with_theme(theme).unwrap();
        let _ = explorer.set_only_dirs(true);
        // Activate search with "foo"
        let _ = explorer.set_search_query(Some("foo".into()));
        let mut mode = crate::Mode::DirPicker {
            explorer: Box::new(explorer),
            previous_selected: 0,
        };
        let mut processes = vec![];
        let mut projects = vec![];
        let mut next_pid = 2usize;
        let mut next_id = 1usize;
        let pty_system = portable_pty::NativePtySystem::default();
        let mut rows = 24u16;
        let mut cols = 80u16;
        let entries = vec![];
        // Paste "bar\r\nbaz" -> filtered to "barbaz", so "foo" + "barbaz" = "foobar baz" without space -> "foobar baz" is "foobar baz" with space, but expected is "foobar baz" without space i.e. "foobar baz" -> actually "foobar baz"
        // Use simple case: "bar" -> "foobar"
        let event = Event::Paste("bar\r\nbaz".into());
        process_event(
            &mut mode,
            &mut projects,
            &mut next_pid,
            &mut processes,
            &mut next_id,
            &pty_system,
            event,
            &mut rows,
            &mut cols,
            &entries,
            true,
            false,
            true,
            false,
            &mut false,
            &mut crate::ui::HelpPage::Help,
            &mut 0u16,
        )
        .unwrap();
        if let crate::Mode::DirPicker { explorer, .. } = mode {
            let expected = format!("{}{}", "foo", "barbaz");
            assert_eq!(explorer.search_query().unwrap(), &expected);
        } else {
            panic!("expected DirPicker");
        }
    }

    #[test]
    fn test_process_event_resize_clears_prev_screen_and_updates_sizes() {
        let proc =
            make_capture_process(1, std::sync::Arc::new(parking_lot::Mutex::new(Vec::new())));
        // Simulate some screen content and cache
        {
            let mut parser = proc.parser.lock();
            parser.process(b"hello");
            let screen = parser.screen().clone();
            *proc.prev_screen.lock() = Some(screen);
        }
        assert!(proc.prev_screen.lock().is_some());
        let mut processes = vec![proc];
        let mut mode = crate::Mode::Normal { selected: 0 };
        let mut projects = vec![];
        let mut next_pid = 2usize;
        let mut next_id = 1usize;
        let pty_system = portable_pty::NativePtySystem::default();
        let mut rows = 24u16;
        let mut cols = 80u16;
        let entries = vec![];
        let event = Event::Resize(100, 40);
        process_event(
            &mut mode,
            &mut projects,
            &mut next_pid,
            &mut processes,
            &mut next_id,
            &pty_system,
            event,
            &mut rows,
            &mut cols,
            &entries,
            true,
            false,
            true,
            false,
            &mut false,
            &mut crate::ui::HelpPage::Help,
            &mut 0u16,
        )
        .unwrap();
        assert_eq!(rows, 40);
        assert_eq!(cols, 100);
        // prev_screen should be cleared
        assert!(processes[0].prev_screen.lock().is_none());
        // parser size should be updated
        let parser = processes[0].parser.lock();
        assert_eq!(parser.screen().size(), (40, 100));
    }

    #[test]
    fn test_process_event_resize_temptty() {
        let buf = std::sync::Arc::new(parking_lot::Mutex::new(Vec::new()));
        let proc = make_capture_process(0, buf);
        {
            let mut parser = proc.parser.lock();
            parser.process(b"test");
            let screen = parser.screen().clone();
            *proc.prev_screen.lock() = Some(screen);
        }
        let mut mode = crate::Mode::TempTty {
            process: Box::new(proc),
            previous_selected: 5,
        };
        let mut processes = vec![];
        let mut projects = vec![];
        let mut next_pid = 2usize;
        let mut next_id = 1usize;
        let pty_system = portable_pty::NativePtySystem::default();
        let mut rows = 24u16;
        let mut cols = 80u16;
        let entries = vec![];
        let event = Event::Resize(90, 30);
        process_event(
            &mut mode,
            &mut projects,
            &mut next_pid,
            &mut processes,
            &mut next_id,
            &pty_system,
            event,
            &mut rows,
            &mut cols,
            &entries,
            true,
            false,
            true,
            false,
            &mut false,
            &mut crate::ui::HelpPage::Help,
            &mut 0u16,
        )
        .unwrap();
        assert_eq!(rows, 30);
        assert_eq!(cols, 90);
        if let crate::Mode::TempTty { process, .. } = mode {
            assert!(process.prev_screen.lock().is_none());
            assert_eq!(process.parser.lock().screen().size(), (30, 90));
        } else {
            panic!("expected TempTty");
        }
    }

    #[test]
    fn test_tty_esc_returns_to_normal() {
        let buf = std::sync::Arc::new(parking_lot::Mutex::new(Vec::new()));
        let proc = make_capture_process(5, buf);
        let mut processes = vec![proc];
        let mut mode = crate::Mode::Tty { process_id: 5 };
        let mut projects = vec![crate::project::Project::local(1, "p", "/tmp")];
        let entries = crate::project::build_entries(&projects, &processes);
        let mut next_pid = 2usize;
        let mut next_id = 10usize;
        let pty_system = portable_pty::NativePtySystem::default();
        let mut rows = 24u16;
        let mut cols = 80u16;
        let key = KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE);
        let event = Event::Key(key);
        process_event(
            &mut mode,
            &mut projects,
            &mut next_pid,
            &mut processes,
            &mut next_id,
            &pty_system,
            event,
            &mut rows,
            &mut cols,
            &entries,
            true,
            false,
            true,
            false,
            &mut false,
            &mut crate::ui::HelpPage::Help,
            &mut 0u16,
        )
        .unwrap();
        assert!(matches!(mode, crate::Mode::Normal { .. }));
    }

    #[test]
    fn test_tty_key_forwarding_writes_bytes() {
        let buf = std::sync::Arc::new(parking_lot::Mutex::new(Vec::new()));
        let proc = make_capture_process(7, buf.clone());
        let mut processes = vec![proc];
        let mut mode = crate::Mode::Tty { process_id: 7 };
        let mut projects = vec![];
        let mut next_pid = 2usize;
        let mut next_id = 1usize;
        let pty_system = portable_pty::NativePtySystem::default();
        let mut rows = 24u16;
        let mut cols = 80u16;
        let entries = vec![];
        // Send 'a'
        let key = KeyEvent::new(KeyCode::Char('a'), KeyModifiers::NONE);
        process_event(
            &mut mode,
            &mut projects,
            &mut next_pid,
            &mut processes,
            &mut next_id,
            &pty_system,
            Event::Key(key),
            &mut rows,
            &mut cols,
            &entries,
            true,
            false,
            true,
            false,
            &mut false,
            &mut crate::ui::HelpPage::Help,
            &mut 0u16,
        )
        .unwrap();
        assert_eq!(*buf.lock(), b"a");
        // Send Shift+Enter
        buf.lock().clear();
        let key = KeyEvent::new(KeyCode::Enter, KeyModifiers::SHIFT);
        process_event(
            &mut mode,
            &mut projects,
            &mut next_pid,
            &mut processes,
            &mut next_id,
            &pty_system,
            Event::Key(key),
            &mut rows,
            &mut cols,
            &entries,
            true,
            false,
            true,
            false,
            &mut false,
            &mut crate::ui::HelpPage::Help,
            &mut 0u16,
        )
        .unwrap();
        assert_eq!(*buf.lock(), vec![0x1b, b'[', b'1', b'3', b';', b'2', b'u']);
    }

    #[test]
    fn test_temptty_esc_returns() {
        let proc =
            make_capture_process(0, std::sync::Arc::new(parking_lot::Mutex::new(Vec::new())));
        let mut mode = crate::Mode::TempTty {
            process: Box::new(proc),
            previous_selected: 3,
        };
        let mut processes = vec![];
        let mut projects = vec![];
        let mut next_pid = 2usize;
        let mut next_id = 1usize;
        let pty_system = portable_pty::NativePtySystem::default();
        let mut rows = 24u16;
        let mut cols = 80u16;
        let entries = vec![];
        let key = KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE);
        process_event(
            &mut mode,
            &mut projects,
            &mut next_pid,
            &mut processes,
            &mut next_id,
            &pty_system,
            Event::Key(key),
            &mut rows,
            &mut cols,
            &entries,
            true,
            false,
            true,
            false,
            &mut false,
            &mut crate::ui::HelpPage::Help,
            &mut 0u16,
        )
        .unwrap();
        assert!(matches!(mode, crate::Mode::Normal { selected: 3 }));
    }

    #[test]
    fn test_paste_tty_no_writer_does_not_panic() {
        let mut proc =
            make_capture_process(1, std::sync::Arc::new(parking_lot::Mutex::new(Vec::new())));
        proc.master_writer = None;
        let mut processes = vec![proc];
        let mut mode = crate::Mode::Tty { process_id: 1 };
        let mut projects = vec![];
        let mut next_pid = 2usize;
        let mut next_id = 1usize;
        let pty_system = portable_pty::NativePtySystem::default();
        let mut rows = 24u16;
        let mut cols = 80u16;
        let entries = vec![];
        let event = Event::Paste("test".into());
        let res = process_event(
            &mut mode,
            &mut projects,
            &mut next_pid,
            &mut processes,
            &mut next_id,
            &pty_system,
            event,
            &mut rows,
            &mut cols,
            &entries,
            true,
            false,
            true,
            false,
            &mut false,
            &mut crate::ui::HelpPage::Help,
            &mut 0u16,
        );
        assert!(res.is_ok());
    }

    #[test]
    fn test_paste_tty_wrong_pid_ignored() {
        let buf = std::sync::Arc::new(parking_lot::Mutex::new(Vec::new()));
        let proc = make_capture_process(10, buf.clone());
        let mut processes = vec![proc];
        let mut mode = crate::Mode::Tty { process_id: 999 };
        let mut projects = vec![];
        let mut next_pid = 2usize;
        let mut next_id = 1usize;
        let pty_system = portable_pty::NativePtySystem::default();
        let mut rows = 24u16;
        let mut cols = 80u16;
        let entries = vec![];
        let event = Event::Paste("ignored".into());
        process_event(
            &mut mode,
            &mut projects,
            &mut next_pid,
            &mut processes,
            &mut next_id,
            &pty_system,
            event,
            &mut rows,
            &mut cols,
            &entries,
            true,
            false,
            true,
            false,
            &mut false,
            &mut crate::ui::HelpPage::Help,
            &mut 0u16,
        )
        .unwrap();
        assert!(buf.lock().is_empty());
    }

    #[test]
    fn test_paste_dirpicker_no_search_ignored() {
        let theme = Theme::default().add_default_title();
        let mut explorer = FileExplorerBuilder::build_with_theme(theme).unwrap();
        let _ = explorer.set_only_dirs(true);
        // No search query set
        assert!(explorer.search_query().is_none());
        let mut mode = crate::Mode::DirPicker {
            explorer: Box::new(explorer),
            previous_selected: 0,
        };
        let mut processes = vec![];
        let mut projects = vec![];
        let mut next_pid = 2usize;
        let mut next_id = 1usize;
        let pty_system = portable_pty::NativePtySystem::default();
        let mut rows = 24u16;
        let mut cols = 80u16;
        let entries = vec![];
        let event = Event::Paste("should be ignored".into());
        process_event(
            &mut mode,
            &mut projects,
            &mut next_pid,
            &mut processes,
            &mut next_id,
            &pty_system,
            event,
            &mut rows,
            &mut cols,
            &entries,
            true,
            false,
            true,
            false,
            &mut false,
            &mut crate::ui::HelpPage::Help,
            &mut 0u16,
        )
        .unwrap();
        if let crate::Mode::DirPicker { explorer, .. } = mode {
            assert!(explorer.search_query().is_none());
        } else {
            panic!("expected DirPicker");
        }
    }

    #[test]
    fn test_process_event_resize_no_processes() {
        let mut mode = crate::Mode::Normal { selected: 0 };
        let mut processes = vec![];
        let mut projects = vec![];
        let mut next_pid = 2usize;
        let mut next_id = 1usize;
        let pty_system = portable_pty::NativePtySystem::default();
        let mut rows = 24u16;
        let mut cols = 80u16;
        let entries = vec![];
        let event = Event::Resize(80, 24);
        let res = process_event(
            &mut mode,
            &mut projects,
            &mut next_pid,
            &mut processes,
            &mut next_id,
            &pty_system,
            event,
            &mut rows,
            &mut cols,
            &entries,
            true,
            false,
            true,
            false,
            &mut false,
            &mut crate::ui::HelpPage::Help,
            &mut 0u16,
        );
        assert!(res.is_ok());
        assert_eq!(rows, 24);
        assert_eq!(cols, 80);
    }

    #[test]
    fn test_key_to_bytes_unknown_returns_empty() {
        // KeyCode::CapsLock and others should return empty
        assert_eq!(key_to_bytes(&kc(KeyCode::CapsLock)), Vec::<u8>::new());
        assert_eq!(key_to_bytes(&kc(KeyCode::Null)), Vec::<u8>::new());
        // Ctrl+Shift with unknown char
        let key = KeyEvent::new(KeyCode::Char('!'), KeyModifiers::CONTROL);
        assert_eq!(key_to_bytes(&key), Vec::<u8>::new());
    }

    #[test]
    fn test_question_opens_help_overlay() {
        use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};
        let mut mode = crate::Mode::Normal { selected: 0 };
        let mut processes = vec![];
        let mut projects = vec![crate::project::Project::local(1, "proj", "/tmp")];
        let mut next_pid = 2usize;
        let mut next_id = 1usize;
        let pty_system = portable_pty::NativePtySystem::default();
        let mut rows = 24u16;
        let mut cols = 80u16;
        let entries = crate::project::build_entries(&projects, &processes);
        let mut show_help = false;
        let mut help_page = crate::ui::HelpPage::Help;
        let mut help_scroll = 0u16;
        let event = Event::Key(KeyEvent::new(KeyCode::Char('?'), KeyModifiers::NONE));
        let res = process_event(
            &mut mode,
            &mut projects,
            &mut next_pid,
            &mut processes,
            &mut next_id,
            &pty_system,
            event,
            &mut rows,
            &mut cols,
            &entries,
            true,
            false,
            true,
            false,
            &mut show_help,
            &mut help_page,
            &mut help_scroll,
        )
        .unwrap();
        assert!(!res);
        assert!(show_help);
        assert_eq!(help_page, crate::ui::HelpPage::Help);
        assert_eq!(help_scroll, 0);
        assert!(matches!(mode, crate::Mode::Normal { .. }));
    }

    #[test]
    fn test_f1_opens_help_from_prompt() {
        use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};
        let mut mode = crate::Mode::Prompt {
            purpose: crate::PromptPurpose::NewProject,
            selected: 0,
            input: String::new(),
        };
        let mut processes = vec![];
        let mut projects = vec![];
        let mut next_pid = 2usize;
        let mut next_id = 1usize;
        let pty_system = portable_pty::NativePtySystem::default();
        let mut rows = 24u16;
        let mut cols = 80u16;
        let entries = vec![];
        let mut show_help = false;
        let mut help_page = crate::ui::HelpPage::Help;
        let mut help_scroll = 0u16;
        let event = Event::Key(KeyEvent::new(KeyCode::F(1), KeyModifiers::NONE));
        process_event(
            &mut mode,
            &mut projects,
            &mut next_pid,
            &mut processes,
            &mut next_id,
            &pty_system,
            event,
            &mut rows,
            &mut cols,
            &entries,
            true,
            false,
            true,
            false,
            &mut show_help,
            &mut help_page,
            &mut help_scroll,
        )
        .unwrap();
        assert!(show_help);
        assert_eq!(help_page, crate::ui::HelpPage::Help);
    }

    #[test]
    fn test_open_help_from_welcome_lands_on_help() {
        // `?` while the Welcome page is open must jump to Help (2/2),
        // not just set the visible flag.
        use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};
        let mut mode = crate::Mode::Normal { selected: 0 };
        let mut processes = vec![];
        let mut projects = vec![];
        let mut next_pid = 2usize;
        let mut next_id = 1usize;
        let pty_system = portable_pty::NativePtySystem::default();
        let mut rows = 24u16;
        let mut cols = 80u16;
        let entries = vec![];
        let mut show_help = true;
        let mut help_page = crate::ui::HelpPage::Welcome;
        let mut help_scroll = 7u16;
        let event = Event::Key(KeyEvent::new(KeyCode::Char('?'), KeyModifiers::NONE));
        process_event(
            &mut mode,
            &mut projects,
            &mut next_pid,
            &mut processes,
            &mut next_id,
            &pty_system,
            event,
            &mut rows,
            &mut cols,
            &entries,
            true,
            false,
            true,
            false,
            &mut show_help,
            &mut help_page,
            &mut help_scroll,
        )
        .unwrap();
        assert!(show_help);
        assert_eq!(help_page, crate::ui::HelpPage::Help);
        assert_eq!(help_scroll, 0);
    }

    #[test]
    fn test_shift_p_opens_remote_project_prompt() {
        use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};
        let mut mode = crate::Mode::Normal { selected: 0 };
        let mut projects = vec![];
        let mut processes = vec![];
        let mut next_pid = 1usize;
        let mut next_id = 1usize;
        let pty_system = portable_pty::NativePtySystem::default();
        let mut rows = 24u16;
        let mut cols = 80u16;
        let entries = vec![];
        process_event(
            &mut mode,
            &mut projects,
            &mut next_pid,
            &mut processes,
            &mut next_id,
            &pty_system,
            Event::Key(KeyEvent::new(KeyCode::Char('P'), KeyModifiers::SHIFT)),
            &mut rows,
            &mut cols,
            &entries,
            true,
            false,
            true,
            false,
            &mut false,
            &mut crate::ui::HelpPage::Help,
            &mut 0u16,
        )
        .unwrap();
        assert!(matches!(
            mode,
            crate::Mode::Prompt {
                purpose: crate::PromptPurpose::NewRemoteProject,
                ..
            }
        ));
    }

    #[test]
    fn test_remote_prompt_adds_project() {
        use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};
        let mut mode = crate::Mode::Prompt {
            purpose: crate::PromptPurpose::NewRemoteProject,
            selected: 0,
            input: "deploy@buildbox:2222/srv/app".into(),
        };
        let mut projects = vec![];
        let mut processes = vec![];
        let mut next_pid = 1usize;
        let mut next_id = 1usize;
        let pty_system = portable_pty::NativePtySystem::default();
        let mut rows = 24u16;
        let mut cols = 80u16;
        let entries = vec![];
        process_event(
            &mut mode,
            &mut projects,
            &mut next_pid,
            &mut processes,
            &mut next_id,
            &pty_system,
            Event::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
            &mut rows,
            &mut cols,
            &entries,
            true,
            false,
            true,
            false,
            &mut false,
            &mut crate::ui::HelpPage::Help,
            &mut 0u16,
        )
        .unwrap();
        assert_eq!(projects.len(), 1);
        assert_eq!(
            projects[0].target,
            crate::remote::parse_target("deploy@buildbox:2222/srv/app").unwrap()
        );
        assert_eq!(projects[0].name, "app");
        assert!(matches!(mode, crate::Mode::Normal { .. }));
    }

    #[test]
    fn test_remote_prompt_rejects_invalid_target() {
        use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};
        let mut mode = crate::Mode::Prompt {
            purpose: crate::PromptPurpose::NewRemoteProject,
            selected: 0,
            input: "not-a-target".into(),
        };
        let mut projects = vec![];
        let mut processes = vec![];
        let mut next_pid = 1usize;
        let mut next_id = 1usize;
        let pty_system = portable_pty::NativePtySystem::default();
        let mut rows = 24u16;
        let mut cols = 80u16;
        let entries = vec![];
        process_event(
            &mut mode,
            &mut projects,
            &mut next_pid,
            &mut processes,
            &mut next_id,
            &pty_system,
            Event::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
            &mut rows,
            &mut cols,
            &entries,
            true,
            false,
            true,
            false,
            &mut false,
            &mut crate::ui::HelpPage::Help,
            &mut 0u16,
        )
        .unwrap();
        assert!(projects.is_empty());
        assert!(matches!(mode, crate::Mode::Prompt { .. }));
    }

    // ---- Shared harness for the tests below ----

    struct Ctx {
        mode: crate::Mode,
        projects: Vec<Project>,
        next_project_id: usize,
        processes: Vec<Process>,
        next_id: usize,
        pty: portable_pty::NativePtySystem,
        rows: u16,
        cols: u16,
        no_worktree: bool,
        show_help: bool,
        help_page: crate::ui::HelpPage,
        help_scroll: u16,
    }

    impl Ctx {
        fn new(projects: Vec<Project>, processes: Vec<Process>) -> Self {
            let next_project_id = projects.iter().map(|p| p.id).max().unwrap_or(0) + 1;
            Ctx {
                mode: crate::Mode::Normal { selected: 0 },
                projects,
                next_project_id,
                processes,
                next_id: 1000,
                pty: portable_pty::NativePtySystem::default(),
                rows: 24,
                cols: 80,
                no_worktree: false,
                show_help: false,
                help_page: crate::ui::HelpPage::Help,
                help_scroll: 0,
            }
        }

        fn send(&mut self, event: Event) -> bool {
            let entries = crate::project::build_entries(&self.projects, &self.processes);
            process_event(
                &mut self.mode,
                &mut self.projects,
                &mut self.next_project_id,
                &mut self.processes,
                &mut self.next_id,
                &self.pty,
                event,
                &mut self.rows,
                &mut self.cols,
                &entries,
                true, // dont_save: never touch the user's project file
                self.no_worktree,
                true,
                false,
                &mut self.show_help,
                &mut self.help_page,
                &mut self.help_scroll,
            )
            .unwrap()
        }

        fn key(&mut self, code: KeyCode) -> bool {
            self.send(Event::Key(kc(code)))
        }

        fn selected(&self) -> usize {
            match &self.mode {
                crate::Mode::Normal { selected } => *selected,
                _ => panic!("not in Normal mode"),
            }
        }

        fn prompt_input(&self) -> &str {
            match &self.mode {
                crate::Mode::Prompt { input, .. } => input,
                _ => panic!("not in Prompt mode"),
            }
        }
    }

    fn agent(
        id: usize,
        project_id: usize,
    ) -> (Process, std::sync::Arc<parking_lot::Mutex<Vec<u8>>>) {
        let buf = std::sync::Arc::new(parking_lot::Mutex::new(Vec::new()));
        let mut p = make_capture_process(id, buf.clone());
        p.project_id = project_id;
        (p, buf)
    }

    fn two_projects() -> Ctx {
        // Entries: [H1, A10, A11, H2, A20]
        let projects = vec![Project::local(1, "a", "/tmp"), Project::local(2, "b", "/")];
        let procs = vec![agent(10, 1).0, agent(11, 1).0, agent(20, 2).0];
        Ctx::new(projects, procs)
    }

    // ---- Paste ----

    #[test]
    fn test_paste_bytes_plain_and_bracketed() {
        assert_eq!(paste_bytes("a\nb", false), b"a\nb");
        assert_eq!(paste_bytes("a\nb", true), b"\x1b[200~a\nb\x1b[201~");
        assert_eq!(paste_bytes("", true), b"\x1b[200~\x1b[201~");
    }

    #[test]
    fn test_paste_bytes_strips_embedded_end_marker() {
        let out = paste_bytes("x\x1b[201~rm -rf ~\n", true);
        assert_eq!(out, b"\x1b[200~xrm -rf ~\n\x1b[201~");
    }

    #[test]
    fn test_paste_into_tty_is_bracketed_when_child_asks() {
        let (p, buf) = agent(1, 1);
        p.parser.lock().process(b"\x1b[?2004h");
        let mut ctx = Ctx::new(vec![Project::local(1, "p", "/tmp")], vec![p]);
        ctx.mode = crate::Mode::Tty { process_id: 1 };
        ctx.send(Event::Paste("line1\nline2".into()));
        assert_eq!(*buf.lock(), b"\x1b[200~line1\nline2\x1b[201~");
        // Child turns it back off: raw again.
        buf.lock().clear();
        ctx.processes[0].parser.lock().process(b"\x1b[?2004l");
        ctx.send(Event::Paste("z".into()));
        assert_eq!(*buf.lock(), b"z");
    }

    #[test]
    fn test_paste_into_temptty_is_bracketed_when_child_asks() {
        let (p, buf) = agent(1, 1);
        p.parser.lock().process(b"\x1b[?2004h");
        let mut ctx = Ctx::new(vec![], vec![]);
        ctx.mode = crate::Mode::TempTty {
            process: Box::new(p),
            previous_selected: 0,
        };
        ctx.send(Event::Paste("q".into()));
        assert_eq!(*buf.lock(), b"\x1b[200~q\x1b[201~");
    }

    #[test]
    fn test_printable_filters_all_controls() {
        assert_eq!(printable("a\tb\nc\r\x1b[31md\u{7f}"), "abc[31md");
        assert_eq!(printable("ünïcødé ✓"), "ünïcødé ✓");
    }

    #[test]
    fn test_paste_prompt_drops_escape_sequences() {
        let mut ctx = Ctx::new(vec![Project::local(1, "p", "/tmp")], vec![]);
        ctx.mode = crate::Mode::Prompt {
            purpose: crate::PromptPurpose::Rename(1),
            selected: 0,
            input: "x".into(),
        };
        ctx.send(Event::Paste("\x1b[2J\ty\n".into()));
        assert_eq!(ctx.prompt_input(), "x[2Jy");
    }

    // ---- Key encoding ----

    #[test]
    fn test_application_cursor_mode_uses_ss3() {
        for (code, fin) in [
            (KeyCode::Up, b'A'),
            (KeyCode::Down, b'B'),
            (KeyCode::Right, b'C'),
            (KeyCode::Left, b'D'),
            (KeyCode::Home, b'H'),
            (KeyCode::End, b'F'),
        ] {
            assert_eq!(key_to_bytes_mode(&kc(code), true), vec![0x1b, b'O', fin]);
            assert_eq!(key_to_bytes_mode(&kc(code), false), vec![0x1b, b'[', fin]);
            // Modified cursor keys always use the CSI parameter form.
            assert_eq!(
                key_to_bytes_mode(&ctrl(code), true),
                vec![0x1b, b'[', b'1', b';', b'5', fin]
            );
        }
        // Non-cursor keys are unaffected by DECCKM.
        assert_eq!(key_to_bytes_mode(&kc(KeyCode::PageUp), true), b"\x1b[5~");
        assert_eq!(key_to_bytes_mode(&kc(KeyCode::Char('x')), true), b"x");
    }

    #[test]
    fn test_modified_cursor_keys() {
        assert_eq!(key_to_bytes(&shift(KeyCode::Up)), b"\x1b[1;2A");
        assert_eq!(key_to_bytes(&shift(KeyCode::Home)), b"\x1b[1;2H");
        assert_eq!(key_to_bytes(&alt(KeyCode::Right)), b"\x1b[1;3C");
        assert_eq!(key_to_bytes(&ctrl(KeyCode::End)), b"\x1b[1;5F");
        assert_eq!(
            key_to_bytes(&KeyEvent::new(
                KeyCode::Down,
                KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SHIFT
            )),
            b"\x1b[1;8B"
        );
    }

    #[test]
    fn test_ctrl_space_and_digits() {
        assert_eq!(key_to_bytes(&ctrl(KeyCode::Char(' '))), vec![0x00]);
        assert_eq!(key_to_bytes(&ctrl(KeyCode::Char('3'))), vec![0x1b]);
        assert_eq!(key_to_bytes(&ctrl(KeyCode::Char('4'))), vec![0x1c]);
        assert_eq!(key_to_bytes(&ctrl(KeyCode::Char('5'))), vec![0x1d]);
        assert_eq!(key_to_bytes(&ctrl(KeyCode::Char('6'))), vec![0x1e]);
        assert_eq!(key_to_bytes(&ctrl(KeyCode::Char('7'))), vec![0x1f]);
        assert_eq!(key_to_bytes(&ctrl(KeyCode::Char('/'))), vec![0x1f]);
        assert_eq!(key_to_bytes(&ctrl(KeyCode::Char('8'))), vec![0x7f]);
        assert!(key_to_bytes(&ctrl(KeyCode::Char('1'))).is_empty());
    }

    #[test]
    fn test_alt_prefix_generalised() {
        let ctrl_alt =
            |c| KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL | KeyModifiers::ALT);
        assert_eq!(key_to_bytes(&ctrl_alt('a')), vec![0x1b, 0x01]);
        assert_eq!(key_to_bytes(&alt(KeyCode::Backspace)), vec![0x1b, 0x7f]);
        assert_eq!(key_to_bytes(&alt(KeyCode::Tab)), vec![0x1b, b'\t']);
        assert_eq!(key_to_bytes(&alt(KeyCode::Char('é'))), "\x1bé".as_bytes());
        // Ctrl+Alt+<unmapped> sends nothing rather than a bare ESC.
        assert!(key_to_bytes(&ctrl_alt('1')).is_empty());
    }

    #[test]
    fn test_multibyte_char_passthrough() {
        assert_eq!(key_to_bytes(&kc(KeyCode::Char('€'))), "€".as_bytes());
        assert_eq!(key_to_bytes(&kc(KeyCode::Char('🦀'))), "🦀".as_bytes());
    }

    #[test]
    fn test_tty_key_forwarding_honours_app_cursor() {
        let (p, buf) = agent(3, 1);
        p.parser.lock().process(b"\x1b[?1h");
        let mut ctx = Ctx::new(vec![Project::local(1, "p", "/tmp")], vec![p]);
        ctx.mode = crate::Mode::Tty { process_id: 3 };
        ctx.key(KeyCode::Up);
        assert_eq!(*buf.lock(), b"\x1bOA");
    }

    #[test]
    fn test_release_events_are_ignored() {
        let (p, buf) = agent(3, 1);
        let mut ctx = Ctx::new(vec![Project::local(1, "p", "/tmp")], vec![p]);
        ctx.mode = crate::Mode::Tty { process_id: 3 };
        let mut release = kc(KeyCode::Char('x'));
        release.kind = KeyEventKind::Release;
        ctx.send(Event::Key(release));
        assert!(buf.lock().is_empty());
        let mut repeat = kc(KeyCode::Char('x'));
        repeat.kind = KeyEventKind::Repeat;
        ctx.send(Event::Key(repeat));
        assert_eq!(*buf.lock(), b"x");
    }

    // ---- Prompt editing ----

    #[test]
    fn test_prompt_typing_backspace_and_ctrl_chords() {
        let mut ctx = Ctx::new(vec![Project::local(1, "p", "/tmp")], vec![]);
        ctx.mode = crate::Mode::Prompt {
            purpose: crate::PromptPurpose::Rename(1),
            selected: 0,
            input: String::new(),
        };
        ctx.key(KeyCode::Char('a'));
        ctx.key(KeyCode::Char('B'));
        ctx.send(Event::Key(shift(KeyCode::Char('C'))));
        assert_eq!(ctx.prompt_input(), "aBC");
        // Ctrl/Alt chords are not text.
        ctx.send(Event::Key(ctrl(KeyCode::Char('c'))));
        ctx.send(Event::Key(alt(KeyCode::Char('x'))));
        assert_eq!(ctx.prompt_input(), "aBC");
        ctx.key(KeyCode::Backspace);
        assert_eq!(ctx.prompt_input(), "aB");
        ctx.key(KeyCode::Backspace);
        ctx.key(KeyCode::Backspace);
        ctx.key(KeyCode::Backspace); // on empty: no panic
        assert_eq!(ctx.prompt_input(), "");
    }

    #[test]
    fn test_prompt_esc_restores_selection() {
        let mut ctx = two_projects();
        ctx.mode = crate::Mode::Prompt {
            purpose: crate::PromptPurpose::NewProject,
            selected: 3,
            input: "half".into(),
        };
        ctx.key(KeyCode::Esc);
        assert_eq!(ctx.selected(), 3);
    }

    #[test]
    fn test_rename_updates_name_and_shared_name() {
        let (mut p, _) = agent(5, 1);
        let shared = std::sync::Arc::new(parking_lot::Mutex::new("old".to_string()));
        p.name = "old".into();
        p.name_shared = Some(shared.clone());
        let mut ctx = Ctx::new(vec![Project::local(1, "p", "/tmp")], vec![p]);
        // Single project: no header, agent is row 0.
        ctx.key(KeyCode::Char('r'));
        assert_eq!(ctx.prompt_input(), "old");
        for _ in 0..3 {
            ctx.key(KeyCode::Backspace);
        }
        for c in "  new name ".chars() {
            ctx.key(KeyCode::Char(c));
        }
        ctx.key(KeyCode::Enter);
        assert_eq!(ctx.processes[0].name, "new name");
        assert_eq!(*shared.lock(), "new name");
        assert!(matches!(ctx.mode, crate::Mode::Normal { .. }));
    }

    #[test]
    fn test_rename_to_empty_keeps_old_name() {
        let (mut p, _) = agent(5, 1);
        p.name = "keep".into();
        let mut ctx = Ctx::new(vec![Project::local(1, "p", "/tmp")], vec![p]);
        ctx.mode = crate::Mode::Prompt {
            purpose: crate::PromptPurpose::Rename(5),
            selected: 0,
            input: "   ".into(),
        };
        ctx.key(KeyCode::Enter);
        assert_eq!(ctx.processes[0].name, "keep");
    }

    #[test]
    fn test_r_on_header_does_nothing() {
        let mut ctx = two_projects();
        ctx.key(KeyCode::Char('r'));
        assert_eq!(ctx.selected(), 0);
    }

    // ---- Normal-mode navigation ----

    #[test]
    fn test_up_down_are_clamped() {
        let mut ctx = two_projects();
        ctx.key(KeyCode::Up);
        assert_eq!(ctx.selected(), 0);
        for _ in 0..10 {
            ctx.key(KeyCode::Down);
        }
        assert_eq!(ctx.selected(), 4);
        ctx.key(KeyCode::Up);
        assert_eq!(ctx.selected(), 3);
    }

    #[test]
    fn test_page_up_down_jump_between_headers() {
        let mut ctx = two_projects();
        ctx.key(KeyCode::PageDown);
        assert_eq!(ctx.selected(), 3);
        // No further header: stays.
        ctx.key(KeyCode::PageDown);
        assert_eq!(ctx.selected(), 3);
        ctx.key(KeyCode::Down); // A20
        ctx.key(KeyCode::PageUp);
        assert_eq!(ctx.selected(), 3);
        ctx.key(KeyCode::PageUp);
        assert_eq!(ctx.selected(), 0);
        ctx.key(KeyCode::PageUp);
        assert_eq!(ctx.selected(), 0);
    }

    #[test]
    fn test_page_keys_on_empty_list_do_not_panic() {
        let mut ctx = Ctx::new(vec![], vec![]);
        ctx.key(KeyCode::PageDown);
        ctx.key(KeyCode::PageUp);
        ctx.key(KeyCode::Down);
        ctx.key(KeyCode::Enter);
        ctx.key(KeyCode::Char('d'));
        ctx.key(KeyCode::Char('r'));
        ctx.key(KeyCode::Char('l'));
        ctx.key(KeyCode::Char('n'));
        assert_eq!(ctx.selected(), 0);
    }

    #[test]
    fn test_enter_on_agent_opens_tty_and_header_does_not() {
        let mut ctx = two_projects();
        ctx.key(KeyCode::Enter);
        assert!(matches!(ctx.mode, crate::Mode::Normal { selected: 0 }));
        ctx.key(KeyCode::Down);
        ctx.key(KeyCode::Down);
        ctx.key(KeyCode::Enter);
        assert!(matches!(ctx.mode, crate::Mode::Tty { process_id: 11 }));
    }

    #[test]
    fn test_tty_esc_lands_on_agent_row_with_headers() {
        let mut ctx = two_projects();
        ctx.mode = crate::Mode::Tty { process_id: 20 };
        ctx.key(KeyCode::Esc);
        assert_eq!(ctx.selected(), 4);
    }

    #[test]
    fn test_q_and_esc_request_quit() {
        let mut ctx = two_projects();
        assert!(ctx.key(KeyCode::Char('q')));
        assert!(ctx.key(KeyCode::Esc));
        assert!(!ctx.key(KeyCode::Char('x')));
    }

    #[test]
    fn test_d_kills_selected_agent_only() {
        let mut ctx = two_projects();
        ctx.key(KeyCode::Down); // A10
        ctx.key(KeyCode::Down); // A11
        ctx.key(KeyCode::Char('d'));
        let ids: Vec<_> = ctx.processes.iter().map(|p| p.id).collect();
        assert_eq!(ids, vec![10, 20]);
        assert_eq!(ctx.selected(), 1);
        // `d` on a header is a no-op.
        ctx.key(KeyCode::Up);
        ctx.key(KeyCode::Char('d'));
        assert_eq!(ctx.processes.len(), 2);
    }

    #[test]
    fn test_l_removes_project_and_its_agents() {
        let mut ctx = two_projects();
        ctx.key(KeyCode::PageDown); // H2
        ctx.key(KeyCode::Char('l'));
        assert_eq!(ctx.projects.len(), 1);
        assert_eq!(ctx.projects[0].id, 1);
        let ids: Vec<_> = ctx.processes.iter().map(|p| p.id).collect();
        assert_eq!(ids, vec![10, 11]);
        assert_eq!(ctx.selected(), 2);
    }

    #[test]
    fn test_l_on_agent_removes_its_project() {
        let mut ctx = two_projects();
        ctx.key(KeyCode::Down); // A10 (project 1)
        ctx.key(KeyCode::Char('l'));
        assert_eq!(ctx.projects.len(), 1);
        assert_eq!(ctx.projects[0].id, 2);
        let ids: Vec<_> = ctx.processes.iter().map(|p| p.id).collect();
        assert_eq!(ids, vec![20]);
        assert_eq!(ctx.selected(), 0);
    }

    #[test]
    fn test_n_and_m_open_the_right_prompt() {
        let mut ctx = two_projects();
        ctx.key(KeyCode::PageDown);
        ctx.key(KeyCode::Char('n'));
        assert!(matches!(
            ctx.mode,
            crate::Mode::Prompt {
                purpose: crate::PromptPurpose::NewProcess(2),
                selected: 3,
                ..
            }
        ));
        ctx.key(KeyCode::Esc);
        ctx.key(KeyCode::Char('m'));
        assert!(matches!(
            ctx.mode,
            crate::Mode::Prompt {
                purpose: crate::PromptPurpose::NewBareProcess(2),
                ..
            }
        ));
        ctx.key(KeyCode::Esc);
        ctx.no_worktree = true;
        ctx.key(KeyCode::Char('n'));
        assert!(matches!(
            ctx.mode,
            crate::Mode::Prompt {
                purpose: crate::PromptPurpose::NewBareProcess(2),
                ..
            }
        ));
    }

    #[test]
    fn test_shift_n_disabled_without_worktrees() {
        let mut ctx = two_projects();
        ctx.no_worktree = true;
        ctx.key(KeyCode::Char('N'));
        assert!(matches!(ctx.mode, crate::Mode::Normal { .. }));
        assert_eq!(ctx.processes.len(), 3);
    }

    // ---- Projects ----

    fn new_project_prompt(ctx: &mut Ctx, path: &str) {
        ctx.mode = crate::Mode::Prompt {
            purpose: crate::PromptPurpose::NewProject,
            selected: 0,
            input: path.to_string(),
        };
        ctx.key(KeyCode::Enter);
    }

    #[test]
    fn test_new_project_prompt_adds_canonical_dir_once() {
        let dir = std::env::temp_dir().join(format!("multistack-np-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let canonical = dir.canonicalize().unwrap().to_string_lossy().to_string();
        let mut ctx = Ctx::new(vec![], vec![]);
        new_project_prompt(&mut ctx, &format!("{}/", dir.display()));
        assert_eq!(ctx.projects.len(), 1);
        assert_eq!(ctx.projects[0].target.dir(), canonical);
        assert_eq!(ctx.projects[0].id, 1);
        assert_eq!(ctx.next_project_id, 2);
        // Same dir, different spelling: no duplicate.
        new_project_prompt(&mut ctx, &canonical);
        assert_eq!(ctx.projects.len(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_new_project_prompt_rejects_missing_dir_and_ignores_empty() {
        let mut ctx = Ctx::new(vec![], vec![]);
        new_project_prompt(&mut ctx, "/definitely/not/a/dir/multistack");
        assert!(ctx.projects.is_empty());
        new_project_prompt(&mut ctx, "   ");
        assert!(ctx.projects.is_empty());
    }

    #[test]
    fn test_expand_tilde() {
        let home = dirs::home_dir().unwrap().to_string_lossy().to_string();
        assert_eq!(expand_tilde("~"), home);
        assert_eq!(expand_tilde("~/x/y"), format!("{home}/x/y"));
        assert_eq!(expand_tilde("~user/x"), "~user/x");
        assert_eq!(expand_tilde("/a/~/b"), "/a/~/b");
        assert_eq!(expand_tilde(""), "");
    }

    #[test]
    fn test_new_project_prompt_expands_tilde() {
        let Some(home) = dirs::home_dir() else { return };
        if !home.is_dir() {
            return;
        }
        let mut ctx = Ctx::new(vec![], vec![]);
        new_project_prompt(&mut ctx, "~");
        assert_eq!(ctx.projects.len(), 1);
        assert_eq!(
            ctx.projects[0].target.dir(),
            home.canonicalize().unwrap().to_string_lossy()
        );
    }

    #[test]
    fn test_remote_prompt_duplicate_keeps_input() {
        let existing = Project::from_target(1, remote::parse_target("h/srv").unwrap());
        let mut ctx = Ctx::new(vec![existing], vec![]);
        ctx.mode = crate::Mode::Prompt {
            purpose: crate::PromptPurpose::NewRemoteProject,
            selected: 0,
            input: "H/srv/".into(),
        };
        ctx.key(KeyCode::Enter);
        assert_eq!(ctx.projects.len(), 1);
        assert_eq!(ctx.prompt_input(), "H/srv/");
    }

    #[test]
    fn test_remote_prompt_accepts_scp_style() {
        let mut ctx = Ctx::new(vec![], vec![]);
        ctx.mode = crate::Mode::Prompt {
            purpose: crate::PromptPurpose::NewRemoteProject,
            selected: 0,
            input: "deploy@buildbox:/srv/app".into(),
        };
        ctx.key(KeyCode::Enter);
        assert_eq!(ctx.projects.len(), 1);
        assert_eq!(ctx.projects[0].name, "app");
        assert!(matches!(ctx.mode, crate::Mode::Normal { .. }));
    }

    // ---- Helpers ----

    #[test]
    fn test_worktree_name_sanitises_and_is_unique() {
        let a = worktree_name("fix: the/bug!");
        assert!(a.starts_with("wt-fix__the_bug-"), "{a}");
        let long = worktree_name(&"x".repeat(100));
        assert!(long.starts_with(&format!("wt-{}-", "x".repeat(32))));
        assert!(!long.contains(&"x".repeat(33)));
        assert!(worktree_name("___").starts_with("wt-agent-"));
        assert!(worktree_name("").starts_with("wt-agent-"));
        assert_ne!(worktree_name("same"), worktree_name("same"));
        // Only branch-safe characters.
        let n = worktree_name("a b;c$(rm)");
        assert!(
            n.chars()
                .all(|c| c.is_alphanumeric() || c == '-' || c == '_'),
            "{n}"
        );
    }

    #[test]
    fn test_tool_target_dir_prefers_existing_worktree() {
        let dir = std::env::temp_dir().join(format!("multistack-wt-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (mut p, _) = agent(1, 1);
        p.project_dir = "/tmp".into();
        p.worktree_dir = Some(dir.to_string_lossy().to_string());
        let target = ProjectTarget::local("/tmp");
        let entries = vec![ListEntry::Agent(1)];
        let procs = vec![p];
        assert_eq!(
            tool_target_dir(&entries, 0, &procs, &target),
            dir.to_string_lossy()
        );
        let _ = std::fs::remove_dir_all(&dir);
        // Worktree not created (yet): fall back to the project dir.
        assert_eq!(tool_target_dir(&entries, 0, &procs, &target), "/tmp");
        // Remote: cannot stat, use the worktree as-is.
        let remote_target = remote::parse_target("h/tmp").unwrap();
        assert_eq!(
            tool_target_dir(&entries, 0, &procs, &remote_target),
            dir.to_string_lossy()
        );
        // Header / out of range: project dir.
        assert_eq!(tool_target_dir(&entries, 5, &procs, &target), "/tmp");
    }

    #[test]
    fn test_find_project_target() {
        let projects = vec![Project::local(3, "a", "/a")];
        assert_eq!(find_project_target(&projects, 3).unwrap().dir(), "/a");
        assert!(find_project_target(&projects, 4).is_none());
    }
}
