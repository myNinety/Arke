//! Local working-copy status. Only direct children are retained, even for a deep tree.

use std::collections::HashMap;
use std::io::{BufRead, BufReader};
use std::path::Path;
use std::process::{Command, Stdio};

use quick_xml::events::{BytesStart, Event};
use quick_xml::{Reader, XmlVersion};

#[cfg(windows)]
mod cache;

/// Query TortoiseSVN for the visible items. None requests a command-line fallback.
/// Some(None) denotes a path outside local working copies, independent of scrolling.
pub fn cached(
    dir: &Path,
    items: &[(std::sync::Arc<str>, bool)],
) -> Option<Option<HashMap<String, Status>>> {
    if !working_copy(dir) {
        return Some(None);
    }
    #[cfg(windows)]
    return cache::query(dir, items).map(Some);
    #[cfg(not(windows))]
    {
        let _ = items;
        None
    }
}

/// Local SVN state of a direct child of the displayed folder.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Status {
    /// Versioned and unchanged.
    Normal,
    /// Content, properties or a versioned descendant changed.
    Modified,
    /// Scheduled for addition.
    Added,
    /// Scheduled for deletion or missing from disk.
    Deleted,
    /// A conflict, obstruction or incomplete checkout here or below.
    Conflict,
    /// Outside version control within a working copy.
    Unversioned,
}

/// Read only this level, including unchanged and unversioned entries.
pub fn immediate(dir: &Path) -> HashMap<String, Status> {
    read_status(dir, &["--verbose", "--depth", "immediates"]).unwrap_or_default()
}

/// Summarize versioned changes below each child. A failed scan cannot certify a clean tree.
pub fn changes(dir: &Path) -> Option<HashMap<String, Status>> {
    let mut changed = read_status(dir, &["--quiet"])?;
    // Some clients still emit unversioned entries in XML mode with --quiet.
    changed.retain(|_, s| !matches!(s, Status::Normal | Status::Unversioned));
    Some(changed)
}

fn working_copy(dir: &Path) -> bool {
    dir.is_absolute()
        && !arke_core::remote::is_remote(dir)
        && !arke_core::fs::is_network_path(dir)
        && dir.ancestors().any(|p| p.join(".svn/wc.db").is_file())
}

fn read_status(dir: &Path, options: &[&str]) -> Option<HashMap<String, Status>> {
    if !working_copy(dir) {
        return None;
    }
    // Resolve before changing directories. Never search the folder being browsed for svn.exe.
    let exe = std::env::split_paths(&std::env::var_os("PATH")?)
        .filter(|p| p.is_absolute())
        .map(|p| p.join(if cfg!(windows) { "svn.exe" } else { "svn" }))
        .find(|p| p.is_file())?;
    let mut command = Command::new(exe);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    let mut child = command
        .current_dir(dir)
        .args(["status", "--xml", "--ignore-externals", "--non-interactive"])
        .args(options)
        .arg(".")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .stdout(Stdio::piped())
        .spawn()
        .ok()?;
    let states = child
        .stdout
        .take()
        .and_then(|out| parse(BufReader::new(out)));
    if states.is_none() {
        let _ = child.kill();
    }
    child.wait().ok()?.success().then_some(states).flatten()
}

fn attr(tag: &BytesStart<'_>, key: &str) -> Option<String> {
    let value = tag.try_get_attribute(key).ok()??;
    Some(
        value
            .normalized_value(XmlVersion::Implicit1_0)
            .ok()?
            .into_owned(),
    )
}

fn status(tag: &BytesStart<'_>) -> Option<Status> {
    let props = attr(tag, "props");
    if props.as_deref() == Some("conflicted")
        || attr(tag, "tree-conflicted").as_deref() == Some("true")
    {
        return Some(Status::Conflict);
    }
    Some(match attr(tag, "item")?.as_str() {
        "conflicted" | "obstructed" | "incomplete" => Status::Conflict,
        "added" => Status::Added,
        "deleted" | "missing" => Status::Deleted,
        "modified" | "replaced" => Status::Modified,
        "unversioned" => Status::Unversioned,
        "normal" if props.as_deref() == Some("modified") => Status::Modified,
        "normal" => Status::Normal,
        _ => return None,
    })
}

fn parse(input: impl BufRead) -> Option<HashMap<String, Status>> {
    let mut reader = Reader::from_reader(input);
    let mut buf = Vec::new();
    let mut path = None;
    let mut states = HashMap::new();
    loop {
        match reader.read_event_into(&mut buf).ok()? {
            Event::Start(tag) if tag.name().as_ref() == "entry" => path = attr(&tag, "path"),
            Event::Start(tag) | Event::Empty(tag) if tag.name().as_ref() == "wc-status" => {
                if let (Some(path), Some(value)) = (path.take(), status(&tag)) {
                    let mut parts = Path::new(&path).iter();
                    if let Some(name) = parts.find(|part| *part != ".").and_then(|s| s.to_str()) {
                        let nested = parts.next().is_some();
                        let state = states.entry(name.to_owned()).or_insert(Status::Normal);
                        // Conflicts outrank a folder's own state; otherwise keep additions and
                        // deletions distinct from modifications anywhere below the folder.
                        if value == Status::Conflict {
                            *state = value;
                        } else if *state != Status::Conflict {
                            if !nested && value != Status::Normal {
                                *state = value;
                            } else if nested
                                && *state == Status::Normal
                                && !matches!(value, Status::Normal | Status::Unversioned)
                            {
                                *state = Status::Modified;
                            }
                        }
                    }
                }
            }
            Event::End(tag) if tag.name().as_ref() == "status" => return Some(states),
            Event::Eof => return None,
            _ => {}
        }
        buf.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "requires svn and svnadmin in PATH"]
    fn local_working_copy() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let run = |program: &str, args: &[&str]| {
            let result = Command::new(program)
                .args(args)
                .current_dir(root)
                .output()
                .unwrap();
            assert!(
                result.status.success(),
                "{}",
                String::from_utf8_lossy(&result.stderr)
            );
        };
        run("svnadmin", &["create", "repo"]);
        let url = format!(
            "file:///{}",
            root.join("repo")
                .to_string_lossy()
                .replace('\\', "/")
                .trim_start_matches('/')
        );
        run("svn", &["checkout", &url, "wc"]);
        let wc = root.join("wc");
        std::fs::create_dir(wc.join("sub")).unwrap();
        std::fs::write(wc.join("sub/文&件.txt"), "one").unwrap();
        std::fs::write(wc.join("clean"), "same").unwrap();
        run("svn", &["add", "wc/sub", "wc/clean"]);
        run("svn", &["commit", "-m", "initial", "wc"]);
        std::fs::write(wc.join("sub/文&件.txt"), "changed").unwrap();
        std::fs::write(wc.join("new"), "new").unwrap();
        std::fs::write(wc.join("other"), "other").unwrap();
        run("svn", &["add", "wc/new"]);
        let result = immediate(&wc);
        assert_eq!(result["sub"], Status::Normal);
        let changed = changes(&wc).unwrap();
        assert_eq!(changed["sub"], Status::Modified);
        assert!(!changed.contains_key("clean"));
        assert!(!changed.contains_key("other"));
        assert_eq!(result["clean"], Status::Normal);
        assert_eq!(result["new"], Status::Added);
        assert_eq!(result["other"], Status::Unversioned);
        assert_eq!(immediate(&wc.join("sub"))["文&件.txt"], Status::Modified);
        #[cfg(windows)]
        if std::env::var_os("ARKE_TEST_TSVN").is_some() {
            let items = [
                ("sub".into(), true),
                ("clean".into(), false),
                ("new".into(), false),
                ("other".into(), false),
            ];
            let start = std::time::Instant::now();
            loop {
                let states = cached(&wc, &items)
                    .flatten()
                    .expect("TSVNCache did not return a batch");
                if states.get("sub") == Some(&Status::Modified) {
                    assert_eq!(states["clean"], Status::Normal);
                    assert_eq!(states["new"], Status::Added);
                    assert_eq!(states["other"], Status::Unversioned);
                    break;
                }
                assert!(start.elapsed().as_secs() < 20, "{states:?}");
                std::thread::sleep(std::time::Duration::from_secs(3));
            }
        }
        std::fs::write(wc.join("sub/文&件.txt"), "one").unwrap();
        assert!(!changes(&wc).unwrap().contains_key("sub"));
        assert!(immediate(root).is_empty());
    }

    #[test]
    fn roll_up_changes_without_overwriting_conflicts() {
        let xml = r#"<status><target path=".">
            <entry path="."><wc-status item="normal"/></entry>
            <entry path="a/b/c"><wc-status item="modified"/></entry>
            <entry path="a"><wc-status item="normal"/></entry>
            <entry path="x/y"><wc-status item="normal" tree-conflicted="true"/></entry>
            <entry path="x"><wc-status item="added"/></entry>
            <entry path="文&amp;件"><wc-status item="normal" props="modified"/></entry>
            <entry path="new"><wc-status item="unversioned"/></entry>
            <entry path="ok"><wc-status item="normal"/></entry>
            <entry path="ok/foo"><wc-status item="unversioned"/></entry>
        </target></status>"#;
        let result = parse(xml.as_bytes()).unwrap();
        assert_eq!(result.len(), 5);
        assert_eq!(result["a"], Status::Modified);
        assert_eq!(result["x"], Status::Conflict);
        assert_eq!(result["文&件"], Status::Modified);
        assert_eq!(result["new"], Status::Unversioned);
        assert_eq!(result["ok"], Status::Normal);
        assert!(parse(&b"<status>"[..]).is_none());
    }
}
