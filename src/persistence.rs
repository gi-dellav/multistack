use std::io::{self, BufRead, Write};
use std::path::{Path, PathBuf};

use crate::project::Project;
use crate::remote::{ProjectTarget, SshTarget};

fn projects_file_path() -> PathBuf {
    dirs::data_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("zerostack")
        .join("multistack_projects")
}

fn first_launch_marker_path() -> PathBuf {
    dirs::data_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("zerostack")
        .join("multistack_first_launch")
}

/// True when multistack has never been launched before (marker file absent).
pub fn is_first_launch() -> bool {
    !first_launch_marker_path().exists()
}

/// Record that the welcome screen was shown. Best-effort: callers ignore
/// errors (worst case the welcome screen reappears next launch).
pub fn mark_first_launch_seen() -> io::Result<()> {
    let path = first_launch_marker_path();
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::File::create(&path)?;
    Ok(())
}

pub fn save_projects(projects: &[Project]) -> io::Result<()> {
    save_projects_to(&projects_file_path(), projects)
}

/// Write the project list atomically: a crash or a full disk halfway
/// through must not truncate the previous list (`File::create` would), so
/// write a sibling temp file and `rename` it over the old one.
fn save_projects_to(path: &Path, projects: &[Project]) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut tmp_name = path.file_name().unwrap_or_default().to_os_string();
    tmp_name.push(format!(".tmp-{}", std::process::id()));
    let tmp = path.with_file_name(tmp_name);
    let result = (|| {
        let mut f = std::fs::File::create(&tmp)?;
        for p in projects {
            writeln!(f, "{}", encode_target(&p.target))?;
        }
        f.sync_all()?;
        std::fs::rename(&tmp, path)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

pub fn load_project_targets() -> io::Result<Vec<ProjectTarget>> {
    load_project_targets_from(&projects_file_path())
}

fn load_project_targets_from(path: &Path) -> io::Result<Vec<ProjectTarget>> {
    let f = match std::fs::File::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e),
    };
    let mut targets = Vec::new();
    for line in io::BufReader::new(f).lines() {
        let line = line?;
        if let Some(target) = decode_target(&line) {
            targets.push(target);
        }
    }
    Ok(targets)
}

fn escape(value: &str) -> String {
    value
        .replace('\\', "\\\\")
        .replace('\t', "\\t")
        .replace('\n', "\\n")
        .replace('\r', "\\r")
}

fn unescape(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    let mut chars = value.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('t') => out.push('\t'),
            Some('n') => out.push('\n'),
            Some('r') => out.push('\r'),
            Some('\\') => out.push('\\'),
            Some(other) => {
                out.push('\\');
                out.push(other);
            }
            None => out.push('\\'),
        }
    }
    out
}

fn encode_target(target: &ProjectTarget) -> String {
    match target {
        ProjectTarget::Local { dir } => format!("v2\tlocal\t{}", escape(dir)),
        ProjectTarget::Ssh { host, dir } => format!(
            "v2\tssh\t{}\t{}\t{}\t{}",
            escape(host.user.as_deref().unwrap_or("")),
            escape(&host.host),
            host.port.map(|p| p.to_string()).unwrap_or_default(),
            escape(dir)
        ),
    }
}

fn decode_target(line: &str) -> Option<ProjectTarget> {
    if let Some(rest) = line.strip_prefix("v2\t") {
        let fields: Vec<&str> = rest.split('\t').collect();
        return match fields.as_slice() {
            ["local", dir] => Some(ProjectTarget::Local { dir: unescape(dir) }),
            ["ssh", user, host, port, dir] => {
                let port = if port.is_empty() {
                    None
                } else {
                    Some(port.parse::<u16>().ok()?)
                };
                Some(ProjectTarget::Ssh {
                    host: SshTarget {
                        user: if user.is_empty() {
                            None
                        } else {
                            Some(unescape(user))
                        },
                        host: unescape(host),
                        port,
                    },
                    dir: unescape(dir),
                })
            }
            _ => None,
        };
    }

    // Legacy format: one local directory per line.
    let trimmed = line.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(ProjectTarget::local(trimmed))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_round_trip_local() {
        let target = ProjectTarget::local("/tmp/a b\tc");
        let encoded = encode_target(&target);
        assert_eq!(decode_target(&encoded), Some(target));
    }

    #[test]
    fn test_round_trip_ssh() {
        let target = ProjectTarget::ssh(
            SshTarget {
                user: Some("deploy".into()),
                host: "buildbox".into(),
                port: Some(2222),
            },
            "/srv/a b",
        );
        let encoded = encode_target(&target);
        assert_eq!(decode_target(&encoded), Some(target));
    }

    #[test]
    fn test_round_trip_without_user_or_port() {
        let target = ProjectTarget::ssh(
            SshTarget {
                user: None,
                host: "buildbox".into(),
                port: None,
            },
            "/srv/app",
        );
        let encoded = encode_target(&target);
        assert_eq!(decode_target(&encoded), Some(target));
    }

    #[test]
    fn test_legacy_line_is_local() {
        assert_eq!(
            decode_target("/home/me/proj"),
            Some(ProjectTarget::local("/home/me/proj"))
        );
        assert_eq!(decode_target("   "), None);
    }

    #[test]
    fn test_malformed_v2_is_ignored() {
        assert_eq!(decode_target("v2\tbogus"), None);
        assert_eq!(decode_target("v2\tssh\tu\th\tnotaport\t/d"), None);
    }

    fn temp_file(tag: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("multistack-persist-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir.join("nested").join("projects")
    }

    #[test]
    fn test_save_and_load_round_trip_file() {
        let path = temp_file("roundtrip");
        let projects = vec![
            Project::local(1, "a", "/tmp/a"),
            Project::from_target(
                2,
                ProjectTarget::ssh(
                    SshTarget {
                        user: Some("u".into()),
                        host: "h".into(),
                        port: Some(22),
                    },
                    "/srv/x y",
                ),
            ),
        ];
        // Parent directories are created on demand.
        save_projects_to(&path, &projects).unwrap();
        let loaded = load_project_targets_from(&path).unwrap();
        assert_eq!(
            loaded,
            projects
                .iter()
                .map(|p| p.target.clone())
                .collect::<Vec<_>>()
        );
        let _ = std::fs::remove_dir_all(path.parent().unwrap().parent().unwrap());
    }

    #[test]
    fn test_save_overwrites_and_leaves_no_temp_file() {
        let path = temp_file("overwrite");
        save_projects_to(
            &path,
            &[Project::local(1, "a", "/a"), Project::local(2, "b", "/b")],
        )
        .unwrap();
        save_projects_to(&path, &[Project::local(1, "c", "/c")]).unwrap();
        assert_eq!(
            load_project_targets_from(&path).unwrap(),
            vec![ProjectTarget::local("/c")]
        );
        let names: Vec<_> = std::fs::read_dir(path.parent().unwrap())
            .unwrap()
            .flatten()
            .map(|e| e.file_name())
            .collect();
        assert_eq!(names, vec![std::ffi::OsString::from("projects")]);
        save_projects_to(&path, &[]).unwrap();
        assert!(load_project_targets_from(&path).unwrap().is_empty());
        let _ = std::fs::remove_dir_all(path.parent().unwrap().parent().unwrap());
    }

    #[test]
    fn test_load_missing_file_is_empty() {
        let path = temp_file("missing");
        assert!(load_project_targets_from(&path).unwrap().is_empty());
    }

    #[test]
    fn test_load_mixed_legacy_v2_and_garbage() {
        let path = temp_file("mixed");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            &path,
            "/legacy/dir\n\nv2\tlocal\t/new\nv2\tbogus\nv2\tssh\t\th\t\t/r\n  /spaced  \n",
        )
        .unwrap();
        let loaded = load_project_targets_from(&path).unwrap();
        assert_eq!(
            loaded,
            vec![
                ProjectTarget::local("/legacy/dir"),
                ProjectTarget::local("/new"),
                ProjectTarget::ssh(
                    SshTarget {
                        user: None,
                        host: "h".into(),
                        port: None,
                    },
                    "/r",
                ),
                ProjectTarget::local("/spaced"),
            ]
        );
        let _ = std::fs::remove_dir_all(path.parent().unwrap().parent().unwrap());
    }

    #[test]
    fn test_escape_unescape_round_trip() {
        for s in [
            "",
            "plain",
            "tab\there",
            "nl\nhere",
            "cr\rhere",
            "back\\slash",
            "\\t literal",
            "trailing\\",
            "mixed\\\t\n\r\\n",
        ] {
            assert_eq!(unescape(&escape(s)), s, "{s:?}");
            assert!(!escape(s).contains('\t'));
            assert!(!escape(s).contains('\n'));
        }
    }

    #[test]
    fn test_unescape_unknown_sequences_are_kept() {
        assert_eq!(unescape("a\\xb"), "a\\xb");
        assert_eq!(unescape("end\\"), "end\\");
    }

    #[test]
    fn test_encoded_fields_are_tab_separated() {
        let target = ProjectTarget::ssh(
            SshTarget {
                user: Some("u\tx".into()),
                host: "h".into(),
                port: Some(2),
            },
            "/d\te",
        );
        let encoded = encode_target(&target);
        assert_eq!(encoded.split('\t').count(), 6);
        assert_eq!(decode_target(&encoded), Some(target));
    }

    #[test]
    fn test_decode_v2_wrong_field_counts() {
        assert_eq!(decode_target("v2\tlocal"), None);
        assert_eq!(decode_target("v2\tlocal\t/a\textra"), None);
        assert_eq!(decode_target("v2\tssh\tu\th\t22"), None);
        assert_eq!(decode_target("v2\tssh\tu\th\t99999\t/d"), None);
    }
}
