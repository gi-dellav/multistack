#[cfg(feature = "attach")]
mod attach;
#[cfg(feature = "attach")]
mod attach_proto;
mod input;
mod persistence;
mod process;
mod project;
mod remote;
mod status;
mod ui;

use std::io::stdout;
use std::path::Path;
use std::time::Duration;

use clap::Parser;
use crossterm::{
    cursor,
    event::{
        DisableBracketedPaste, EnableBracketedPaste, EventStream, KeyboardEnhancementFlags,
        PopKeyboardEnhancementFlags, PushKeyboardEnhancementFlags,
    },
    execute,
    style::{Attribute, Color, SetAttribute, SetBackgroundColor, SetForegroundColor},
    terminal::{self, disable_raw_mode, enable_raw_mode},
};
use futures::StreamExt;
use portable_pty::NativePtySystem;
use ratatui::{Terminal, backend::CrosstermBackend};
use ratatui_explorer_multistack::FileExplorer;

use input::process_event;
use persistence::{is_first_launch, load_project_targets, mark_first_launch_seen};
use process::{Process, check_tty_alive, mark_tty_seen, sync_statuses};
use project::{Project, build_entries};
use remote::ProjectTarget;
#[cfg(feature = "attach")]
use ui::force_full_repaint;
use ui::{HelpPage, enter_tty_real, exit_temp_tty_real, exit_tty_real, render, wipe_real};

#[derive(Parser)]
#[command(
    name = "multistack",
    version,
    about = "Lightweight TUI for parallel AI agent management"
)]
struct Cli {
    #[arg(
        short = 'c',
        long = "continue",
        default_value_t = false,
        help = "Load the saved project list from the previous session"
    )]
    continue_session: bool,
    #[arg(
        long = "dont-save",
        default_value_t = false,
        help = "Do not load or save the project list"
    )]
    dont_save: bool,
    #[arg(
        short = 'w',
        long = "no-worktree",
        default_value_t = false,
        help = "Disable worktree integration (n spawns bare agent, N disabled)"
    )]
    no_worktree: bool,
    #[arg(
        short = 'D',
        long = "no-activity-dot",
        default_value_t = false,
        help = "Disable the unread-activity dot shown when an agent finishes"
    )]
    no_activity_dot: bool,
    /// Add a project that lives on an SSH server. Repeatable. The path must
    /// be absolute on the remote host.
    #[arg(
        long = "remote",
        value_name = "[user@]host[:port]/path",
        action = clap::ArgAction::Append
    )]
    remote: Vec<String>,
    /// Additional arguments appended to every ssh invocation.
    #[arg(
        long = "ssh-suffix",
        value_name = "ARGS",
        action = clap::ArgAction::Append,
        allow_hyphen_values = true,
        help = "Extra flags passed to the ssh client (repeatable, shell-quoted)"
    )]
    ssh_suffix: Vec<String>,
    /// Attach to another running multistack instance. With no value, attaches
    /// to the oldest running instance; with a PID (`--attach 1234`), attaches
    /// to that instance. Ctrl+\ detaches. Compile-time feature `attach`
    /// (enabled by default); without it this flag does not exist.
    #[cfg(feature = "attach")]
    #[arg(
        long = "attach",
        num_args = 0..=1,
        default_missing_value = "",
        value_name = "PID",
        help = "Attach to another running multistack instance (default: oldest)"
    )]
    attach: Option<String>,
}

pub enum PromptPurpose {
    NewProcess(usize),
    NewBareProcess(usize),
    NewProject,
    NewRemoteProject,
    Rename(usize),
}

enum Mode {
    Normal {
        selected: usize,
    },
    Tty {
        process_id: usize,
    },
    TempTty {
        process: Box<Process>,
        previous_selected: usize,
    },
    Prompt {
        purpose: PromptPurpose,
        selected: usize,
        input: String,
    },
    DirPicker {
        explorer: Box<FileExplorer>,
        previous_selected: usize,
    },
}

fn main() -> std::io::Result<()> {
    let cli = Cli::parse();
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    rt.block_on(run(cli))
}

#[cfg(feature = "attach")]
async fn run(cli: Cli) -> std::io::Result<()> {
    // Client mode: mirror another instance, never bind our own socket.
    if let Some(target) = cli.attach.as_deref() {
        return attach::run_attach(target).await;
    }
    run_server(cli).await
}

#[cfg(not(feature = "attach"))]
async fn run(cli: Cli) -> std::io::Result<()> {
    run_server(cli).await
}

async fn run_server(cli: Cli) -> std::io::Result<()> {
    // Validate ssh options and remote targets before entering the alternate
    // screen so errors are readable on stderr.
    if let Err(e) = remote::set_ssh_suffix(&cli.ssh_suffix) {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, e));
    }
    let mut remote_targets = Vec::new();
    for spec in &cli.remote {
        match remote::parse_target(spec) {
            Ok(target) => remote_targets.push(target),
            Err(e) => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    format!("invalid --remote {spec:?}: {e}"),
                ));
            }
        }
    }

    // Attach listener (server side). Bound before entering the alternate
    // screen so a bind failure is visible on stderr. A bind failure is
    // non-fatal: the session runs without attach.
    #[cfg(feature = "attach")]
    let mut attach_guard = match attach::AttachListener::bind() {
        Ok(g) => Some(g),
        Err(e) => {
            eprintln!("multistack: attach disabled (cannot bind socket): {e}");
            None
        }
    };
    #[cfg(feature = "attach")]
    let mut attach_tokio: Option<tokio::net::UnixListener> =
        attach_guard.as_mut().and_then(|g| g.take_listener());
    #[cfg(not(feature = "attach"))]
    let mut attach_tokio: Option<()> = None;

    // Remote input from an attached client. Its sender is cloned into each
    // accepted pump; `recv()` yields the forwarded events. Always created
    // (even without the feature) so the `select!` below is identical — in
    // non-attach builds the sender is simply never used.
    #[allow(unused_mut)]
    let (remote_tx, mut remote_rx) = tokio::sync::mpsc::channel::<crossterm::event::Event>(128);
    #[cfg(not(feature = "attach"))]
    let _ = remote_tx.clone();

    let mut stdout = stdout();
    enable_raw_mode()?;
    execute!(stdout, terminal::EnterAlternateScreen, cursor::Hide)?;

    #[cfg(feature = "attach")]
    let tee = attach::TeeWriter::new(stdout);
    #[cfg(feature = "attach")]
    let mut terminal = Terminal::new(CrosstermBackend::new(tee.clone()))?;
    #[cfg(not(feature = "attach"))]
    let mut terminal = Terminal::new(CrosstermBackend::new(stdout))?;

    let supports_keyboard_enhancement = matches!(
        crossterm::terminal::supports_keyboard_enhancement(),
        Ok(true)
    );
    if supports_keyboard_enhancement {
        let _ = execute!(
            terminal.backend_mut(),
            PushKeyboardEnhancementFlags(
                KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES
                    | KeyboardEnhancementFlags::REPORT_ALL_KEYS_AS_ESCAPE_CODES
                    | KeyboardEnhancementFlags::REPORT_ALTERNATE_KEYS
                    | KeyboardEnhancementFlags::REPORT_EVENT_TYPES
            )
        );
    }
    let _ = execute!(terminal.backend_mut(), EnableBracketedPaste);

    let pty_system = NativePtySystem::default();
    let mut processes: Vec<Process> = Vec::new();
    let mut next_id: usize = 1;

    let load_from_file = cli.continue_session && !cli.dont_save;
    let mut targets: Vec<ProjectTarget> = if load_from_file {
        load_project_targets().unwrap_or_default()
    } else {
        Vec::new()
    };
    targets.extend(remote_targets);

    let mut projects: Vec<Project> = Vec::new();
    for target in targets {
        let key = target.identity_key();
        if projects.iter().any(|p| p.target.identity_key() == key) {
            continue;
        }
        let id = projects.len() + 1;
        projects.push(Project::from_target(id, target));
    }
    let mut next_project_id: usize = projects.len() + 1;

    if projects.is_empty() {
        let cwd = std::env::current_dir().unwrap_or_else(|_| Path::new(".").to_path_buf());
        let target = ProjectTarget::local(cwd.to_string_lossy().to_string());
        projects.push(Project::from_target(1, target));
        next_project_id = 2;
    }

    let mut mode = Mode::Normal { selected: 0 };

    let (cols, rows) = terminal::size()?;
    let mut term_rows = rows;
    let mut term_cols = cols;

    let mut reader = EventStream::new();
    let mut confirm_quit = false;
    let mut show_help = false;
    let mut help_page = HelpPage::Help;
    let mut help_scroll: u16 = 0;

    // First launch: open the Welcome page (1/2) of the help overlay, then
    // record the marker so it only shows once. Best-effort: a marker write
    // failure just means the welcome screen reappears next launch.
    if is_first_launch() {
        show_help = true;
        help_page = HelpPage::Welcome;
        let _ = mark_first_launch_seen();
    }

    let mut render_interval = tokio::time::interval(Duration::from_millis(50));
    render_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

    loop {
        if let Some(restore_selected) = check_tty_alive(&mode, &mut processes) {
            // The child died while we were showing its raw output: the
            // physical screen still holds TTY content. Restore TUI ownership
            // before the next draw, or TTY rows leak into the list view.
            match &mode {
                Mode::Tty { process_id } => {
                    if let Some(proc) = processes.iter().find(|p| p.id == *process_id) {
                        let _ = exit_tty_real(&mut terminal, proc);
                    } else {
                        // Process already reaped: still need a bare cleanup
                        // (no prev_screen to invalidate, just screen state).
                        // `wipe_real`, not `terminal.clear()` — the latter
                        // blocks on a cursor-position query (~500ms).
                        let _ = wipe_real(&mut terminal);
                    }
                }
                Mode::TempTty { process, .. } => {
                    let _ = exit_temp_tty_real(&mut terminal, &process.prev_screen);
                }
                _ => {}
            }
            mode = Mode::Normal {
                selected: restore_selected,
            };
            execute!(
                terminal.backend_mut(),
                SetAttribute(Attribute::Reset),
                SetForegroundColor(Color::Reset),
                SetBackgroundColor(Color::Reset)
            )?;
            // NOTE: no `terminal.resize()` here — `exit_tty_real` /
            // `exit_temp_tty_real` / `wipe_real` already reset both buffers,
            // and `resize()` only re-syncs bookkeeping without repainting.
            // (`resize()` itself is cheap, but the old `terminal.clear()` in
            // this path was the blocking call; keep this path query-free.)
        }

        let entries = build_entries(&projects, &processes);

        if let Mode::Normal { ref mut selected } = mode {
            if entries.is_empty() {
                *selected = 0;
            } else if *selected >= entries.len() {
                *selected = entries.len() - 1;
            }
        }

        sync_statuses(&mut processes);
        let activity_dot_enabled = !cli.no_activity_dot;
        // A `stop` that lands while its TTY is open was already seen: clear
        // it every frame so no stale dot appears when returning to the list.
        mark_tty_seen(&mode, &processes);

        tokio::select! {
                _ = render_interval.tick() => {
                render(&mut terminal, &mode, &entries, &projects, &processes, term_rows, term_cols, confirm_quit, cli.no_worktree, activity_dot_enabled, show_help, help_page, help_scroll)?;
            }
            accepted = accept_attach_conn(&mut attach_tokio) => {
                #[cfg(feature = "attach")]
                {
                    if let Some(stream) = accepted {
                        let conn = attach::AttachConn { stream };
                        let tee2 = tee.clone();
                        let tx2 = remote_tx.clone();
                        // `current_thread` runtime: `spawn` runs the pump
                        // cooperatively on this same thread. `pump_server_conn`
                        // is fully async (tokio UnixStream), so it never blocks
                        // the event loop.
                        tokio::spawn(async move {
                            attach::pump_server_conn(conn, tee2, tx2).await;
                        });
                    }
                }
                #[cfg(not(feature = "attach"))]
                {
                    drop(accepted);
                }
            }
            // Forwarded input from the attached client: inject as if local.
            // Falls through to the same dispatch as `EventStream` events.
            Some(remote_event) = remote_rx.recv() => {
                #[cfg(feature = "attach")]
                if matches!(remote_event, crossterm::event::Event::Resize(_, _)) {
                    // Remote Hello (and real client resizes) must produce
                    // an immediate full frame: the client starts from a
                    // blank screen, but a plain render would diff against
                    // the server's current screen, emit nothing (no state
                    // changed), and leave the client blank until the next
                    // keystroke.
                    force_full_repaint(&mut terminal, &mode, &processes);
                }
                let quit = dispatch_event(
                    remote_event,
                    &mut mode,
                    &mut projects,
                    &mut next_project_id,
                    &mut processes,
                    &mut next_id,
                    &pty_system,
                    &mut terminal,
                    &mut term_rows,
                    &mut term_cols,
                    cli.dont_save,
                    cli.no_worktree,
                    activity_dot_enabled,
                    &mut confirm_quit,
                    &mut show_help,
                    &mut help_page,
                    &mut help_scroll,
                )?;
                if quit {
                    restore_terminal(&mut terminal, supports_keyboard_enhancement);
                    #[cfg(feature = "attach")]
                    shutdown_attach(&tee, &mut attach_guard);
                    return Ok(());
                }
            }
            maybe_event = reader.next() => {
                match maybe_event {
                    Some(Ok(event)) => {
                        let quit = dispatch_event(
                            event,
                            &mut mode,
                            &mut projects,
                            &mut next_project_id,
                            &mut processes,
                            &mut next_id,
                            &pty_system,
                            &mut terminal,
                            &mut term_rows,
                            &mut term_cols,
                            cli.dont_save,
                            cli.no_worktree,
                            activity_dot_enabled,
                            &mut confirm_quit,
                            &mut show_help,
                            &mut help_page,
                            &mut help_scroll,
                        )?;
                        if quit {
                            restore_terminal(&mut terminal, supports_keyboard_enhancement);
                            #[cfg(feature = "attach")]
                            shutdown_attach(&tee, &mut attach_guard);
                            return Ok(());
                        }
                    }
                    Some(Err(e)) => {
                        eprintln!("Event stream error: {e}. Shutting down.");
                        restore_terminal(&mut terminal, supports_keyboard_enhancement);
                        #[cfg(feature = "attach")]
                        shutdown_attach(&tee, &mut attach_guard);
                        return Err(e);
                    }
                    None => {
                        restore_terminal(&mut terminal, supports_keyboard_enhancement);
                        #[cfg(feature = "attach")]
                        shutdown_attach(&tee, &mut attach_guard);
                        return Ok(());
                    }
                }
            }
        }
    }
}

/// Wait for the next attach connection. Returns `None` when there is no
/// listener (attach disabled at runtime, or compiled without the feature —
/// pending forever so the `select!` branch stays dormant).
#[cfg(feature = "attach")]
async fn accept_attach_conn(
    listener: &mut Option<tokio::net::UnixListener>,
) -> Option<tokio::net::UnixStream> {
    match listener.as_mut() {
        None => std::future::pending().await,
        Some(l) => l.accept().await.map(|(s, _)| Some(s)).unwrap_or(None),
    }
}

#[cfg(not(feature = "attach"))]
async fn accept_attach_conn(_listener: &mut Option<()>) -> Option<tokio::net::UnixStream> {
    std::future::pending().await
}

/// Tell the attached client to go away and unlink our socket. Runs on every
/// server exit path (also via `AttachListener::drop` as a backstop).
#[cfg(feature = "attach")]
fn shutdown_attach(tee: &attach::TeeWriter, guard: &mut Option<attach::AttachListener>) {
    tee.send_bye();
    if let Some(g) = guard.as_mut() {
        g.shutdown();
    }
}

/// Shared event dispatch for local (`EventStream`) and remote (attach
/// client) events: TTY enter/exit framing, quit confirmation, and render.
/// Returns `true` when the server should exit.
#[allow(clippy::too_many_arguments)]
fn dispatch_event<W: std::io::Write>(
    event: crossterm::event::Event,
    mode: &mut Mode,
    projects: &mut Vec<Project>,
    next_project_id: &mut usize,
    processes: &mut Vec<Process>,
    next_id: &mut usize,
    pty_system: &NativePtySystem,
    terminal: &mut Terminal<CrosstermBackend<W>>,
    term_rows: &mut u16,
    term_cols: &mut u16,
    dont_save: bool,
    no_worktree: bool,
    activity_dot_enabled: bool,
    confirm_quit: &mut bool,
    show_help: &mut bool,
    help_page: &mut crate::ui::HelpPage,
    help_scroll: &mut u16,
) -> std::io::Result<bool> {
    // With the kitty keyboard protocol (`REPORT_EVENT_TYPES`) every key
    // also produces a Release event. Nothing acts on releases: drop them
    // here, before the modal overlays below, or a single press would
    // scroll the help twice and a released Enter could confirm the quit
    // popup. (`process_event` filters them too; the next tick renders.)
    if let crossterm::event::Event::Key(key) = &event
        && key.kind == crossterm::event::KeyEventKind::Release
    {
        return Ok(false);
    }

    // Help overlay is modal: scroll / page / close here, never reaching
    // the underlying mode. Only Esc closes it, so `?`/`q`/typing while
    // open never quits or mutates state. `?`/F1 always lands on Help (2/2).
    if *show_help {
        use crate::ui::HelpPage;
        use crossterm::event::{Event as CEvent, KeyCode};
        if let CEvent::Key(key) = &event {
            match key.code {
                KeyCode::Esc => {
                    *show_help = false;
                    *help_scroll = 0;
                }
                KeyCode::Right if *help_page == HelpPage::Welcome => {
                    *help_page = HelpPage::Help;
                    *help_scroll = 0;
                }
                KeyCode::Left if *help_page == HelpPage::Help => {
                    *help_page = HelpPage::Welcome;
                    *help_scroll = 0;
                }
                KeyCode::Up | KeyCode::Char('k') => {
                    *help_scroll = help_scroll.saturating_sub(1);
                }
                KeyCode::Down | KeyCode::Char('j') | KeyCode::Enter => {
                    *help_scroll = help_scroll.saturating_add(1);
                }
                KeyCode::PageUp => {
                    *help_scroll = help_scroll.saturating_sub(10);
                }
                KeyCode::PageDown | KeyCode::Char(' ') => {
                    *help_scroll = help_scroll.saturating_add(10);
                }
                KeyCode::Home => {
                    *help_scroll = 0;
                }
                KeyCode::End => {
                    *help_scroll = u16::MAX;
                }
                _ => {}
            }
        }
        let entries = build_entries(projects, processes);
        sync_statuses(processes);
        render(
            terminal,
            mode,
            &entries,
            projects,
            processes,
            *term_rows,
            *term_cols,
            *confirm_quit,
            no_worktree,
            activity_dot_enabled,
            *show_help,
            *help_page,
            *help_scroll,
        )?;
        return Ok(false);
    }

    // Quit confirmation is modal too: only Enter quits, Esc/n stay.
    // Every other key (including `q`) is swallowed and keeps the popup
    // on screen.
    if *confirm_quit {
        use crossterm::event::{Event as CEvent, KeyCode};
        if let CEvent::Key(key) = &event {
            match key.code {
                KeyCode::Enter => {
                    return Ok(true);
                }
                KeyCode::Esc | KeyCode::Char('n') | KeyCode::Char('N') => {
                    *confirm_quit = false;
                }
                _ => {
                    // Swallow: keep the popup visible instead of dismissing
                    // it on unrelated keys (arrows, etc.).
                }
            }
        }
        let entries = build_entries(projects, processes);
        sync_statuses(processes);
        render(
            terminal,
            mode,
            &entries,
            projects,
            processes,
            *term_rows,
            *term_cols,
            *confirm_quit,
            no_worktree,
            activity_dot_enabled,
            *show_help,
            *help_page,
            *help_scroll,
        )?;
        return Ok(false);
    }

    let was_tty_before_event = matches!(mode, Mode::Tty { .. } | Mode::TempTty { .. });
    // Snapshot the TTY identity *before* dispatch: after `process_event`
    // runs, `mode` may already be the new mode and we can no longer tell
    // which process's cache to invalidate.
    let exited_tty_pid = match &mode {
        Mode::Tty { process_id } => Some(*process_id),
        _ => None,
    };
    let was_temp_tty = matches!(mode, Mode::TempTty { .. });

    let entries = build_entries(projects, processes);
    let should_quit = process_event(
        mode,
        projects,
        next_project_id,
        processes,
        next_id,
        pty_system,
        event,
        term_rows,
        term_cols,
        &entries,
        dont_save,
        no_worktree,
        activity_dot_enabled,
        *confirm_quit,
        show_help,
        help_page,
        help_scroll,
    )?;
    // Entering (or sitting in) a TTY means its finish was seen.
    mark_tty_seen(mode, processes);
    // Opening the help overlay renders immediately below.
    if *show_help {
        let entries = build_entries(projects, processes);
        sync_statuses(processes);
        render(
            terminal,
            mode,
            &entries,
            projects,
            processes,
            *term_rows,
            *term_cols,
            *confirm_quit,
            no_worktree,
            activity_dot_enabled,
            *show_help,
            *help_page,
            *help_scroll,
        )?;
        return Ok(false);
    }

    // Any transition *into* a TTY mode must start from a blank physical
    // screen with a dropped diff cache, or the first frame diffs TTY content
    // against the stale TUI screen (= mixed TUI/TTY rendering). TTY(A) ->
    // TTY(B) (e.g. re-entering after spawn) needs the same fresh full
    // repaint for the new child.
    let entered_tty: Option<usize> = match &mode {
        Mode::Tty { process_id }
            if !was_tty_before_event || Some(*process_id) != exited_tty_pid =>
        {
            Some(*process_id)
        }
        _ => None,
    };
    if let Some(pid) = entered_tty {
        if let Some(proc) = processes.iter().find(|p| p.id == pid) {
            let _ = enter_tty_real(terminal, proc);
        }
    } else if matches!(mode, Mode::TempTty { .. })
        && !was_tty_before_event
        && let Mode::TempTty { process, .. } = &mode
    {
        let _ = enter_tty_real(terminal, process);
    }

    if was_tty_before_event && matches!(mode, Mode::Normal { .. }) {
        *confirm_quit = false;
        // Leaving raw mode: the physical screen holds TTY content and the
        // vt100 cache describes it. Either must be discarded before the TUI
        // redraws. (`wipe_real`, not `terminal.clear()` — the latter blocks
        // ~500ms on a cursor query.)
        if let Some(pid) = exited_tty_pid {
            if let Some(proc) = processes.iter().find(|p| p.id == pid) {
                let _ = exit_tty_real(terminal, proc);
            } else {
                let _ = wipe_real(terminal);
            }
        } else if was_temp_tty {
            // TempTty's Process was moved out of `mode` already; fall back to
            // a bare wipe — its cache dies with the value.
            let _ = wipe_real(terminal);
        }
        execute!(
            terminal.backend_mut(),
            SetAttribute(Attribute::Reset),
            SetForegroundColor(Color::Reset),
            SetBackgroundColor(Color::Reset)
        )?;
        let entries = build_entries(projects, processes);
        sync_statuses(processes);
        render(
            terminal,
            mode,
            &entries,
            projects,
            processes,
            *term_rows,
            *term_cols,
            *confirm_quit,
            no_worktree,
            activity_dot_enabled,
            *show_help,
            *help_page,
            *help_scroll,
        )?;
        return Ok(false);
    }

    if should_quit {
        // Quitting is always two-step: the first `q`/`Esc` raises the
        // confirmation popup (with live agent counts) and the modal branch
        // at the top of this function resolves the follow-up keypress
        // (only `Enter` quits, only `Esc`/`n` stay; `q` does nothing).
        // Previously only a
        // post-TTY quit or a git-conflict quit was confirmed, so a plain
        // `q` returned `Ok(true)` here immediately and the popup never
        // appeared.
        if !*confirm_quit {
            *confirm_quit = true;
            let entries = build_entries(projects, processes);
            render(
                terminal,
                mode,
                &entries,
                projects,
                processes,
                *term_rows,
                *term_cols,
                *confirm_quit,
                no_worktree,
                activity_dot_enabled,
                *show_help,
                *help_page,
                *help_scroll,
            )?;
            return Ok(false);
        }
        return Ok(true);
    }

    let entries = build_entries(projects, processes);
    if let Mode::Normal { selected } = mode {
        if entries.is_empty() {
            *selected = 0;
        } else if *selected >= entries.len() {
            *selected = entries.len() - 1;
        }
    }
    render(
        terminal,
        mode,
        &entries,
        projects,
        processes,
        *term_rows,
        *term_cols,
        *confirm_quit,
        no_worktree,
        activity_dot_enabled,
        *show_help,
        *help_page,
        *help_scroll,
    )?;
    Ok(false)
}

/// Leave the alternate screen and raw mode. Idempotent best-effort: every
/// exit path (quit, event error, stream end, client-detach race) funnels here
/// so the physical terminal is never left hidden/raw.
fn restore_terminal<W: std::io::Write>(
    terminal: &mut Terminal<CrosstermBackend<W>>,
    supports_keyboard_enhancement: bool,
) {
    let _ = execute!(terminal.backend_mut(), DisableBracketedPaste);
    if supports_keyboard_enhancement {
        let _ = execute!(terminal.backend_mut(), PopKeyboardEnhancementFlags);
    }
    let _ = execute!(
        terminal.backend_mut(),
        cursor::Show,
        terminal::LeaveAlternateScreen
    );
    let _ = disable_raw_mode();
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};

    fn key(code: KeyCode) -> Event {
        Event::Key(KeyEvent::new(code, KeyModifiers::NONE))
    }

    #[allow(clippy::type_complexity)]
    fn harness() -> (
        Mode,
        Vec<Project>,
        usize,
        Vec<Process>,
        usize,
        NativePtySystem,
        Terminal<CrosstermBackend<Vec<u8>>>,
        u16,
        u16,
        bool,
        bool,
        HelpPage,
        u16,
    ) {
        // Fixed viewport: `Terminal::new` queries the *real* terminal size
        // via ioctl, which fails headless (WouldBlock). A fixed area never
        // touches the OS terminal.
        let backend = CrosstermBackend::new(Vec::new());
        let area = ratatui::layout::Rect::new(0, 0, 80, 24);
        let options = ratatui::TerminalOptions {
            viewport: ratatui::Viewport::Fixed(area),
        };
        let terminal = Terminal::with_options(backend, options).unwrap();
        let projects = vec![Project::local(1, "proj", "/tmp")];
        (
            Mode::Normal { selected: 0 },
            projects,
            2,
            Vec::new(),
            1,
            NativePtySystem::default(),
            terminal,
            24,
            80,
            false,
            false,
            HelpPage::Help,
            0,
        )
    }

    #[test]
    fn test_quit_is_two_step_with_popup() {
        let (
            mut mode,
            mut projects,
            mut next_project_id,
            mut processes,
            mut next_id,
            pty_system,
            mut terminal,
            mut rows,
            mut cols,
            mut confirm_quit,
            mut show_help,
            mut help_page,
            mut help_scroll,
        ) = harness();
        // First `q`: no quit, confirmation popup raised.
        let quit = dispatch_event(
            key(KeyCode::Char('q')),
            &mut mode,
            &mut projects,
            &mut next_project_id,
            &mut processes,
            &mut next_id,
            &pty_system,
            &mut terminal,
            &mut rows,
            &mut cols,
            true,
            false,
            true,
            &mut confirm_quit,
            &mut show_help,
            &mut help_page,
            &mut help_scroll,
        )
        .unwrap();
        assert!(!quit);
        assert!(confirm_quit);
        // `q` is inert while confirming: no quit, popup stays up.
        let quit = dispatch_event(
            key(KeyCode::Char('q')),
            &mut mode,
            &mut projects,
            &mut next_project_id,
            &mut processes,
            &mut next_id,
            &pty_system,
            &mut terminal,
            &mut rows,
            &mut cols,
            true,
            false,
            true,
            &mut confirm_quit,
            &mut show_help,
            &mut help_page,
            &mut help_scroll,
        )
        .unwrap();
        assert!(!quit);
        assert!(confirm_quit);
        let quit = dispatch_event(
            key(KeyCode::Enter),
            &mut mode,
            &mut projects,
            &mut next_project_id,
            &mut processes,
            &mut next_id,
            &pty_system,
            &mut terminal,
            &mut rows,
            &mut cols,
            true,
            false,
            true,
            &mut confirm_quit,
            &mut show_help,
            &mut help_page,
            &mut help_scroll,
        )
        .unwrap();
        assert!(quit);
    }

    #[test]
    fn test_quit_confirm_then_cancel_and_enter() {
        let (
            mut mode,
            mut projects,
            mut next_project_id,
            mut processes,
            mut next_id,
            pty_system,
            mut terminal,
            mut rows,
            mut cols,
            mut confirm_quit,
            mut show_help,
            mut help_page,
            mut help_scroll,
        ) = harness();
        macro_rules! dispatch {
            ($event:expr) => {
                dispatch_event(
                    $event,
                    &mut mode,
                    &mut projects,
                    &mut next_project_id,
                    &mut processes,
                    &mut next_id,
                    &pty_system,
                    &mut terminal,
                    &mut rows,
                    &mut cols,
                    true,
                    false,
                    true,
                    &mut confirm_quit,
                    &mut show_help,
                    &mut help_page,
                    &mut help_scroll,
                )
                .unwrap()
            };
        }
        assert!(!dispatch!(key(KeyCode::Char('q'))));
        assert!(confirm_quit);
        // Unrelated keys keep the popup instead of dismissing it.
        assert!(!dispatch!(key(KeyCode::Up)));
        assert!(confirm_quit);
        // Esc cancels.
        assert!(!dispatch!(key(KeyCode::Esc)));
        assert!(!confirm_quit);
        // `q` then `Enter` quits.
        assert!(!dispatch!(key(KeyCode::Char('q'))));
        assert!(dispatch!(key(KeyCode::Enter)));
    }

    #[test]
    fn test_help_pages_switch_with_arrows_and_reset_scroll() {
        let (
            mut mode,
            mut projects,
            mut next_project_id,
            mut processes,
            mut next_id,
            pty_system,
            mut terminal,
            mut rows,
            mut cols,
            mut confirm_quit,
            mut show_help,
            mut help_page,
            mut help_scroll,
        ) = harness();
        macro_rules! dispatch {
            ($event:expr) => {
                dispatch_event(
                    $event,
                    &mut mode,
                    &mut projects,
                    &mut next_project_id,
                    &mut processes,
                    &mut next_id,
                    &pty_system,
                    &mut terminal,
                    &mut rows,
                    &mut cols,
                    true,
                    false,
                    true,
                    &mut confirm_quit,
                    &mut show_help,
                    &mut help_page,
                    &mut help_scroll,
                )
                .unwrap()
            };
        }
        // `?` always lands on Help (2/2).
        assert!(!dispatch!(key(KeyCode::Char('?'))));
        assert!(show_help);
        assert_eq!(help_page, HelpPage::Help);
        // Right on Help is a no-op (stays on last page).
        assert!(!dispatch!(key(KeyCode::Right)));
        assert_eq!(help_page, HelpPage::Help);
        // Scroll down, then Left switches to Welcome and resets scroll.
        assert!(!dispatch!(key(KeyCode::Down)));
        assert_eq!(help_scroll, 1);
        assert!(!dispatch!(key(KeyCode::Left)));
        assert_eq!(help_page, HelpPage::Welcome);
        assert_eq!(help_scroll, 0);
        // Left on Welcome is a no-op.
        assert!(!dispatch!(key(KeyCode::Left)));
        assert_eq!(help_page, HelpPage::Welcome);
        // Right goes back to Help, scroll reset.
        assert!(!dispatch!(key(KeyCode::Down)));
        assert!(!dispatch!(key(KeyCode::Right)));
        assert_eq!(help_page, HelpPage::Help);
        assert_eq!(help_scroll, 0);
        // Esc closes.
        assert!(!dispatch!(key(KeyCode::Esc)));
        assert!(!show_help);
    }

    /// Owned state for `dispatch_event`, so each test reads as a key script.
    struct App {
        mode: Mode,
        projects: Vec<Project>,
        next_project_id: usize,
        processes: Vec<Process>,
        next_id: usize,
        pty: NativePtySystem,
        terminal: Terminal<CrosstermBackend<Vec<u8>>>,
        rows: u16,
        cols: u16,
        confirm_quit: bool,
        show_help: bool,
        help_page: HelpPage,
        help_scroll: u16,
    }

    impl App {
        fn new() -> Self {
            let (
                mode,
                projects,
                next_project_id,
                processes,
                next_id,
                pty,
                terminal,
                rows,
                cols,
                confirm_quit,
                show_help,
                help_page,
                help_scroll,
            ) = harness();
            App {
                mode,
                projects,
                next_project_id,
                processes,
                next_id,
                pty,
                terminal,
                rows,
                cols,
                confirm_quit,
                show_help,
                help_page,
                help_scroll,
            }
        }

        fn send(&mut self, event: Event) -> bool {
            dispatch_event(
                event,
                &mut self.mode,
                &mut self.projects,
                &mut self.next_project_id,
                &mut self.processes,
                &mut self.next_id,
                &self.pty,
                &mut self.terminal,
                &mut self.rows,
                &mut self.cols,
                true,
                false,
                true,
                &mut self.confirm_quit,
                &mut self.show_help,
                &mut self.help_page,
                &mut self.help_scroll,
            )
            .unwrap()
        }

        /// Press + release, the way a kitty-protocol terminal reports a tap.
        fn tap(&mut self, code: KeyCode) -> bool {
            let quit = self.send(key(code));
            let mut release = KeyEvent::new(code, KeyModifiers::NONE);
            release.kind = crossterm::event::KeyEventKind::Release;
            quit || self.send(Event::Key(release))
        }
    }

    fn release(code: KeyCode) -> Event {
        let mut k = KeyEvent::new(code, KeyModifiers::NONE);
        k.kind = crossterm::event::KeyEventKind::Release;
        Event::Key(k)
    }

    #[test]
    fn test_help_scroll_counts_each_tap_once() {
        let mut app = App::new();
        app.tap(KeyCode::Char('?'));
        assert!(app.show_help);
        app.tap(KeyCode::Down);
        assert_eq!(app.help_scroll, 1);
        app.tap(KeyCode::Enter);
        assert_eq!(app.help_scroll, 2);
        app.tap(KeyCode::PageDown);
        assert_eq!(app.help_scroll, 12);
        app.tap(KeyCode::Up);
        assert_eq!(app.help_scroll, 11);
        app.tap(KeyCode::PageUp);
        assert_eq!(app.help_scroll, 1);
        app.tap(KeyCode::Home);
        assert_eq!(app.help_scroll, 0);
        app.tap(KeyCode::End);
        assert_eq!(app.help_scroll, u16::MAX);
        app.tap(KeyCode::Esc);
        assert!(!app.show_help);
        assert_eq!(app.help_scroll, 0);
    }

    #[test]
    fn test_help_overlay_swallows_quit_keys() {
        let mut app = App::new();
        app.tap(KeyCode::Char('?'));
        assert!(!app.tap(KeyCode::Char('q')));
        assert!(app.show_help);
        assert!(!app.confirm_quit);
        // `j`/`k` scroll too.
        app.tap(KeyCode::Char('j'));
        app.tap(KeyCode::Char('j'));
        app.tap(KeyCode::Char('k'));
        assert_eq!(app.help_scroll, 1);
    }

    #[test]
    fn test_released_enter_does_not_confirm_quit() {
        let mut app = App::new();
        assert!(!app.tap(KeyCode::Char('q')));
        assert!(app.confirm_quit);
        assert!(!app.send(release(KeyCode::Enter)));
        assert!(app.confirm_quit);
        assert!(app.send(key(KeyCode::Enter)));
    }

    #[test]
    fn test_quit_popup_n_cancels() {
        let mut app = App::new();
        app.tap(KeyCode::Char('q'));
        app.tap(KeyCode::Char('N'));
        assert!(!app.confirm_quit);
        app.tap(KeyCode::Esc);
        assert!(app.confirm_quit);
        app.tap(KeyCode::Char('n'));
        assert!(!app.confirm_quit);
    }

    #[test]
    fn test_resize_event_updates_size() {
        let mut app = App::new();
        app.send(Event::Resize(100, 40));
        assert_eq!((app.cols, app.rows), (100, 40));
    }

    #[test]
    fn test_paste_in_normal_mode_is_ignored() {
        let mut app = App::new();
        assert!(!app.send(Event::Paste("q\n".into())));
        assert!(!app.confirm_quit);
        assert!(matches!(app.mode, Mode::Normal { selected: 0 }));
    }

    #[test]
    fn test_prompt_open_and_cancel_through_dispatch() {
        let mut app = App::new();
        app.tap(KeyCode::Char('P'));
        assert!(matches!(
            app.mode,
            Mode::Prompt {
                purpose: PromptPurpose::NewRemoteProject,
                ..
            }
        ));
        // `q` is text inside a prompt, not quit.
        assert!(!app.tap(KeyCode::Char('q')));
        assert!(!app.confirm_quit);
        if let Mode::Prompt { input, .. } = &app.mode {
            assert_eq!(input, "q");
        }
        app.tap(KeyCode::Esc);
        assert!(matches!(app.mode, Mode::Normal { .. }));
        assert_eq!(app.projects.len(), 1);
    }

    #[test]
    fn test_cli_parses_flags() {
        let cli = Cli::try_parse_from([
            "multistack",
            "-c",
            "-w",
            "-D",
            "--dont-save",
            "--remote",
            "h/srv",
            "--remote=u@g:/x",
            "--ssh-suffix",
            "-o A=1",
            "--ssh-suffix=-v",
        ])
        .unwrap();
        assert!(cli.continue_session && cli.no_worktree && cli.no_activity_dot && cli.dont_save);
        assert_eq!(cli.remote, vec!["h/srv", "u@g:/x"]);
        assert_eq!(cli.ssh_suffix, vec!["-o A=1", "-v"]);
        let cli = Cli::try_parse_from(["multistack"]).unwrap();
        assert!(!cli.continue_session && cli.remote.is_empty());
    }

    #[cfg(feature = "attach")]
    #[test]
    fn test_cli_attach_optional_pid() {
        let cli = Cli::try_parse_from(["multistack", "--attach"]).unwrap();
        assert_eq!(cli.attach.as_deref(), Some(""));
        let cli = Cli::try_parse_from(["multistack", "--attach", "1234"]).unwrap();
        assert_eq!(cli.attach.as_deref(), Some("1234"));
        let cli = Cli::try_parse_from(["multistack"]).unwrap();
        assert!(cli.attach.is_none());
    }
}
