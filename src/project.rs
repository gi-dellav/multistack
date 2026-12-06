use crate::process::Process;
use crate::remote::ProjectTarget;

pub struct Project {
    pub id: usize,
    pub name: String,
    pub target: ProjectTarget,
}

impl Project {
    #[cfg(test)]
    pub fn local(id: usize, name: impl Into<String>, dir: impl Into<String>) -> Self {
        Project {
            id,
            name: name.into(),
            target: ProjectTarget::local(dir),
        }
    }

    pub fn from_target(id: usize, target: ProjectTarget) -> Self {
        let name = target.default_name();
        Project { id, name, target }
    }
}

pub enum ListEntry {
    ProjectHeader(usize),
    Agent(usize),
}

pub fn build_entries(projects: &[Project], processes: &[Process]) -> Vec<ListEntry> {
    let mut entries = Vec::new();
    // A single local project has an implicit header; a remote project must
    // always show its host, even when it is the only project in the list.
    let show_headers = projects.len() > 1 || projects.iter().any(|p| p.target.is_remote());

    for proj in projects {
        if show_headers {
            entries.push(ListEntry::ProjectHeader(proj.id));
        }
        for proc in processes {
            if proc.project_id == proj.id {
                entries.push(ListEntry::Agent(proc.id));
            }
        }
    }

    entries
}

pub fn resolve_project(
    entries: &[ListEntry],
    projects: &[Project],
    selected: usize,
) -> Option<usize> {
    match entries.get(selected) {
        Some(ListEntry::ProjectHeader(pid)) => Some(*pid),
        Some(ListEntry::Agent(_)) => entries[..selected]
            .iter()
            .rev()
            .find_map(|e| {
                if let ListEntry::ProjectHeader(pid) = e {
                    Some(*pid)
                } else {
                    None
                }
            })
            .or_else(|| projects.first().map(|p| p.id)),
        None => projects.first().map(|p| p.id),
    }
}

pub fn is_agent(entries: &[ListEntry], selected: usize) -> bool {
    matches!(entries.get(selected), Some(ListEntry::Agent(_)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::process::Process;
    use crate::remote::{ExecutionHost, SshTarget};
    use parking_lot::Mutex;
    use std::sync::{
        Arc,
        atomic::{AtomicBool, AtomicU8, AtomicU64},
    };

    fn make_proc(id: usize, project_id: usize) -> Process {
        Process {
            id,
            project_id,
            project_dir: format!("/tmp/proj{project_id}"),
            worktree_dir: None,
            host: ExecutionHost::Local,
            name: format!("agent{id}"),
            child: None,
            master: None,
            master_writer: None,
            parser: Arc::new(Mutex::new(vt100::Parser::new(10, 10, 0))),
            alive: Arc::new(AtomicBool::new(true)),
            status: Arc::new(AtomicU8::new(0)),
            active_ms: Arc::new(AtomicU64::new(0)),
            cycle_start: Arc::new(parking_lot::Mutex::new(None)),
            has_unread: Arc::new(AtomicBool::new(false)),
            status_socket_path: None,
            shutdown_flag: None,
            listener_thread: None,
            kill_on_drop: false,
            name_shared: None,
            prev_screen: Arc::new(Mutex::new(None)),
            exit_code: Arc::new(Mutex::new(None)),
            exit_signal: Arc::new(Mutex::new(None)),
            log_buffer: Arc::new(Mutex::new(Vec::new())),
        }
    }

    fn make_proj(id: usize, name: &str) -> Project {
        Project::local(id, name, format!("/tmp/{name}"))
    }

    fn make_remote(id: usize, name: &str) -> Project {
        Project {
            id,
            name: name.into(),
            target: ProjectTarget::ssh(
                SshTarget {
                    user: Some("deploy".into()),
                    host: "buildbox".into(),
                    port: None,
                },
                format!("/srv/{name}"),
            ),
        }
    }

    #[test]
    fn test_build_entries_single_project_no_headers() {
        let projects = vec![make_proj(1, "proj1")];
        let processes = vec![make_proc(10, 1), make_proc(11, 1)];
        let entries = build_entries(&projects, &processes);
        assert_eq!(entries.len(), 2);
        assert!(matches!(entries[0], ListEntry::Agent(10)));
        assert!(matches!(entries[1], ListEntry::Agent(11)));
    }

    #[test]
    fn test_build_entries_single_remote_project_shows_header() {
        let projects = vec![make_remote(1, "proj1")];
        let processes = vec![make_proc(10, 1)];
        let entries = build_entries(&projects, &processes);
        assert_eq!(entries.len(), 2);
        assert!(matches!(entries[0], ListEntry::ProjectHeader(1)));
        assert!(matches!(entries[1], ListEntry::Agent(10)));
    }

    #[test]
    fn test_build_entries_multiple_projects_with_headers() {
        let projects = vec![make_proj(1, "a"), make_proj(2, "b")];
        let processes = vec![make_proc(1, 1), make_proc(2, 2), make_proc(3, 1)];
        let entries = build_entries(&projects, &processes);
        assert_eq!(entries.len(), 5);
        assert!(matches!(entries[0], ListEntry::ProjectHeader(1)));
        assert!(matches!(entries[1], ListEntry::Agent(1)));
        assert!(matches!(entries[2], ListEntry::Agent(3)));
        assert!(matches!(entries[3], ListEntry::ProjectHeader(2)));
        assert!(matches!(entries[4], ListEntry::Agent(2)));
    }

    #[test]
    fn test_build_entries_empty() {
        let entries = build_entries(&[], &[]);
        assert!(entries.is_empty());
        let projects = vec![make_proj(1, "solo")];
        let entries = build_entries(&projects, &[]);
        assert!(entries.is_empty());
    }

    #[test]
    fn test_resolve_project_on_header() {
        let projects = vec![make_proj(1, "a"), make_proj(2, "b")];
        let processes = vec![make_proc(10, 1)];
        let entries = build_entries(&projects, &processes);
        assert_eq!(resolve_project(&entries, &projects, 0), Some(1));
        assert_eq!(resolve_project(&entries, &projects, 2), Some(2));
    }

    #[test]
    fn test_resolve_project_on_agent() {
        let projects = vec![make_proj(1, "a"), make_proj(2, "b")];
        let processes = vec![make_proc(10, 1), make_proc(20, 2)];
        let entries = build_entries(&projects, &processes);
        assert_eq!(resolve_project(&entries, &projects, 1), Some(1));
        assert_eq!(resolve_project(&entries, &projects, 3), Some(2));
    }

    #[test]
    fn test_resolve_project_fallback() {
        let projects = vec![make_proj(5, "only")];
        let entries = vec![];
        assert_eq!(resolve_project(&entries, &projects, 0), Some(5));
        assert_eq!(resolve_project(&entries, &projects, 99), Some(5));
        let empty_proj: Vec<Project> = vec![];
        assert_eq!(resolve_project(&entries, &empty_proj, 0), None);
    }

    #[test]
    fn test_is_agent() {
        let entries = vec![ListEntry::ProjectHeader(1), ListEntry::Agent(10)];
        assert!(!is_agent(&entries, 0));
        assert!(is_agent(&entries, 1));
        assert!(!is_agent(&entries, 5));
    }

    #[test]
    fn test_build_entries_skips_orphan_agents() {
        let projects = vec![make_proj(1, "a")];
        let processes = vec![make_proc(10, 1), make_proc(11, 99)];
        let entries = build_entries(&projects, &processes);
        assert_eq!(entries.len(), 1);
        assert!(matches!(entries[0], ListEntry::Agent(10)));
    }

    #[test]
    fn test_build_entries_follows_project_order_not_process_order() {
        let projects = vec![make_proj(2, "b"), make_proj(1, "a")];
        let processes = vec![make_proc(10, 1), make_proc(20, 2), make_proc(11, 1)];
        let entries = build_entries(&projects, &processes);
        let ids: Vec<String> = entries
            .iter()
            .map(|e| match e {
                ListEntry::ProjectHeader(p) => format!("H{p}"),
                ListEntry::Agent(a) => format!("A{a}"),
            })
            .collect();
        assert_eq!(ids, vec!["H2", "A20", "H1", "A10", "A11"]);
    }

    #[test]
    fn test_build_entries_mixed_local_and_remote() {
        let projects = vec![make_proj(1, "a"), make_remote(2, "r")];
        let entries = build_entries(&projects, &[make_proc(5, 2)]);
        assert_eq!(entries.len(), 3);
        assert!(matches!(entries[2], ListEntry::Agent(5)));
    }

    #[test]
    fn test_resolve_project_every_row() {
        let projects = vec![make_proj(1, "a"), make_proj(2, "b"), make_proj(3, "c")];
        let processes = vec![make_proc(10, 1), make_proc(30, 3), make_proc(31, 3)];
        // [H1, A10, H2, H3, A30, A31]
        let entries = build_entries(&projects, &processes);
        let got: Vec<_> = (0..entries.len())
            .map(|i| resolve_project(&entries, &projects, i))
            .collect();
        assert_eq!(
            got,
            vec![Some(1), Some(1), Some(2), Some(3), Some(3), Some(3)]
        );
    }

    #[test]
    fn test_resolve_project_single_project_agent_rows() {
        let projects = vec![make_proj(7, "solo")];
        let processes = vec![make_proc(1, 7), make_proc(2, 7)];
        let entries = build_entries(&projects, &processes);
        assert_eq!(resolve_project(&entries, &projects, 0), Some(7));
        assert_eq!(resolve_project(&entries, &projects, 1), Some(7));
    }

    #[test]
    fn test_from_target_uses_default_name() {
        let p = Project::from_target(4, ProjectTarget::local("/x/y/repo/"));
        assert_eq!(p.id, 4);
        assert_eq!(p.name, "repo");
        let r = make_remote(1, "svc");
        assert_eq!(r.target.dir(), "/srv/svc");
    }
}
